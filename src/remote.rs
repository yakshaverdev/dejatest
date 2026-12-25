use std::env;
use std::ffi::OsString;
use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;

use serde::Deserialize;

use crate::config::ConfigError;

/// Environment variable overriding `[remote].url` (`s3://bucket[/prefix]`).
pub const REMOTE_URL_ENV_VAR: &str = "DEJATEST_REMOTE_URL";

/// Environment variable overriding `[remote].endpoint`.
pub const S3_ENDPOINT_ENV_VAR: &str = "DEJATEST_S3_ENDPOINT";

/// Environment variable overriding `[remote].region`.
pub const S3_REGION_ENV_VAR: &str = "DEJATEST_S3_REGION";

/// Environment variable overriding `[remote].mode` (`read` or `read-write`).
pub const REMOTE_MODE_ENV_VAR: &str = "DEJATEST_REMOTE_MODE";

/// Environment variable overriding `[remote].tag`.
pub const REMOTE_TAG_ENV_VAR: &str = "DEJATEST_REMOTE_TAG";

/// Secret S3/R2 access key ID (environment variable only; never accepted in TOML).
pub const S3_ACCESS_KEY_ID_ENV_VAR: &str = "DEJATEST_S3_ACCESS_KEY_ID";

/// Secret S3/R2 secret access key (environment variable only; never accepted in TOML).
pub const S3_SECRET_ACCESS_KEY_ENV_VAR: &str = "DEJATEST_S3_SECRET_ACCESS_KEY";

/// Optional temporary S3 session token (STS/OIDC; environment variable only).
pub const S3_SESSION_TOKEN_ENV_VAR: &str = "DEJATEST_S3_SESSION_TOKEN";

/// Optional HMAC-SHA256 signing key for verifying remote objects (environment variable only).
pub const REMOTE_SIGNING_KEY_ENV_VAR: &str = "DEJATEST_REMOTE_SIGNING_KEY";

const MAX_URL_BYTES: usize = 512;
const MAX_PREFIX_BYTES: usize = 256;
const MAX_REGION_BYTES: usize = 64;
const MAX_TAG_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RemoteMode {
    Read,
    #[default]
    ReadWrite,
}

impl RemoteMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadWrite => "read-write",
        }
    }
}

/// Raw `[remote]` TOML table. Secret fields are intentionally absent and rejected
/// by `deny_unknown_fields` so credentials cannot be committed in `.dejatest.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRemoteConfig {
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) endpoint: Option<String>,
    #[serde(default)]
    pub(crate) region: Option<String>,
    #[serde(default)]
    pub(crate) mode: Option<String>,
    #[serde(default)]
    pub(crate) tag: Option<String>,
}

/// Validated non-secret `[remote]` settings from config files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteConfig {
    pub bucket: Option<String>,
    pub prefix: String,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub mode: Option<RemoteMode>,
    pub tag: Option<String>,
}

impl RemoteConfig {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bucket.is_none()
            && self.prefix.is_empty()
            && self.endpoint.is_none()
            && self.region.is_none()
            && self.mode.is_none()
            && self.tag.is_none()
    }
}

/// Fully resolved non-secret remote S3/R2 target after merging config + env overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRemoteConfig {
    pub bucket: String,
    pub prefix: String,
    pub endpoint: Option<String>,
    pub region: String,
    pub mode: RemoteMode,
    pub tag: Option<String>,
}

impl ResolvedRemoteConfig {
    /// Object key inside the bucket for a `RemoteCacheKey` hex string.
    #[must_use]
    pub fn object_key(&self, remote_key_hex: &str) -> String {
        if self.prefix.is_empty() {
            format!("{remote_key_hex}.bin.gz")
        } else {
            format!("{}/{remote_key_hex}.bin.gz", self.prefix)
        }
    }

    /// Display URL (`s3://bucket[/prefix]`) safe for stderr / `explain`.
    #[must_use]
    pub fn display_url(&self) -> String {
        if self.prefix.is_empty() {
            format!("s3://{}", self.bucket)
        } else {
            format!("s3://{}/{}", self.bucket, self.prefix)
        }
    }
}

/// S3/R2 credentials and optional signing key loaded strictly from environment
/// variables. Custom `Debug` redacts every secret field.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub signing_key: Option<String>,
}

impl fmt::Debug for RemoteCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteCredentials")
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "signing_key",
                &self.signing_key.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Result of resolving `[remote]` config + `DEJATEST_REMOTE_*` / `DEJATEST_S3_*` env vars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteResolution {
    /// No remote bucket configured.
    NotConfigured,
    /// Remote bucket is configured, but credentials are absent (clean local-only fallback).
    MissingCredentials(ResolvedRemoteConfig),
    /// Remote bucket is configured, but only one of access key ID / secret access key is set.
    IncompleteCredentials {
        config: ResolvedRemoteConfig,
        detail: &'static str,
    },
    /// Invalid `DEJATEST_REMOTE_*` / `DEJATEST_S3_*` environment override (fail-open).
    InvalidEnv(String),
    /// Remote cache is ready to use.
    Ready {
        config: ResolvedRemoteConfig,
        credentials: RemoteCredentials,
    },
}

pub(crate) fn validate_raw_remote(
    raw: RawRemoteConfig,
    label: &'static str,
) -> Result<RemoteConfig, ConfigError> {
    let (bucket, prefix) = match raw.url {
        Some(url) => {
            // Redact raw URL/endpoint values in errors so accidentally embedded
            // credentials (e.g. `https://user:pass@host`) never print to stderr.
            let (b, p) = parse_s3_url(&url).map_err(|reason| ConfigError::InvalidField {
                label,
                field: "remote.url",
                value: "<redacted>".to_string(),
                reason,
            })?;
            (Some(b), p)
        }
        None => (None, String::new()),
    };
    let endpoint = match raw.endpoint {
        Some(ep) => Some(
            validate_endpoint(&ep).map_err(|reason| ConfigError::InvalidField {
                label,
                field: "remote.endpoint",
                value: "<redacted>".to_string(),
                reason,
            })?,
        ),
        None => None,
    };
    let region = match raw.region {
        Some(reg) => Some(
            validate_region(&reg).map_err(|reason| ConfigError::InvalidField {
                label,
                field: "remote.region",
                value: "<redacted>".to_string(),
                reason,
            })?,
        ),
        None => None,
    };
    let mode = match raw.mode {
        Some(m) => Some(
            parse_remote_mode(&m).map_err(|reason| ConfigError::InvalidField {
                label,
                field: "remote.mode",
                value: "<redacted>".to_string(),
                reason,
            })?,
        ),
        None => None,
    };
    let tag = match raw.tag {
        Some(t) => Some(
            validate_tag(&t).map_err(|reason| ConfigError::InvalidField {
                label,
                field: "remote.tag",
                value: "<redacted>".to_string(),
                reason,
            })?,
        ),
        None => None,
    };

    Ok(RemoteConfig {
        bucket,
        prefix,
        endpoint,
        region,
        mode,
        tag,
    })
}

/// Merge repo and local `[remote]` configs; local fields override repo fields.
/// When local sets `url`, both `bucket` and `prefix` come from local so a repo
/// prefix is never combined with a different local bucket.
pub(crate) fn merge_remote_configs(repo: RemoteConfig, local: RemoteConfig) -> RemoteConfig {
    let (bucket, prefix) = if local.bucket.is_some() {
        (local.bucket, local.prefix)
    } else {
        (repo.bucket, repo.prefix)
    };
    RemoteConfig {
        bucket,
        prefix,
        endpoint: local.endpoint.or(repo.endpoint),
        region: local.region.or(repo.region),
        mode: local.mode.or(repo.mode),
        tag: local.tag.or(repo.tag),
    }
}

/// Resolve the active remote cache target and credentials from `base` config
/// plus process environment variables. Empty env vars are treated as unset so
/// CI workflows mapping unavailable fork secrets (`""`) cleanly fall back to
/// local-only execution, while non-UTF-8 values return `InvalidEnv`.
#[must_use]
pub fn resolve_remote_from_env(base: &RemoteConfig) -> RemoteResolution {
    resolve_remote_with_lookup(base, |name| env::var_os(name))
}

pub(crate) fn resolve_remote_with_lookup(
    base: &RemoteConfig,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> RemoteResolution {
    let get = |name: &str| -> Result<Option<String>, String> {
        let Some(raw) = lookup(name) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        raw.into_string()
            .map(Some)
            .map_err(|_| format!("{name} is not valid UTF-8"))
    };

    let url_env = match get(REMOTE_URL_ENV_VAR) {
        Ok(v) => v,
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
    };
    let (bucket, prefix) = match url_env {
        Some(url) => match parse_s3_url(&url) {
            Ok((b, p)) => (Some(b), p),
            Err(reason) => {
                return RemoteResolution::InvalidEnv(format!(
                    "invalid {REMOTE_URL_ENV_VAR}: {reason}"
                ));
            }
        },
        None => (base.bucket.clone(), base.prefix.clone()),
    };

    let Some(bucket) = bucket else {
        return RemoteResolution::NotConfigured;
    };

    let endpoint = match get(S3_ENDPOINT_ENV_VAR) {
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
        Ok(Some(ep)) => match validate_endpoint(&ep) {
            Ok(v) => Some(v),
            Err(reason) => {
                return RemoteResolution::InvalidEnv(format!(
                    "invalid {S3_ENDPOINT_ENV_VAR}: {reason}"
                ));
            }
        },
        Ok(None) => base.endpoint.clone(),
    };

    let region = match get(S3_REGION_ENV_VAR) {
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
        Ok(Some(reg)) => match validate_region(&reg) {
            Ok(v) => v,
            Err(reason) => {
                return RemoteResolution::InvalidEnv(format!(
                    "invalid {S3_REGION_ENV_VAR}: {reason}"
                ));
            }
        },
        Ok(None) => base.region.clone().unwrap_or_else(|| {
            if endpoint.is_some() {
                "auto".to_string()
            } else {
                "us-east-1".to_string()
            }
        }),
    };

    let mode = match get(REMOTE_MODE_ENV_VAR) {
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
        Ok(Some(m)) => match parse_remote_mode(&m) {
            Ok(v) => v,
            Err(reason) => {
                return RemoteResolution::InvalidEnv(format!(
                    "invalid {REMOTE_MODE_ENV_VAR}: {reason}"
                ));
            }
        },
        Ok(None) => base.mode.unwrap_or(RemoteMode::ReadWrite),
    };

    let tag = match get(REMOTE_TAG_ENV_VAR) {
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
        Ok(Some(t)) => match validate_tag(&t) {
            Ok(v) => Some(v),
            Err(reason) => {
                return RemoteResolution::InvalidEnv(format!(
                    "invalid {REMOTE_TAG_ENV_VAR}: {reason}"
                ));
            }
        },
        Ok(None) => base.tag.clone(),
    };

    let config = ResolvedRemoteConfig {
        bucket,
        prefix,
        endpoint,
        region,
        mode,
        tag,
    };

    resolve_credentials(config, &get)
}

fn resolve_credentials(
    config: ResolvedRemoteConfig,
    get: &impl Fn(&str) -> Result<Option<String>, String>,
) -> RemoteResolution {
    let access_key_id = match get(S3_ACCESS_KEY_ID_ENV_VAR) {
        Ok(v) => v,
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
    };
    let secret_access_key = match get(S3_SECRET_ACCESS_KEY_ENV_VAR) {
        Ok(v) => v,
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
    };
    let session_token = match get(S3_SESSION_TOKEN_ENV_VAR) {
        Ok(v) => v,
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
    };
    let signing_key = match get(REMOTE_SIGNING_KEY_ENV_VAR) {
        Ok(v) => v,
        Err(msg) => return RemoteResolution::InvalidEnv(msg),
    };

    match (access_key_id, secret_access_key) {
        (None, None) => RemoteResolution::MissingCredentials(config),
        (Some(_), None) => RemoteResolution::IncompleteCredentials {
            config,
            detail: "DEJATEST_S3_ACCESS_KEY_ID is set without DEJATEST_S3_SECRET_ACCESS_KEY",
        },
        (None, Some(_)) => RemoteResolution::IncompleteCredentials {
            config,
            detail: "DEJATEST_S3_SECRET_ACCESS_KEY is set without DEJATEST_S3_ACCESS_KEY_ID",
        },
        (Some(access_key_id), Some(secret_access_key)) => {
            if !is_valid_access_key_id(&access_key_id) {
                return RemoteResolution::InvalidEnv(format!(
                    "{S3_ACCESS_KEY_ID_ENV_VAR} must contain only visible ASCII characters without `/` or `,`"
                ));
            }
            if session_token
                .as_deref()
                .is_some_and(|tok| !is_visible_ascii(tok))
            {
                return RemoteResolution::InvalidEnv(format!(
                    "{S3_SESSION_TOKEN_ENV_VAR} must contain only visible ASCII characters"
                ));
            }
            if has_control_chars(&secret_access_key)
                || signing_key.as_deref().is_some_and(has_control_chars)
            {
                return RemoteResolution::InvalidEnv(
                    "remote credentials and signing key cannot contain control characters"
                        .to_string(),
                );
            }
            RemoteResolution::Ready {
                config,
                credentials: RemoteCredentials {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    signing_key,
                },
            }
        }
    }
}

fn is_valid_access_key_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'/' | b','))
}

fn is_visible_ascii(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(char::is_control)
}

fn is_safe_url_path_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

pub(crate) fn parse_s3_url(raw: &str) -> Result<(String, String), &'static str> {
    if raw.len() > MAX_URL_BYTES {
        return Err("URL exceeds maximum length of 512 bytes");
    }
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | '\\'))
    {
        return Err("URL cannot contain whitespace, control characters, `?`, `#`, or `\\`");
    }
    let Some(rest) = raw.strip_prefix("s3://") else {
        return Err("expected `s3://<bucket>[/<prefix>]`");
    };
    let (bucket, raw_prefix) = match rest.split_once('/') {
        Some((b, p)) => (b, p),
        None => (rest, ""),
    };
    validate_bucket_name(bucket)?;
    let prefix = validate_prefix(raw_prefix)?;
    Ok((bucket.to_string(), prefix))
}

fn validate_bucket_name(bucket: &str) -> Result<(), &'static str> {
    if bucket.len() < 3 || bucket.len() > 63 {
        return Err("bucket name must be 3 to 63 characters");
    }
    let bytes = bucket.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err("bucket name must start with a lowercase letter or digit");
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err("bucket name must end with a lowercase letter or digit");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
    {
        return Err("bucket name may contain only lowercase letters, digits, `-`, and `.`");
    }
    if bucket.contains("..") {
        return Err("bucket name cannot contain `..`");
    }
    Ok(())
}

fn validate_prefix(raw_prefix: &str) -> Result<String, &'static str> {
    if raw_prefix.is_empty() {
        return Ok(String::new());
    }
    let trimmed = raw_prefix.strip_suffix('/').unwrap_or(raw_prefix);
    if trimmed.len() > MAX_PREFIX_BYTES {
        return Err("key prefix exceeds maximum length of 256 bytes");
    }
    for seg in trimmed.split('/') {
        if !is_safe_url_path_segment(seg) {
            return Err(
                "key prefix segments must use ASCII letters, digits, `-`, `_`, `.`, or `~`",
            );
        }
    }
    Ok(trimmed.to_string())
}

pub(crate) fn validate_endpoint(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > MAX_URL_BYTES {
        return Err("endpoint must be 1 to 512 bytes");
    }
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | '\\' | '%'))
    {
        return Err(
            "endpoint cannot contain whitespace, control characters, `?`, `#`, `%`, or `\\`",
        );
    }
    let (is_http, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (false, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (true, r)
    } else {
        return Err("endpoint must start with `https://` (or loopback `http://`)");
    };

    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, p),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("endpoint host cannot be empty");
    }
    if authority.contains('@') {
        return Err("endpoint cannot embed userinfo credentials (`@`)");
    }

    let host = parse_host_and_optional_port(authority)?;
    if is_http
        && !(host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]")
    {
        return Err("plaintext `http://` endpoints are only permitted for loopback hosts");
    }
    if !path.is_empty() {
        let trimmed_path = path.strip_suffix('/').unwrap_or(path);
        for seg in trimmed_path.split('/') {
            if !is_safe_url_path_segment(seg) {
                return Err(
                    "endpoint path segments must use ASCII letters, digits, `-`, `_`, `.`, or `~`",
                );
            }
        }
    }
    Ok(raw.strip_suffix('/').unwrap_or(raw).to_string())
}

fn parse_host_and_optional_port(authority: &str) -> Result<&str, &'static str> {
    if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return Err("unterminated IPv6 host in endpoint");
        };
        let inner = &authority[1..end];
        if Ipv6Addr::from_str(inner).is_err() {
            return Err("invalid IPv6 host in endpoint");
        }
        let rest = &authority[end + 1..];
        if !rest.is_empty() {
            let Some(port_str) = rest.strip_prefix(':') else {
                return Err("unexpected characters after IPv6 host in endpoint");
            };
            validate_port(port_str)?;
        }
        Ok(&authority[..=end])
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        validate_hostname(host)?;
        validate_port(port_str)?;
        Ok(host)
    } else {
        validate_hostname(authority)?;
        Ok(authority)
    }
}

fn validate_hostname(host: &str) -> Result<(), &'static str> {
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err("invalid host in endpoint");
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return Err("invalid characters in endpoint host");
    }
    Ok(())
}

fn validate_port(port_str: &str) -> Result<(), &'static str> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid port in endpoint");
    }
    let port: u16 = port_str.parse().map_err(|_| "port out of range")?;
    if port == 0 {
        return Err("port cannot be 0");
    }
    Ok(())
}

pub(crate) fn validate_region(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > MAX_REGION_BYTES {
        return Err("region must be 1 to 64 characters");
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("region may contain only ASCII letters, digits, `-`, and `_`");
    }
    Ok(raw.to_string())
}

pub(crate) fn parse_remote_mode(raw: &str) -> Result<RemoteMode, &'static str> {
    match raw {
        "read" => Ok(RemoteMode::Read),
        "read-write" => Ok(RemoteMode::ReadWrite),
        _ => Err("expected \"read\" or \"read-write\""),
    }
}

pub(crate) fn validate_tag(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > MAX_TAG_BYTES {
        return Err("tag must be 1 to 128 bytes");
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("tag cannot contain whitespace or control characters");
    }
    Ok(raw.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn remote_url_endpoint_and_env_resolution() {
        assert_eq!(
            parse_s3_url("s3://my-cache-bucket/team/repo/").unwrap(),
            ("my-cache-bucket".to_string(), "team/repo".to_string())
        );
        assert_eq!(
            parse_s3_url("s3://my-bucket").unwrap(),
            ("my-bucket".to_string(), String::new())
        );
        for bad_url in [
            "https://my-bucket/prefix",
            "s3://ab",
            "s3://UPPER",
            "s3://bad..bucket",
            "s3://-leading",
            "s3://my-bucket//",
            "s3://my-bucket/a/../b",
            "s3://my-bucket/a//b",
            "s3://my-bucket/foo//",
            "s3://my-bucket/a%20b",
            "s3://my-bucket/a?x=1",
        ] {
            assert!(parse_s3_url(bad_url).is_err(), "expected reject: {bad_url}");
        }

        assert_eq!(
            validate_endpoint("https://acct.r2.cloudflarestorage.com/").unwrap(),
            "https://acct.r2.cloudflarestorage.com"
        );
        assert_eq!(
            validate_endpoint("http://127.0.0.1:9000/").unwrap(),
            "http://127.0.0.1:9000"
        );
        assert_eq!(
            validate_endpoint("http://localhost:9000").unwrap(),
            "http://localhost:9000"
        );
        assert_eq!(
            validate_endpoint("http://[::1]:9000").unwrap(),
            "http://[::1]:9000"
        );
        for bad_ep in [
            "http://r2.example.com",
            "http://localhost.evil.com:9000",
            "http://127.0.0.1.evil.com:9000",
            "https://user:pass@r2.example.com",
            "https://r2.example.com?q=1",
            "https://r2.example.com#frag",
            "https://",
            "https://[bad]",
            "https://[zzz]:9000",
            "https://a%zz,b",
            "https://h//",
            "https://h/%2e%2e/x",
            "https://h//a/./b",
            "https://h/foo//",
            "https://h/é{x}",
            "https://r2.example.com:0",
            "https://r2.example.com/a/../b",
            "ftp://r2.example.com",
        ] {
            assert!(
                validate_endpoint(bad_ep).is_err(),
                "expected reject: {bad_ep}"
            );
        }

        // Merge: local URL replaces repo bucket + prefix atomically.
        let repo = RemoteConfig {
            bucket: Some("repo-bkt".into()),
            prefix: "repo/pfx".into(),
            endpoint: Some("https://repo.r2.cloudflarestorage.com".into()),
            region: Some("auto".into()),
            mode: Some(RemoteMode::Read),
            tag: Some("v1".into()),
        };
        let local = RemoteConfig {
            bucket: Some("local-bkt".into()),
            prefix: String::new(),
            mode: Some(RemoteMode::ReadWrite),
            ..RemoteConfig::default()
        };
        let merged = merge_remote_configs(repo, local);
        assert_eq!(merged.bucket.as_deref(), Some("local-bkt"));
        assert_eq!(merged.prefix, "");
        assert_eq!(
            merged.endpoint.as_deref(),
            Some("https://repo.r2.cloudflarestorage.com")
        );
        assert_eq!(merged.mode, Some(RemoteMode::ReadWrite));
        assert_eq!(merged.tag.as_deref(), Some("v1"));

        assert_env_overrides_and_redaction(&merged);
    }

    fn assert_env_overrides_and_redaction(base: &RemoteConfig) {
        // Empty env vars (like unavailable GitHub Actions fork secrets) act as unset.
        let mut env_map: HashMap<&str, OsString> = HashMap::from([
            (S3_ACCESS_KEY_ID_ENV_VAR, OsString::new()),
            (S3_SECRET_ACCESS_KEY_ENV_VAR, OsString::new()),
            (REMOTE_TAG_ENV_VAR, OsString::new()),
        ]);
        let missing = resolve_remote_with_lookup(base, |k| env_map.get(k).cloned());
        assert!(matches!(missing, RemoteResolution::MissingCredentials(_)));

        // Setting only one credential reports IncompleteCredentials.
        env_map.insert(S3_ACCESS_KEY_ID_ENV_VAR, OsString::from("AKIA_TEST"));
        let incomplete = resolve_remote_with_lookup(base, |k| env_map.get(k).cloned());
        assert!(matches!(
            incomplete,
            RemoteResolution::IncompleteCredentials { .. }
        ));

        // Full credentials + env overrides resolve cleanly and redact Debug output.
        env_map.insert(
            S3_SECRET_ACCESS_KEY_ENV_VAR,
            OsString::from("SUPER_SECRET_KEY"),
        );
        env_map.insert(S3_SESSION_TOKEN_ENV_VAR, OsString::from("SESSION_TOK"));
        env_map.insert(REMOTE_SIGNING_KEY_ENV_VAR, OsString::from("HMAC_SECRET"));
        env_map.insert(REMOTE_MODE_ENV_VAR, OsString::from("read"));
        env_map.insert(REMOTE_TAG_ENV_VAR, OsString::from("ubuntu-24.04"));
        let ready = resolve_remote_with_lookup(base, |k| env_map.get(k).cloned());
        match ready {
            RemoteResolution::Ready {
                config,
                credentials,
            } => {
                assert_eq!(config.bucket, "local-bkt");
                assert_eq!(config.region, "auto");
                assert_eq!(config.mode, RemoteMode::Read);
                assert_eq!(config.tag.as_deref(), Some("ubuntu-24.04"));
                assert_eq!(config.object_key("abcdef"), "abcdef.bin.gz");
                let dbg = format!("{credentials:?}");
                assert!(
                    !dbg.contains("AKIA_TEST")
                        && !dbg.contains("SUPER_SECRET_KEY")
                        && !dbg.contains("SESSION_TOK")
                        && !dbg.contains("HMAC_SECRET"),
                    "Debug output must redact secrets: {dbg}"
                );
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // Strict credential character checks: reject `/`, `,`, spaces in access key ID
        // and control chars (including trailing newline) in signing key.
        let mut bad_ak = env_map.clone();
        bad_ak.insert(S3_ACCESS_KEY_ID_ENV_VAR, OsString::from("ak/bad,x"));
        assert!(matches!(
            resolve_remote_with_lookup(base, |k| bad_ak.get(k).cloned()),
            RemoteResolution::InvalidEnv(_)
        ));
        let mut bad_sig = env_map.clone();
        bad_sig.insert(REMOTE_SIGNING_KEY_ENV_VAR, OsString::from("secret\n"));
        assert!(matches!(
            resolve_remote_with_lookup(base, |k| bad_sig.get(k).cloned()),
            RemoteResolution::InvalidEnv(_)
        ));
        let mut unicode_ctrl_sig = env_map.clone();
        unicode_ctrl_sig.insert(REMOTE_SIGNING_KEY_ENV_VAR, OsString::from("secret\u{0085}"));
        assert!(matches!(
            resolve_remote_with_lookup(base, |k| unicode_ctrl_sig.get(k).cloned()),
            RemoteResolution::InvalidEnv(_)
        ));
        let mut non_ascii_tok = env_map.clone();
        non_ascii_tok.insert(S3_SESSION_TOKEN_ENV_VAR, OsString::from("tok-é"));
        assert!(matches!(
            resolve_remote_with_lookup(base, |k| non_ascii_tok.get(k).cloned()),
            RemoteResolution::InvalidEnv(_)
        ));

        // Non-UTF-8 env values must fail with InvalidEnv, never silently act as unset.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut non_utf8_sig = env_map.clone();
            non_utf8_sig.insert(REMOTE_SIGNING_KEY_ENV_VAR, OsString::from_vec(vec![0xff]));
            assert!(matches!(
                resolve_remote_with_lookup(base, |k| non_utf8_sig.get(k).cloned()),
                RemoteResolution::InvalidEnv(_)
            ));
            let mut non_utf8_mode = env_map.clone();
            non_utf8_mode.insert(REMOTE_MODE_ENV_VAR, OsString::from_vec(vec![0xfe]));
            assert!(matches!(
                resolve_remote_with_lookup(base, |k| non_utf8_mode.get(k).cloned()),
                RemoteResolution::InvalidEnv(_)
            ));
        }

        // Invalid env override returns InvalidEnv (fail-open).
        env_map.insert(REMOTE_MODE_ENV_VAR, OsString::from("bogus"));
        assert!(matches!(
            resolve_remote_with_lookup(base, |k| env_map.get(k).cloned()),
            RemoteResolution::InvalidEnv(_)
        ));
    }
}
