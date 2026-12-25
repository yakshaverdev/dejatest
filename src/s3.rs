use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::sync::OnceLock;
use std::time::Duration;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::git::TreeHash;
use crate::key::RemoteCacheKey;
use crate::remote::{RemoteCredentials, ResolvedRemoteConfig};
use crate::store::{
    CacheEntry, MAX_ENTRY_BYTES, is_entry_expired, sha256_hex, unix_now_ms, unix_now_secs,
};

type HmacSha256 = Hmac<Sha256>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const GZIP_OVERHEAD_ALLOWANCE: u64 = 64 * 1024;
const MAX_COMPRESSED_REMOTE_BYTES: u64 = MAX_ENTRY_BYTES + GZIP_OVERHEAD_ALLOWANCE;
pub(crate) const MAX_REMOTE_FUTURE_SKEW_MS: u64 = 5 * 60 * 1_000;
const OBJECT_SIG_HEADER: &str = "x-amz-meta-dejatest-sig";
const OBJECT_SIG_DOMAIN: &[u8] = b"dejatest-remote-sig-v1\0";

static RUSTLS_PROVIDER_INIT: OnceLock<()> = OnceLock::new();

#[derive(Debug)]
pub(crate) enum RemoteFetchOutcome {
    Hit(Box<CacheEntry>),
    Expired { age_ms: u64, limit: Duration },
    Miss,
    Error(String),
    TransportError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct S3RequestTarget {
    url: String,
    host: String,
    canonical_uri: String,
    is_loopback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SignedHeaders {
    amz_date: String,
    payload_hash: String,
    authorization: String,
}

/// Fetch, optionally verify, decompress, and validate a cached entry from S3/R2.
///
/// Always fails open: network, TLS, auth, signature, size, and corruption errors
/// return [`RemoteFetchOutcome::Error`] with a concise, credential-free message.
pub(crate) fn fetch_entry(
    config: &ResolvedRemoteConfig,
    credentials: &RemoteCredentials,
    remote_key: &RemoteCacheKey,
    expected_tree: &TreeHash,
    max_age: Option<Duration>,
) -> RemoteFetchOutcome {
    let target = build_request_target(config, remote_key);
    let now_secs = unix_now_secs();
    let signed = sign_s3_request(
        "GET",
        &target.host,
        &target.canonical_uri,
        &config.region,
        credentials,
        &[],
        &[],
        now_secs,
    );

    let agent = build_agent(target.is_loopback);
    let mut req = agent
        .get(&target.url)
        .header("host", &target.host)
        .header("x-amz-date", &signed.amz_date)
        .header("x-amz-content-sha256", &signed.payload_hash)
        .header("authorization", &signed.authorization);
    if let Some(token) = &credentials.session_token {
        req = req.header("x-amz-security-token", token);
    }

    let response = match req.call() {
        Ok(resp) => resp,
        Err(err) => return RemoteFetchOutcome::TransportError(classify_transport_error(&err)),
    };

    let status = response.status().as_u16();
    if status == 404 {
        return RemoteFetchOutcome::Miss;
    }
    if (300..400).contains(&status) {
        return RemoteFetchOutcome::Error(format!("unexpected redirect (HTTP {status})"));
    }
    if status == 401 {
        return RemoteFetchOutcome::Error("authentication failed (HTTP 401)".to_string());
    }
    if status == 403 {
        return RemoteFetchOutcome::Error("access denied (HTTP 403)".to_string());
    }
    if status != 200 {
        return RemoteFetchOutcome::Error(format!("HTTP {status}"));
    }

    let sig_header = response
        .headers()
        .get(OBJECT_SIG_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let compressed = match read_bounded(
        response.into_body().into_reader(),
        MAX_COMPRESSED_REMOTE_BYTES,
    ) {
        Ok(bytes) => bytes,
        Err(ReadBoundedError::TooLarge) => {
            return RemoteFetchOutcome::Error("remote object exceeds maximum size".to_string());
        }
        Err(ReadBoundedError::Transport(msg)) => {
            return RemoteFetchOutcome::TransportError(msg);
        }
    };

    if let Some(signing_key) = &credentials.signing_key
        && let Err(msg) =
            verify_object_signature(signing_key, remote_key, &compressed, sig_header.as_deref())
    {
        return RemoteFetchOutcome::Error(msg.to_string());
    }

    let decompressed = match gunzip_bounded(&compressed, MAX_ENTRY_BYTES) {
        Ok(bytes) => bytes,
        Err(msg) => return RemoteFetchOutcome::Error(msg.to_string()),
    };

    let Ok(entry) = CacheEntry::decode(&decompressed) else {
        return RemoteFetchOutcome::Error("corrupt remote cache entry".to_string());
    };
    if entry.meta.exit_code != 0 {
        return RemoteFetchOutcome::Error("remote cache entry is not a passing run".to_string());
    }
    if entry.meta.tree_hash != expected_tree.as_str() {
        return RemoteFetchOutcome::Error("remote cache entry tree hash mismatch".to_string());
    }

    let now_ms = unix_now_ms();
    let created_ms = entry
        .meta
        .created_unix_ms
        .unwrap_or_else(|| entry.meta.created_unix_secs.saturating_mul(1_000));
    if created_ms > now_ms.saturating_add(MAX_REMOTE_FUTURE_SKEW_MS) {
        return RemoteFetchOutcome::Error(
            "remote cache entry timestamp is in the future".to_string(),
        );
    }
    if is_entry_expired(&entry.meta, max_age, now_ms) {
        return RemoteFetchOutcome::Expired {
            age_ms: now_ms.saturating_sub(created_ms),
            limit: max_age.expect("expired implies max_age"),
        };
    }

    RemoteFetchOutcome::Hit(Box::new(entry))
}

/// Compress, optionally HMAC-sign, and upload a passing cache entry to S3/R2.
///
/// Errors are concise and never contain credentials or raw server response bodies.
pub(crate) fn upload_entry(
    config: &ResolvedRemoteConfig,
    credentials: &RemoteCredentials,
    remote_key: &RemoteCacheKey,
    entry: &CacheEntry,
) -> Result<(), String> {
    if entry.meta.exit_code != 0 {
        return Err("refusing to upload non-passing cache entry".to_string());
    }
    let encoded = entry
        .encode()
        .map_err(|_| "failed to encode cache entry".to_string())?;
    if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > MAX_ENTRY_BYTES {
        return Err("cache entry exceeds maximum remote size".to_string());
    }

    let compressed = gzip_bytes(&encoded)?;
    if u64::try_from(compressed.len()).unwrap_or(u64::MAX) > MAX_COMPRESSED_REMOTE_BYTES {
        return Err("compressed cache entry exceeds maximum remote size".to_string());
    }

    let sig_hex = credentials
        .signing_key
        .as_deref()
        .map(|key| compute_object_signature_hex(key, remote_key, &compressed));

    let mut extra_headers: Vec<(&str, &str)> = vec![("content-type", "application/octet-stream")];
    if let Some(sig) = sig_hex.as_deref() {
        extra_headers.push((OBJECT_SIG_HEADER, sig));
    }

    let target = build_request_target(config, remote_key);
    let now_secs = unix_now_secs();
    let signed = sign_s3_request(
        "PUT",
        &target.host,
        &target.canonical_uri,
        &config.region,
        credentials,
        &extra_headers,
        &compressed,
        now_secs,
    );

    let agent = build_agent(target.is_loopback);
    let mut req = agent
        .put(&target.url)
        .header("host", &target.host)
        .header("content-type", "application/octet-stream")
        .header("x-amz-date", &signed.amz_date)
        .header("x-amz-content-sha256", &signed.payload_hash)
        .header("authorization", &signed.authorization);
    if let Some(token) = &credentials.session_token {
        req = req.header("x-amz-security-token", token);
    }
    if let Some(sig) = sig_hex.as_deref() {
        req = req.header(OBJECT_SIG_HEADER, sig);
    }

    let response = req
        .send(&compressed[..])
        .map_err(|err| classify_transport_error(&err))?;

    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    if (300..400).contains(&status) {
        return Err(format!("unexpected redirect (HTTP {status})"));
    }
    if status == 401 {
        return Err("authentication failed (HTTP 401)".to_string());
    }
    if status == 403 {
        return Err("access denied (HTTP 403)".to_string());
    }
    Err(format!("HTTP {status}"))
}

fn ensure_rustls_provider() {
    RUSTLS_PROVIDER_INIT.get_or_init(|| {
        // Intentionally use `ring` instead of `aws-lc-rs` so release cross-compilation
        // (e.g. aarch64-apple-darwin on Intel macOS) does not require CMake / aws-lc-sys.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn build_agent(is_loopback: bool) -> ureq::Agent {
    ensure_rustls_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::WebPki)
        .build();
    let mut builder = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .tls_config(tls);
    if is_loopback {
        builder = builder.proxy(None);
    }
    builder.build().into()
}

fn build_request_target(
    config: &ResolvedRemoteConfig,
    remote_key: &RemoteCacheKey,
) -> S3RequestTarget {
    let object_key = config.object_key(remote_key.as_str());
    if let Some(endpoint) = &config.endpoint {
        let (scheme, is_http, rest) = if let Some(r) = endpoint.strip_prefix("http://") {
            ("http", true, r)
        } else {
            (
                "https",
                false,
                endpoint.strip_prefix("https://").unwrap_or(endpoint),
            )
        };
        let (authority, base_path) = match rest.split_once('/') {
            Some((a, p)) => (a, p),
            None => (rest, ""),
        };
        let (host, is_loopback) = canonical_host_and_loopback(authority, is_http);
        let canonical_uri = if base_path.is_empty() {
            format!("/{}/{object_key}", config.bucket)
        } else {
            format!("/{base_path}/{}/{object_key}", config.bucket)
        };
        let url = format!("{scheme}://{host}{canonical_uri}");
        S3RequestTarget {
            url,
            host,
            canonical_uri,
            is_loopback,
        }
    } else if config.bucket.contains('.') {
        // Dotted bucket names cannot use TLS wildcard virtual-hosted URLs.
        let host = format!("s3.{}.amazonaws.com", config.region.to_ascii_lowercase());
        let canonical_uri = format!("/{}/{object_key}", config.bucket);
        let url = format!("https://{host}{canonical_uri}");
        S3RequestTarget {
            url,
            host,
            canonical_uri,
            is_loopback: false,
        }
    } else {
        let host = format!(
            "{}.s3.{}.amazonaws.com",
            config.bucket,
            config.region.to_ascii_lowercase()
        );
        let canonical_uri = format!("/{object_key}");
        let url = format!("https://{host}{canonical_uri}");
        S3RequestTarget {
            url,
            host,
            canonical_uri,
            is_loopback: false,
        }
    }
}

fn canonical_host_and_loopback(authority: &str, is_http: bool) -> (String, bool) {
    let default_port: u16 = if is_http { 80 } else { 443 };
    let (host_part, port_opt) = if let Some(end) = authority.find(']') {
        let h = &authority[..=end];
        let rest = &authority[end + 1..];
        (h, rest.strip_prefix(':'))
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, Some(p))
    } else {
        (authority, None)
    };
    let lower_host = host_part.to_ascii_lowercase();
    let is_loopback =
        lower_host == "127.0.0.1" || lower_host == "localhost" || lower_host == "[::1]";
    let formatted = match port_opt.and_then(|p| p.parse::<u16>().ok()) {
        Some(port) if port != default_port => format!("{lower_host}:{port}"),
        _ => lower_host,
    };
    (formatted, is_loopback)
}

#[allow(clippy::too_many_arguments)]
fn sign_s3_request(
    method: &str,
    host: &str,
    canonical_uri: &str,
    region: &str,
    credentials: &RemoteCredentials,
    extra_headers: &[(&str, &str)],
    payload: &[u8],
    now_unix_secs: u64,
) -> SignedHeaders {
    let (amz_date, date_stamp) = format_amz_timestamps(now_unix_secs);
    let payload_hash = sha256_hex(payload);

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    headers.insert("host".to_string(), host.to_string());
    headers.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
    headers.insert("x-amz-date".to_string(), amz_date.clone());
    if let Some(token) = &credentials.session_token {
        headers.insert("x-amz-security-token".to_string(), token.clone());
    }
    for &(name, value) in extra_headers {
        headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
    }

    let mut canonical_headers = String::new();
    let mut signed_header_names: Vec<&str> = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        let _ = writeln!(canonical_headers, "{name}:{value}");
        signed_header_names.push(name.as_str());
    }
    let signed_headers = signed_header_names.join(";");

    let encoded_uri = uri_encode_path(canonical_uri);
    let canonical_request =
        format!("{method}\n{encoded_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let canonical_request_hash = sha256_hex(canonical_request.as_bytes());
    let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let mut k_secret = Vec::with_capacity(4 + credentials.secret_access_key.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(credentials.secret_access_key.as_bytes());

    let k_date = hmac_sha256_bytes(&k_secret, date_stamp.as_bytes());
    let k_region = hmac_sha256_bytes(&k_date, region.as_bytes());
    let k_service = hmac_sha256_bytes(&k_region, b"s3");
    let k_signing = hmac_sha256_bytes(&k_service, b"aws4_request");
    let signature = hex_lower(&hmac_sha256_bytes(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key_id
    );

    SignedHeaders {
        amz_date,
        payload_hash,
        authorization,
    }
}

fn hmac_sha256_bytes(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any size");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn uri_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn compute_object_signature_hex(
    signing_key: &str,
    remote_key: &RemoteCacheKey,
    compressed_payload: &[u8],
) -> String {
    let mut mac =
        HmacSha256::new_from_slice(signing_key.as_bytes()).expect("HMAC accepts keys of any size");
    mac.update(OBJECT_SIG_DOMAIN);
    mac.update(remote_key.as_str().as_bytes());
    mac.update(&[0u8]);
    mac.update(compressed_payload);
    hex_lower(&mac.finalize().into_bytes())
}

fn verify_object_signature(
    signing_key: &str,
    remote_key: &RemoteCacheKey,
    compressed_payload: &[u8],
    header_value: Option<&str>,
) -> Result<(), &'static str> {
    let Some(sig_hex) = header_value else {
        return Err("missing object signature");
    };
    let Some(expected) = decode_hex_32(sig_hex.trim()) else {
        return Err("invalid object signature");
    };
    let mut mac =
        HmacSha256::new_from_slice(signing_key.as_bytes()).expect("HMAC accepts keys of any size");
    mac.update(OBJECT_SIG_DOMAIN);
    mac.update(remote_key.as_str().as_bytes());
    mac.update(&[0u8]);
    mac.update(compressed_payload);
    mac.verify_slice(&expected)
        .map_err(|_| "invalid object signature")
}

fn gzip_bytes(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(raw)
        .map_err(|_| "failed to compress cache entry".to_string())?;
    encoder
        .finish()
        .map_err(|_| "failed to finish compressing cache entry".to_string())
}

enum ReadBoundedError {
    TooLarge,
    Transport(String),
}

fn read_bounded(reader: impl Read, max_bytes: u64) -> Result<Vec<u8>, ReadBoundedError> {
    let mut buf = Vec::new();
    let limit = max_bytes.saturating_add(1);
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| ReadBoundedError::Transport(classify_io_error(&err)))?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(ReadBoundedError::TooLarge);
    }
    Ok(buf)
}

fn gunzip_bounded(compressed: &[u8], max_bytes: u64) -> Result<Vec<u8>, &'static str> {
    let mut decoder = GzDecoder::new(compressed).take(max_bytes.saturating_add(1));
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|_| "corrupt gzip payload")?;
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err("decompressed remote object exceeds maximum size");
    }
    Ok(out)
}

fn classify_io_error(err: &io::Error) -> String {
    if let Some(inner) = err.get_ref() {
        if let Some(ureq_err) = inner.downcast_ref::<ureq::Error>() {
            return classify_transport_error(ureq_err);
        }
        if inner.downcast_ref::<rustls::Error>().is_some() {
            return "TLS error".to_string();
        }
    }
    match err.kind() {
        io::ErrorKind::TimedOut => "request timed out".to_string(),
        io::ErrorKind::ConnectionRefused => "connection refused".to_string(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => {
            "connection reset".to_string()
        }
        io::ErrorKind::UnexpectedEof => "connection closed unexpectedly".to_string(),
        io::ErrorKind::NotFound => "host not found".to_string(),
        _ => "connection failed".to_string(),
    }
}

fn classify_transport_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::Timeout(_) => "request timed out".to_string(),
        ureq::Error::HostNotFound => "host not found".to_string(),
        ureq::Error::ConnectionFailed => "connection failed".to_string(),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "TLS error".to_string(),
        ureq::Error::RedirectFailed => "unexpected redirect".to_string(),
        ureq::Error::Io(io_err) => classify_io_error(io_err),
        _ => "request failed".to_string(),
    }
}

/// Format UTC timestamps (`YYYYMMDDTHHMMSSZ`, `YYYYMMDD`) from Unix seconds
/// using Howard Hinnant's `civil_from_days` algorithm (zero chrono dependency).
fn format_amz_timestamps(unix_secs: u64) -> (String, String) {
    let days = i64::try_from(unix_secs / 86_400).unwrap_or(0);
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let (year, month, day) = civil_from_days(days);
    let date_stamp = format!("{year:04}{month:02}{day:02}");
    let amz_date = format!("{date_stamp}T{hour:02}{minute:02}{second:02}Z");
    (amz_date, date_stamp)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(m <= 2);
    (
        year,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::RemoteCacheKeyInput;
    use crate::remote::RemoteMode;
    use std::path::Path;

    fn sample_remote_key(tag: Option<&str>) -> RemoteCacheKey {
        let tree = TreeHash::parse("1".repeat(40)).unwrap();
        RemoteCacheKey::compute(RemoteCacheKeyInput {
            platform_os: "linux",
            platform_arch: "x86_64",
            remote_tag: tag,
            tree_hash: &tree,
            rel_cwd: Path::new(""),
            command: &[std::ffi::OsString::from("cargo")],
            resolved_program: None,
            env: Vec::new(),
            env_patterns: &[],
            scopes: &[],
            external_scope_symlinks: &[],
            ignores: &[],
            extra_files_hash: None,
            program_content_hash: None,
        })
        .unwrap()
    }

    #[test]
    fn utc_timestamps_handle_epoch_and_leap_years() {
        assert_eq!(
            format_amz_timestamps(0),
            ("19700101T000000Z".into(), "19700101".into())
        );
        // 2013-05-24T00:00:00Z (AWS S3 SigV4 doc test vector timestamp)
        assert_eq!(
            format_amz_timestamps(1_369_353_600),
            ("20130524T000000Z".into(), "20130524".into())
        );
        // 2024-02-29T23:59:59Z (leap day)
        assert_eq!(
            format_amz_timestamps(1_709_251_199),
            ("20240229T235959Z".into(), "20240229".into())
        );
        // 2024-03-01T00:00:00Z
        assert_eq!(
            format_amz_timestamps(1_709_251_200),
            ("20240301T000000Z".into(), "20240301".into())
        );
        // 2100-03-01T00:00:00Z (non-leap century year)
        assert_eq!(
            format_amz_timestamps(4_107_542_400),
            ("21000301T000000Z".into(), "21000301".into())
        );
    }

    #[test]
    fn sigv4_matches_aws_s3_get_and_put_test_vectors() {
        // Official AWS S3 SigV4 test vectors:
        // https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html
        let creds = RemoteCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            session_token: None,
            signing_key: None,
        };

        // Example 1: GET Object (with Range header)
        let get_signed = sign_s3_request(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            "us-east-1",
            &creds,
            &[("range", "bytes=0-9")],
            b"",
            1_369_353_600,
        );
        assert_eq!(get_signed.amz_date, "20130524T000000Z");
        assert_eq!(
            get_signed.payload_hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            get_signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );

        // Example 2: PUT Object ("Welcome to Amazon S3.")
        let put_signed = sign_s3_request(
            "PUT",
            "examplebucket.s3.amazonaws.com",
            "/test$file.text",
            "us-east-1",
            &creds,
            &[
                ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ],
            b"Welcome to Amazon S3.",
            1_369_353_600,
        );
        assert_eq!(
            put_signed.payload_hash,
            "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
        );
        assert_eq!(
            put_signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class, Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn request_target_handles_aws_virtual_hosted_dotted_bucket_and_custom_endpoints() {
        let key = sample_remote_key(None);
        let obj = format!("{}.bin.gz", key.as_str());

        let aws = ResolvedRemoteConfig {
            bucket: "my-cache".into(),
            prefix: "repo/v1".into(),
            endpoint: None,
            region: "us-west-2".into(),
            mode: RemoteMode::ReadWrite,
            tag: None,
        };
        let t = build_request_target(&aws, &key);
        assert_eq!(t.host, "my-cache.s3.us-west-2.amazonaws.com");
        assert_eq!(t.canonical_uri, format!("/repo/v1/{obj}"));
        assert_eq!(t.url, format!("https://{}{}", t.host, t.canonical_uri));
        assert!(!t.is_loopback);

        let dotted = ResolvedRemoteConfig {
            bucket: "my.dotted.bucket".into(),
            prefix: String::new(),
            endpoint: None,
            region: "eu-central-1".into(),
            mode: RemoteMode::ReadWrite,
            tag: None,
        };
        let t = build_request_target(&dotted, &key);
        assert_eq!(t.host, "s3.eu-central-1.amazonaws.com");
        assert_eq!(t.canonical_uri, format!("/my.dotted.bucket/{obj}"));

        let r2 = ResolvedRemoteConfig {
            bucket: "dejatest".into(),
            prefix: "ci".into(),
            endpoint: Some("https://ACCT.r2.cloudflarestorage.com:443".into()),
            region: "auto".into(),
            mode: RemoteMode::ReadWrite,
            tag: None,
        };
        let t = build_request_target(&r2, &key);
        assert_eq!(t.host, "acct.r2.cloudflarestorage.com");
        assert_eq!(t.canonical_uri, format!("/dejatest/ci/{obj}"));
        assert_eq!(
            t.url,
            format!("https://acct.r2.cloudflarestorage.com/dejatest/ci/{obj}")
        );
        assert!(!t.is_loopback);

        let local = ResolvedRemoteConfig {
            bucket: "local".into(),
            prefix: String::new(),
            endpoint: Some("http://127.0.0.1:9000/s3".into()),
            region: "auto".into(),
            mode: RemoteMode::ReadWrite,
            tag: None,
        };
        let t = build_request_target(&local, &key);
        assert_eq!(t.host, "127.0.0.1:9000");
        assert_eq!(t.canonical_uri, format!("/s3/local/{obj}"));
        assert!(t.is_loopback);

        let ipv6_default = ResolvedRemoteConfig {
            bucket: "local".into(),
            prefix: String::new(),
            endpoint: Some("http://[::1]:80".into()),
            region: "auto".into(),
            mode: RemoteMode::ReadWrite,
            tag: None,
        };
        let t = build_request_target(&ipv6_default, &key);
        assert_eq!(t.host, "[::1]");
        assert!(t.is_loopback);
    }

    #[test]
    fn object_hmac_and_gzip_bomb_protection() {
        let key_a = sample_remote_key(Some("a"));
        let key_b = sample_remote_key(Some("b"));
        let compressed = gzip_bytes(b"hello world").unwrap();
        let sig = compute_object_signature_hex("secret-signing-key", &key_a, &compressed);

        assert!(
            verify_object_signature("secret-signing-key", &key_a, &compressed, Some(&sig)).is_ok()
        );
        // Missing signature rejected.
        assert!(verify_object_signature("secret-signing-key", &key_a, &compressed, None).is_err());
        // Wrong key (object swap attack) rejected.
        assert!(
            verify_object_signature("secret-signing-key", &key_b, &compressed, Some(&sig)).is_err()
        );
        // Wrong signing secret rejected.
        assert!(verify_object_signature("other-secret", &key_a, &compressed, Some(&sig)).is_err());
        // Tampered payload rejected.
        let mut tampered = compressed.clone();
        tampered[0] ^= 0xff;
        assert!(
            verify_object_signature("secret-signing-key", &key_a, &tampered, Some(&sig)).is_err()
        );

        // Gzip bomb: highly compressible zeros larger than cap must be rejected.
        let zeros = vec![0u8; 256 * 1024];
        let bomb = gzip_bytes(&zeros).unwrap();
        assert!(bomb.len() < 4_096, "zeros should compress tiny");
        assert!(gunzip_bounded(&bomb, 1_024).is_err());
        assert_eq!(gunzip_bounded(&compressed, 1_024).unwrap(), b"hello world");
    }
}
