#![cfg(unix)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

const GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "dejatest-remote-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dejatest_bin() -> &'static str {
    env!("CARGO_BIN_EXE_dejatest")
}

fn apply_isolated_git_env(cmd: &mut Command) {
    for var in GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir());
}

fn run_git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    apply_isolated_git_env(&mut cmd);
    let out = cmd
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(dir: &Path, files: &[(&str, &str)]) {
    run_git(dir, &["init", "-q"]);
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
    }
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-q", "-m", "init"]);
}

fn spawn_dejatest_with_env(cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(dejatest_bin());
    apply_isolated_git_env(&mut cmd);
    cmd.env_remove("DEJATEST_ACTIVE")
        .env_remove("DEJATEST_FRESH")
        .env_remove("DEJATEST_DISABLE")
        .env_remove("DEJATEST_VERBOSE");
    for var in dejatest::key::DEFAULT_ENV_VARS {
        cmd.env_remove(var);
    }
    for (k, _) in std::env::vars_os() {
        let s = k.to_string_lossy();
        if s.starts_with("DEJATEST_REMOTE_") || s.starts_with("DEJATEST_S3_") {
            cmd.env_remove(k);
        }
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn run_dejatest_with_env(cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    spawn_dejatest_with_env(cwd, args, extra_env)
        .wait_with_output()
        .unwrap()
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn header_count(&self, name: &str) -> usize {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .count()
    }
}

#[derive(Debug, Clone)]
enum MockMode {
    Normal,
    Status(u16),
    Redirect(String),
    CorruptGzip,
    GzipBomb,
    StripSignatureOnGet,
    TamperSignatureOnGet,
    /// Delay GET until `gate_file` exists, creating `entered_file` first so tests
    /// can mutate the working tree deterministically while GET is in flight.
    GatedGet {
        entered_file: PathBuf,
        gate_file: PathBuf,
    },
    /// Delay PUT for `delay`, creating `entered_file` first so tests can run a
    /// concurrent caller while PUT is in flight.
    SlowPut {
        entered_file: PathBuf,
        delay: Duration,
    },
    /// Redirect with an arbitrary 3xx status code.
    RedirectStatus {
        status: u16,
        location: String,
    },
}

#[derive(Default)]
struct MockState {
    objects: HashMap<String, (Vec<u8>, Option<String>)>,
    requests: Vec<RecordedRequest>,
    mode: Option<MockMode>,
}

struct MockS3Server {
    addr: String,
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockS3Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();

        let state = Arc::new(Mutex::new(MockState {
            mode: Some(MockMode::Normal),
            ..MockState::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        handle_connection(stream, &thread_state);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn set_mode(&self, mode: MockMode) {
        self.state.lock().unwrap().mode = Some(mode);
    }

    fn stored_paths(&self) -> Vec<String> {
        self.state.lock().unwrap().objects.keys().cloned().collect()
    }

    fn insert_raw_object(&self, path: String, body: Vec<u8>, sig: Option<String>) {
        self.state.lock().unwrap().objects.insert(path, (body, sig));
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    fn clear_requests(&self) {
        self.state.lock().unwrap().requests.clear();
    }

    fn count_method(&self, method: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.method == method)
            .count()
    }
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn parse_http_request(stream: &TcpStream) -> Option<ParsedHttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return None;
    }
    Some(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn handle_connection(mut stream: TcpStream, state: &Arc<Mutex<MockState>>) {
    let Some(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    }) = parse_http_request(&stream)
    else {
        return;
    };
    let sig_header = headers
        .iter()
        .find(|(k, _)| k == "x-amz-meta-dejatest-sig")
        .map(|(_, v)| v.clone());

    let mode = {
        let mut guard = state.lock().unwrap();
        guard.requests.push(RecordedRequest {
            method: method.clone(),
            path: path.clone(),
            headers,
        });
        guard.mode.clone().unwrap_or(MockMode::Normal)
    };

    match mode {
        MockMode::Status(code) => {
            write_http_response(&mut stream, code, &[], b"error");
        }
        MockMode::Redirect(location) => {
            write_http_response(&mut stream, 302, &[("Location", &location)], b"");
        }
        MockMode::RedirectStatus { status, location } => {
            write_http_response(&mut stream, status, &[("Location", &location)], b"");
        }
        MockMode::GatedGet {
            entered_file,
            gate_file,
        } => {
            if method == "GET" {
                let _ = fs::write(&entered_file, b"in-get");
                let deadline = Instant::now() + Duration::from_secs(4);
                while !gate_file.exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            serve_object_request(
                &mut stream,
                state,
                &MockMode::Normal,
                &method,
                path,
                body,
                sig_header,
            );
        }
        MockMode::SlowPut {
            entered_file,
            delay,
        } => {
            if method == "PUT" {
                let _ = fs::write(&entered_file, b"in-put");
                thread::sleep(delay);
            }
            serve_object_request(
                &mut stream,
                state,
                &MockMode::Normal,
                &method,
                path,
                body,
                sig_header,
            );
        }
        MockMode::CorruptGzip if method == "GET" => {
            write_http_response(&mut stream, 200, &[], b"not-valid-gzip-bytes");
        }
        MockMode::GzipBomb if method == "GET" => {
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            let chunk = vec![0u8; 1024 * 1024];
            for _ in 0..18 {
                enc.write_all(&chunk).unwrap();
            }
            let bomb = enc.finish().unwrap();
            write_http_response(&mut stream, 200, &[], &bomb);
        }
        MockMode::Normal | MockMode::StripSignatureOnGet | MockMode::TamperSignatureOnGet => {
            serve_object_request(&mut stream, state, &mode, &method, path, body, sig_header);
        }
        _ => {
            write_http_response(&mut stream, 405, &[], b"method not allowed");
        }
    }
}

fn serve_object_request(
    stream: &mut TcpStream,
    state: &Arc<Mutex<MockState>>,
    mode: &MockMode,
    method: &str,
    path: String,
    body: Vec<u8>,
    sig_header: Option<String>,
) {
    match method {
        "PUT" => {
            state
                .lock()
                .unwrap()
                .objects
                .insert(path, (body, sig_header));
            write_http_response(stream, 200, &[], b"");
        }
        "GET" => {
            let found = state.lock().unwrap().objects.get(&path).cloned();
            if let Some((data, sig)) = found {
                let mut resp_headers: Vec<(&str, String)> = Vec::new();
                match (mode, sig) {
                    (MockMode::Normal, Some(s)) => {
                        resp_headers.push(("x-amz-meta-dejatest-sig", s));
                    }
                    (MockMode::TamperSignatureOnGet, Some(mut s)) => {
                        let flipped = if s.starts_with('0') { '1' } else { '0' };
                        s.replace_range(0..1, &flipped.to_string());
                        resp_headers.push(("x-amz-meta-dejatest-sig", s));
                    }
                    _ => {}
                }
                let header_refs: Vec<(&str, &str)> =
                    resp_headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
                write_http_response(stream, 200, &header_refs, &data);
            } else {
                write_http_response(stream, 404, &[], b"not found");
            }
        }
        _ => write_http_response(stream, 405, &[], b"method not allowed"),
    }
}

fn write_http_response(stream: &mut TcpStream, status: u16, headers: &[(&str, &str)], body: &[u8]) {
    let reason = match status {
        200 => "OK",
        302 => "Found",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[test]
fn remote_cross_repo_hit_write_through_modes_rules_and_fresh() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://test-cache/prefix\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n\n[[rules]]\ncommand = [\"sh\", \"-c\", \"echo local-only*\"]\nremote = false\n"
    );

    let repo_a = TempDir::new("repo-a");
    let repo_b = TempDir::new("repo-b");
    init_repo(
        &repo_a.0,
        &[("app.txt", "v1\n"), (".dejatest.toml", &config_toml)],
    );
    init_repo(
        &repo_b.0,
        &[("app.txt", "v1\n"), (".dejatest.toml", &config_toml)],
    );

    let creds = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_TEST_KEY"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_TEST_VALUE"),
        ("DEJATEST_S3_SESSION_TOKEN", "SESSION_TOK_123"),
    ];

    // 1. Repo A misses locally & remotely, runs command, stores locally & uploads.
    let marker_a = TempDir::new("marker-a");
    let marker_path = marker_a.0.join("count").to_string_lossy().into_owned();
    let run_a_script = r#"echo ran >> "$1" && cat app.txt"#;
    let out_a = run_dejatest_with_env(
        &repo_a.0,
        &[
            "--verbose",
            "--",
            "sh",
            "-c",
            run_a_script,
            "_",
            &marker_path,
        ],
        &creds,
    );
    assert!(out_a.status.success(), "{out_a:?}");
    assert_eq!(String::from_utf8_lossy(&out_a.stdout), "v1\n");
    let err_a = String::from_utf8_lossy(&out_a.stderr);
    assert!(err_a.contains("uploaded to remote"), "{err_a}");
    assert_eq!(server.count_method("GET"), 1);
    assert_eq!(server.count_method("PUT"), 1);

    // Verify SigV4 headers & single Host header on PUT.
    let reqs = server.requests();
    let put = reqs.iter().find(|r| r.method == "PUT").unwrap();
    assert!(put.path.starts_with("/test-cache/prefix/"), "{}", put.path);
    assert!(put.path.ends_with(".bin.gz"), "{}", put.path);
    assert_eq!(put.header_count("host"), 1, "headers: {:?}", put.headers);
    assert_eq!(put.header("host"), Some(server.addr.as_str()));
    assert!(
        put.header("authorization")
            .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 Credential=AKIA_TEST_KEY/")),
        "auth: {:?}",
        put.header("authorization")
    );
    assert!(put.header("x-amz-date").is_some());
    assert!(put.header("x-amz-content-sha256").is_some());
    assert_eq!(put.header("x-amz-security-token"), Some("SESSION_TOK_123"));

    // 2. Repo B (separate repo, cold local cache!) runs the SAME command -> remote HIT!
    // (Use the exact same command args so keys match; marker_a must NOT get a second line.)
    server.clear_requests();
    let out_b1 = run_dejatest_with_env(
        &repo_b.0,
        &[
            "--verbose",
            "--",
            "sh",
            "-c",
            run_a_script,
            "_",
            &marker_path,
        ],
        &creds,
    );
    assert!(out_b1.status.success(), "{out_b1:?}");
    assert_eq!(String::from_utf8_lossy(&out_b1.stdout), "v1\n");
    let err_b1 = String::from_utf8_lossy(&out_b1.stderr);
    assert!(
        err_b1.contains("dejatest: cached (remote, tree "),
        "{err_b1}"
    );
    assert_eq!(server.count_method("GET"), 1);
    assert_eq!(server.count_method("PUT"), 0);
    assert_eq!(
        fs::read_to_string(marker_a.0.join("count")).unwrap(),
        "ran\n",
        "command must not have executed on remote hit"
    );

    // 3. Second run in Repo B hits LOCAL cache (write-through): 0 remote requests!
    server.clear_requests();
    let out_b2 = run_dejatest_with_env(
        &repo_b.0,
        &["--", "sh", "-c", run_a_script, "_", &marker_path],
        &creds,
    );
    assert!(out_b2.status.success());
    let err_b2 = String::from_utf8_lossy(&out_b2.stderr);
    assert!(
        err_b2.contains("dejatest: cached (tree ") && !err_b2.contains("remote,"),
        "{err_b2}"
    );
    assert_eq!(server.requests().len(), 0);

    // 4. Editing app.txt in Repo B gives a real miss explanation because write-through
    // populated `last/` history; read-only mode issues GET (404) and NEVER PUT.
    assert_write_through_miss_and_read_only(&server, &repo_b.0, run_a_script, &marker_path);
}

fn assert_write_through_miss_and_read_only(
    server: &MockS3Server,
    repo_b: &Path,
    run_a_script: &str,
    marker_path: &str,
) {
    fs::write(repo_b.join("app.txt"), "v2\n").unwrap();
    let read_only_env = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_TEST_KEY"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_TEST_VALUE"),
        ("DEJATEST_REMOTE_MODE", "read"),
    ];
    server.clear_requests();
    let out_b3 = run_dejatest_with_env(
        repo_b,
        &[
            "--verbose",
            "--",
            "sh",
            "-c",
            run_a_script,
            "_",
            marker_path,
        ],
        &read_only_env,
    );
    assert!(out_b3.status.success());
    assert_eq!(String::from_utf8_lossy(&out_b3.stdout), "v2\n");
    let err_b3 = String::from_utf8_lossy(&out_b3.stderr);
    assert!(err_b3.contains("tree changed: app.txt"), "{err_b3}");
    assert_eq!(server.count_method("GET"), 1);
    assert_eq!(server.count_method("PUT"), 0);
}

#[test]
fn remote_rule_disable_and_fresh_override() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://test-cache/prefix\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n\n[[rules]]\ncommand = [\"sh\", \"-c\", \"echo local-only*\"]\nremote = false\n"
    );
    let repo_a = TempDir::new("fresh-a");
    let repo_c = TempDir::new("fresh-c");
    init_repo(
        &repo_a.0,
        &[("app.txt", "v1\n"), (".dejatest.toml", &config_toml)],
    );
    init_repo(
        &repo_c.0,
        &[("app.txt", "v1\n"), (".dejatest.toml", &config_toml)],
    );
    let creds = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_TEST_KEY"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_TEST_VALUE"),
    ];

    // `remote = false` rule issues 0 GETs and 0 PUTs, while still caching locally.
    let local_rule_first =
        run_dejatest_with_env(&repo_a.0, &["--", "sh", "-c", "echo local-only"], &creds);
    let local_rule_second =
        run_dejatest_with_env(&repo_a.0, &["--", "sh", "-c", "echo local-only"], &creds);
    assert!(local_rule_first.status.success() && local_rule_second.status.success());
    assert!(String::from_utf8_lossy(&local_rule_second.stderr).contains("dejatest: cached (tree "));
    assert_eq!(server.requests().len(), 0);

    let out_fresh = run_dejatest_with_env(
        &repo_a.0,
        &["--fresh", "--verbose", "--", "sh", "-c", "echo fresh-pass"],
        &creds,
    );
    assert!(out_fresh.status.success());
    assert_eq!(server.count_method("GET"), 0);
    assert_eq!(server.count_method("PUT"), 1);

    server.clear_requests();
    let out_c = run_dejatest_with_env(&repo_c.0, &["--", "sh", "-c", "echo fresh-pass"], &creds);
    assert!(out_c.status.success());
    assert_eq!(String::from_utf8_lossy(&out_c.stdout), "fresh-pass\n");
    assert!(String::from_utf8_lossy(&out_c.stderr).contains("dejatest: cached (remote, tree "));
}

#[test]
fn remote_hmac_signing_and_fail_open_resilience() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://signed-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );

    let repo_a = TempDir::new("sig-a");
    let repo_b = TempDir::new("sig-b");
    let repo_c = TempDir::new("sig-c");
    let repo_d = TempDir::new("sig-d");
    for r in [&repo_a.0, &repo_b.0, &repo_c.0, &repo_d.0] {
        init_repo(r, &[("f.txt", "ok\n"), (".dejatest.toml", &config_toml)]);
    }

    let signed_env = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_SIG"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_SIG"),
        ("DEJATEST_REMOTE_SIGNING_KEY", "team-hmac-secret-1"),
    ];

    // Upload signed entry from Repo A.
    let out_a = run_dejatest_with_env(&repo_a.0, &["--", "cat", "f.txt"], &signed_env);
    assert!(out_a.status.success());
    let put = server
        .requests()
        .into_iter()
        .find(|r| r.method == "PUT")
        .unwrap();
    let sig_val = put.header("x-amz-meta-dejatest-sig").unwrap();
    assert_eq!(sig_val.len(), 64, "expected 64-char hex HMAC: {sig_val}");

    // Repo B with matching signing key gets a remote hit.
    let out_b = run_dejatest_with_env(&repo_b.0, &["--", "cat", "f.txt"], &signed_env);
    assert!(out_b.status.success());
    assert!(String::from_utf8_lossy(&out_b.stderr).contains("dejatest: cached (remote, tree "));

    // Repo C with WRONG signing key rejects remote object & runs locally (fail-open).
    let wrong_key_env = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_SIG"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_SIG"),
        ("DEJATEST_REMOTE_SIGNING_KEY", "wrong-secret"),
        ("DEJATEST_REMOTE_MODE", "read"),
    ];
    let out_c = run_dejatest_with_env(
        &repo_c.0,
        &["--verbose", "--", "cat", "f.txt"],
        &wrong_key_env,
    );
    assert!(out_c.status.success());
    let err_c = String::from_utf8_lossy(&out_c.stderr);
    assert!(err_c.contains("invalid object signature"), "{err_c}");
    assert!(!err_c.contains("cached (remote"), "{err_c}");

    // Tampered signature header rejected.
    server.set_mode(MockMode::TamperSignatureOnGet);
    let out_tamper = run_dejatest_with_env(
        &repo_d.0,
        &["--verbose", "--", "cat", "f.txt"],
        &[
            ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_SIG"),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_SIG"),
            ("DEJATEST_REMOTE_SIGNING_KEY", "team-hmac-secret-1"),
            ("DEJATEST_REMOTE_MODE", "read"),
        ],
    );
    assert!(out_tamper.status.success());
    let err_tamper = String::from_utf8_lossy(&out_tamper.stderr);
    assert!(
        err_tamper.contains("invalid object signature"),
        "{err_tamper}"
    );

    // Missing signature header rejected when signing key is configured.
    server.set_mode(MockMode::StripSignatureOnGet);
    let repo_e = TempDir::new("sig-e");
    init_repo(
        &repo_e.0,
        &[("f.txt", "ok\n"), (".dejatest.toml", &config_toml)],
    );
    let out_missing = run_dejatest_with_env(
        &repo_e.0,
        &["--verbose", "--", "cat", "f.txt"],
        &[
            ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_SIG"),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_SIG"),
            ("DEJATEST_REMOTE_SIGNING_KEY", "team-hmac-secret-1"),
            ("DEJATEST_REMOTE_MODE", "read"),
        ],
    );
    assert!(out_missing.status.success());
    assert!(
        String::from_utf8_lossy(&out_missing.stderr).contains("missing object signature"),
        "{}",
        String::from_utf8_lossy(&out_missing.stderr)
    );
}

#[test]
fn remote_fail_open_faults_and_uncacheable_runs_never_upload() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://fault-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );

    // Fault injection: 500, 302 redirect (must NOT follow!), corrupt gzip, gzip bomb.
    let sentinel = MockS3Server::start();
    let basic_env = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_SIG"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_SIG"),
    ];
    for (label, mode, expected_msg) in [
        ("status500", MockMode::Status(500), "HTTP 500"),
        (
            "redirect",
            MockMode::Redirect(format!("{}/stolen", sentinel.endpoint())),
            "unexpected redirect",
        ),
        ("corrupt", MockMode::CorruptGzip, "corrupt gzip"),
        ("bomb", MockMode::GzipBomb, "exceeds maximum size"),
    ] {
        server.set_mode(mode);
        let r = TempDir::new(label);
        init_repo(&r.0, &[("f.txt", "ok\n"), (".dejatest.toml", &config_toml)]);
        let out = run_dejatest_with_env(&r.0, &["--verbose", "--", "cat", "f.txt"], &basic_env);
        assert!(out.status.success(), "{label}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(expected_msg), "{label}: {err}");
        assert!(!err.contains("SECRET_SIG"), "{label} leaked secret: {err}");
    }
    assert_eq!(
        sentinel.requests().len(),
        0,
        "dejatest MUST NEVER follow HTTP redirects with SigV4 credentials"
    );

    // Empty fork-PR credentials and invalid env fail open with 0 network calls.
    server.set_mode(MockMode::Normal);
    server.clear_requests();
    let repo_fork = TempDir::new("fork-pr");
    init_repo(
        &repo_fork.0,
        &[("f.txt", "ok\n"), (".dejatest.toml", &config_toml)],
    );
    let out_fork = run_dejatest_with_env(
        &repo_fork.0,
        &["--", "cat", "f.txt"],
        &[
            ("DEJATEST_S3_ACCESS_KEY_ID", ""),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", ""),
        ],
    );
    assert!(out_fork.status.success());
    assert_eq!(server.requests().len(), 0);

    // Failed and dirty-tree runs are NEVER uploaded.
    let out_fail = run_dejatest_with_env(&repo_fork.0, &["--", "false"], &basic_env);
    assert!(!out_fail.status.success());
    let out_dirty = run_dejatest_with_env(
        &repo_fork.0,
        &["--", "sh", "-c", "echo dirty > dirty.txt"],
        &basic_env,
    );
    assert!(out_dirty.status.success());
    assert_eq!(server.count_method("PUT"), 0);
}

#[test]
fn remote_hashes_gitignored_in_repo_executable_and_explain_is_offline() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://tool-cache/sub\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\ntag = \"rust-1.89\"\n\n[[rules]]\ncommand = [\"echo\", \"no-remote\"]\nremote = false\n"
    );

    let repo_a = TempDir::new("bin-a");
    let repo_b = TempDir::new("bin-b");
    for (dir, version) in [(&repo_a.0, "v1"), (&repo_b.0, "v2")] {
        init_repo(
            dir,
            &[
                (".gitignore", "tool.sh\n"),
                (".dejatest.toml", &config_toml),
            ],
        );
        let tool = dir.join("tool.sh");
        fs::write(&tool, format!("#!/bin/sh\necho {version}\n")).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let env = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_TOOL"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_TOOL"),
        ("DEJATEST_REMOTE_SIGNING_KEY", "sign-key"),
    ];

    // 1. `dejatest explain` must be 100% offline (0 HTTP requests) and render Remote:.
    server.clear_requests();
    let exp_ready = run_dejatest_with_env(&repo_a.0, &["explain", "--", "./tool.sh"], &env);
    assert!(exp_ready.status.success());
    let s_ready = String::from_utf8_lossy(&exp_ready.stdout);
    assert!(
        s_ready.contains("Remote:     s3://tool-cache/sub (read-write, signed, key ")
            && s_ready.contains("tag rust-1.89"),
        "{s_ready}"
    );
    assert!(!s_ready.contains("SECRET_TOOL") && !s_ready.contains("sign-key"));

    let exp_nocred = run_dejatest_with_env(&repo_a.0, &["explain", "--", "./tool.sh"], &[]);
    assert!(exp_nocred.status.success());
    assert!(
        String::from_utf8_lossy(&exp_nocred.stdout).contains("no credentials; local-only"),
        "{}",
        String::from_utf8_lossy(&exp_nocred.stdout)
    );

    let exp_disabled =
        run_dejatest_with_env(&repo_a.0, &["explain", "--", "echo", "no-remote"], &env);
    assert!(exp_disabled.status.success());
    assert!(
        String::from_utf8_lossy(&exp_disabled.stdout).contains("Remote:     disabled by rule"),
        "{}",
        String::from_utf8_lossy(&exp_disabled.stdout)
    );
    assert_eq!(
        server.requests().len(),
        0,
        "dejatest explain must never make network calls"
    );

    // 2. Gitignored in-repo executable with different content must NOT collide remotely.
    let out_a = run_dejatest_with_env(&repo_a.0, &["--", "./tool.sh"], &env);
    assert!(out_a.status.success());
    assert_eq!(String::from_utf8_lossy(&out_a.stdout), "v1\n");

    let out_b = run_dejatest_with_env(&repo_b.0, &["--", "./tool.sh"], &env);
    assert!(out_b.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out_b.stdout),
        "v2\n",
        "different gitignored ./tool.sh must not get stale v1 from remote"
    );
    assert!(!String::from_utf8_lossy(&out_b.stderr).contains("cached (remote"));

    // 3. Unreachable loopback port fails open cleanly and skips redundant PUT.
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let repo_dead = TempDir::new("dead-port");
    init_repo(&repo_dead.0, &[("a.txt", "hi\n")]);
    let out_dead = run_dejatest_with_env(
        &repo_dead.0,
        &["--verbose", "--", "cat", "a.txt"],
        &[
            ("DEJATEST_REMOTE_URL", "s3://dead-bucket"),
            (
                "DEJATEST_S3_ENDPOINT",
                &format!("http://127.0.0.1:{dead_port}"),
            ),
            ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_DEAD"),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_DEAD"),
        ],
    );
    assert!(out_dead.status.success());
    assert_eq!(String::from_utf8_lossy(&out_dead.stdout), "hi\n");
    let err_dead = String::from_utf8_lossy(&out_dead.stderr);
    assert!(
        err_dead.contains("remote fetch skipped (connection refused)"),
        "{err_dead}"
    );
    assert!(
        err_dead.contains("remote upload skipped (remote unreachable during fetch)"),
        "{err_dead}"
    );
}

#[test]
fn remote_invalidation_prevents_resurrection_after_fail_or_dirty_in_both_modes() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://inv-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let gate_dir = TempDir::new("inv-gate");
    let mode_file = gate_dir.0.join("mode");
    let mode_path = mode_file.to_string_lossy().into_owned();

    // Command reads an external flag file so the git tree stays identical while
    // behaviour switches between pass, fail (exit 7), and dirty-tree.
    let cmd_script = r#"m=$(cat "$1"); case "$m" in pass) echo ok;; fail) exit 7;; dirty) echo x > dirty.txt;; esac"#;

    for remote_mode in ["read-write", "read"] {
        let repo = TempDir::new(&format!("inv-{remote_mode}"));
        init_repo(
            &repo.0,
            &[("f.txt", "1\n"), (".dejatest.toml", &config_toml)],
        );

        // Seed the remote cache from a separate repo in read-write mode.
        let seeder = TempDir::new(&format!("seed-{remote_mode}"));
        init_repo(
            &seeder.0,
            &[("f.txt", "1\n"), (".dejatest.toml", &config_toml)],
        );
        fs::write(&mode_file, "pass").unwrap();
        let seed_env = [
            ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_INV"),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_INV"),
        ];
        assert!(
            run_dejatest_with_env(
                &seeder.0,
                &["--", "sh", "-c", cmd_script, "_", &mode_path],
                &seed_env
            )
            .status
            .success()
        );

        let run_env = [
            ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_INV"),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_INV"),
            ("DEJATEST_REMOTE_MODE", remote_mode),
        ];

        // 1. Remote hit works initially.
        let hit = run_dejatest_with_env(
            &repo.0,
            &["--", "sh", "-c", cmd_script, "_", &mode_path],
            &run_env,
        );
        assert!(hit.status.success());
        assert!(String::from_utf8_lossy(&hit.stderr).contains("cached (remote, tree "));

        // 2. `--fresh` fails with exit 7 -> invalidates local entry AND suppresses remote refetch.
        fs::write(&mode_file, "fail").unwrap();
        let failed = run_dejatest_with_env(
            &repo.0,
            &["--fresh", "--", "sh", "-c", cmd_script, "_", &mode_path],
            &run_env,
        );
        assert_eq!(failed.status.code(), Some(7));

        // 3. Next plain run MUST NOT resurrect the remote pass (must fail with 7, 0 GETs).
        server.clear_requests();
        let retry = run_dejatest_with_env(
            &repo.0,
            &["--verbose", "--", "sh", "-c", cmd_script, "_", &mode_path],
            &run_env,
        );
        assert_eq!(retry.status.code(), Some(7), "{retry:?}");
        assert_eq!(server.count_method("GET"), 0);

        // 4. Subsequent pass clears the invalidation marker and caches locally again.
        fs::write(&mode_file, "pass").unwrap();
        let recovered = run_dejatest_with_env(
            &repo.0,
            &["--", "sh", "-c", cmd_script, "_", &mode_path],
            &run_env,
        );
        assert!(recovered.status.success());

        // 5. Dirty-tree `--fresh` also prevents remote resurrection.
        fs::write(&mode_file, "dirty").unwrap();
        let dirty = run_dejatest_with_env(
            &repo.0,
            &["--fresh", "--", "sh", "-c", cmd_script, "_", &mode_path],
            &run_env,
        );
        assert!(dirty.status.success());
        let _ = fs::remove_file(repo.0.join("dirty.txt"));

        fs::write(&mode_file, "fail").unwrap();
        server.clear_requests();
        let after_dirty = run_dejatest_with_env(
            &repo.0,
            &["--", "sh", "-c", cmd_script, "_", &mode_path],
            &run_env,
        );
        assert_eq!(after_dirty.status.code(), Some(7));
        assert_eq!(server.count_method("GET"), 0);
    }
}

#[test]
fn remote_mid_get_tree_change_restarts_and_never_replays_stale_pass() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://race-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let repo_seed = TempDir::new("race-seed");
    let repo_target = TempDir::new("race-target");
    init_repo(
        &repo_seed.0,
        &[("state.txt", "pass\n"), (".dejatest.toml", &config_toml)],
    );
    init_repo(
        &repo_target.0,
        &[("state.txt", "pass\n"), (".dejatest.toml", &config_toml)],
    );
    let creds = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_RACE"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_RACE"),
    ];

    // Upload a pass for state.txt = "pass".
    let seed_out = run_dejatest_with_env(
        &repo_seed.0,
        &["--", "grep", "-q", "pass", "state.txt"],
        &creds,
    );
    assert!(seed_out.status.success());

    // Pause GET in the mock server so we can mutate state.txt -> "fail" mid-GET.
    let sync = TempDir::new("race-sync");
    let entered = sync.0.join("entered");
    let gate = sync.0.join("gate");
    server.set_mode(MockMode::GatedGet {
        entered_file: entered.clone(),
        gate_file: gate.clone(),
    });

    let child = spawn_dejatest_with_env(
        &repo_target.0,
        &["--", "grep", "-q", "pass", "state.txt"],
        &creds,
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(entered.exists(), "GET did not reach mock server");

    // Mutate tracked file while GET is in flight, then release GET.
    fs::write(repo_target.0.join("state.txt"), "fail\n").unwrap();
    fs::write(&gate, b"go").unwrap();

    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "mid-GET mutation must not replay stale pass: {out:?}"
    );
}

#[test]
fn remote_write_through_preserves_gitignored_executable_identity_and_self_edit() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://ignbin-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let repo_a = TempDir::new("ignbin-a");
    let repo_b = TempDir::new("ignbin-b");
    for dir in [&repo_a.0, &repo_b.0] {
        init_repo(
            dir,
            &[
                (".gitignore", "tool.sh\n"),
                (".dejatest.toml", &config_toml),
            ],
        );
        let tool = dir.join("tool.sh");
        fs::write(&tool, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let creds = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_IGN"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_IGN"),
    ];

    // Repo A runs & uploads; Repo B fetches remote pass & writes through locally.
    assert!(
        run_dejatest_with_env(&repo_a.0, &["--", "./tool.sh"], &creds)
            .status
            .success()
    );
    let b_hit = run_dejatest_with_env(&repo_b.0, &["--", "./tool.sh"], &creds);
    assert!(b_hit.status.success());
    assert!(String::from_utf8_lossy(&b_hit.stderr).contains("cached (remote, tree "));

    // Replace gitignored ./tool.sh in Repo B with a failing script -> MUST NOT hit local cache!
    fs::write(repo_b.0.join("tool.sh"), "#!/bin/sh\nexit 3\n").unwrap();
    fs::set_permissions(repo_b.0.join("tool.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let b_after = run_dejatest_with_env(&repo_b.0, &["--", "./tool.sh"], &creds);
    assert_eq!(b_after.status.code(), Some(3));

    // Self-modifying gitignored ./tool.sh during execution must NOT be stored locally or uploaded.
    let repo_c = TempDir::new("ignbin-c");
    init_repo(
        &repo_c.0,
        &[
            (".gitignore", "tool.sh\n"),
            (".dejatest.toml", &config_toml),
        ],
    );
    let self_mod = repo_c.0.join("tool.sh");
    fs::write(
        &self_mod,
        "#!/bin/sh\nprintf '#!/bin/sh\\nexit 4\\n' > ./tool.sh\necho first\n",
    )
    .unwrap();
    fs::set_permissions(&self_mod, fs::Permissions::from_mode(0o755)).unwrap();
    server.clear_requests();
    let first = run_dejatest_with_env(&repo_c.0, &["--", "./tool.sh"], &creds);
    assert!(first.status.success());
    assert_eq!(server.count_method("PUT"), 0);
    let second = run_dejatest_with_env(&repo_c.0, &["--", "./tool.sh"], &creds);
    assert_eq!(second.status.code(), Some(4));
}

#[test]
fn remote_lock_released_before_upload_and_entry_validation() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://val-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let creds = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_VAL"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_VAL"),
    ];

    // 1. Stripe lock is released BEFORE slow PUT upload so a second caller finishes fast.
    let repo_lock = TempDir::new("lock-upload");
    init_repo(
        &repo_lock.0,
        &[("a.txt", "ok\n"), (".dejatest.toml", &config_toml)],
    );
    let sync = TempDir::new("put-sync");
    let put_entered = sync.0.join("put-entered");
    server.set_mode(MockMode::SlowPut {
        entered_file: put_entered.clone(),
        delay: Duration::from_millis(1_500),
    });

    let leader = spawn_dejatest_with_env(&repo_lock.0, &["--", "cat", "a.txt"], &creds);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !put_entered.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(put_entered.exists(), "leader did not start PUT");

    // Verify directly that every stripe lock file is unlocked while PUT is in flight
    // (a local cache hit takes the fast path without acquiring the lock).
    let locks_dir = repo_lock.0.join(".git/dejatest/locks");
    let mut checked_locks = 0usize;
    for entry in fs::read_dir(&locks_dir).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("stripe-"))
        {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            assert!(
                file.try_lock().is_ok(),
                "stripe lock {} was still held during PUT",
                path.display()
            );
            drop(file);
            checked_locks += 1;
        }
    }
    assert!(checked_locks > 0, "expected at least one stripe lock file");

    let t0 = Instant::now();
    let follower = run_dejatest_with_env(&repo_lock.0, &["--", "cat", "a.txt"], &creds);
    let follower_elapsed = t0.elapsed();
    assert!(follower.status.success());
    assert!(String::from_utf8_lossy(&follower.stderr).contains("dejatest: cached (tree "));
    assert!(
        follower_elapsed < Duration::from_millis(900),
        "follower blocked on slow PUT upload: {follower_elapsed:?}"
    );
    assert!(leader.wait_with_output().unwrap().status.success());

    // 2. Redirects 301, 303, 307, 308 are never followed.
    let sentinel = MockS3Server::start();
    for status in [301u16, 303, 307, 308] {
        server.set_mode(MockMode::RedirectStatus {
            status,
            location: format!("{}/leak", sentinel.endpoint()),
        });
        let r = TempDir::new(&format!("redir-{status}"));
        init_repo(&r.0, &[("a.txt", "ok\n"), (".dejatest.toml", &config_toml)]);
        let out = run_dejatest_with_env(&r.0, &["--verbose", "--", "cat", "a.txt"], &creds);
        assert!(out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains(&format!("unexpected redirect (HTTP {status})"))
        );
    }
    assert_eq!(sentinel.requests().len(), 0);
}

#[test]
fn remote_future_timestamp_entry_is_rejected() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://val-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let creds = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_VAL"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_VAL"),
    ];
    let repo_future_src = TempDir::new("fut-src");
    let repo_future_dst = TempDir::new("fut-dst");
    init_repo(
        &repo_future_src.0,
        &[("a.txt", "ok\n"), (".dejatest.toml", &config_toml)],
    );
    init_repo(
        &repo_future_dst.0,
        &[("a.txt", "ok\n"), (".dejatest.toml", &config_toml)],
    );
    assert!(
        run_dejatest_with_env(&repo_future_src.0, &["--", "cat", "a.txt"], &creds)
            .status
            .success()
    );
    let obj_path = server
        .stored_paths()
        .into_iter()
        .find(|p| p.starts_with("/val-cache/"))
        .unwrap();

    // Inject a future-dated entry (year 2055) at that exact key.
    let tree = dejatest::git::GitRepo::discover(&repo_future_src.0)
        .unwrap()
        .tree_hash()
        .unwrap();
    let mut future_entry = dejatest::store::CacheEntry::from_run(
        &tree,
        0,
        Duration::from_millis(5),
        dejatest::runner::OutputLog::with_max_bytes(1024),
    );
    future_entry.meta.created_unix_secs = 2_700_000_000;
    future_entry.meta.created_unix_ms = Some(2_700_000_000_000);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&future_entry.encode().unwrap()).unwrap();
    server.insert_raw_object(obj_path, enc.finish().unwrap(), None);

    let out_fut = run_dejatest_with_env(
        &repo_future_dst.0,
        &["--verbose", "--", "cat", "a.txt"],
        &[
            ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_VAL"),
            ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_VAL"),
            ("DEJATEST_REMOTE_MODE", "read"),
        ],
    );
    assert!(out_fut.status.success());
    assert!(
        String::from_utf8_lossy(&out_fut.stderr).contains("timestamp is in the future"),
        "{}",
        String::from_utf8_lossy(&out_fut.stderr)
    );
}

#[test]
fn gitignored_script_shares_across_worktrees_and_remote_invalidation_survives_touch() {
    // 1. Two worktrees with identical gitignored scripts share local cache (no mtime pollution).
    let wt_base = TempDir::new("wt-ign");
    let wt1 = wt_base.0.join("wt1");
    let wt2 = wt_base.0.join("wt2");
    fs::create_dir_all(&wt1).unwrap();
    init_repo(&wt1, &[(".gitignore", "node_modules/\n"), ("a.txt", "1\n")]);
    run_git(&wt1, &["worktree", "add", "-q", wt2.to_str().unwrap()]);
    for wt in [&wt1, &wt2] {
        let bin = wt.join("node_modules/.bin/eslint");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, "#!/bin/sh\necho lint-ok\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        // Ensure distinct mtimes between the two worktrees.
        if wt == &wt2 {
            let _ = Command::new("touch")
                .args(["-t", "202001010000", bin.to_str().unwrap()])
                .status();
        }
    }
    let first = run_dejatest_with_env(&wt1, &["--", "./node_modules/.bin/eslint"], &[]);
    assert!(first.status.success());
    let second = run_dejatest_with_env(&wt2, &["--", "./node_modules/.bin/eslint"], &[]);
    assert!(second.status.success());
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("dejatest: cached (tree "),
        "second worktree must hit shared local cache: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    // 2. Remote invalidation marker survives `touch` of an external tool (keyed by remote_key).
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://touch-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let repo = TempDir::new("touch-inv");
    init_repo(
        &repo.0,
        &[("a.txt", "1\n"), (".dejatest.toml", &config_toml)],
    );
    let ext_dir = TempDir::new("ext-bin");
    let ext_tool = ext_dir.0.join("ext-tool");
    let flag = ext_dir.0.join("flag");
    fs::write(&flag, "pass").unwrap();
    fs::write(
        &ext_tool,
        format!(
            "#!/bin/sh\nif [ \"$(cat '{}')\" = pass ]; then echo ok; else exit 5; fi\n",
            flag.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ext_tool, fs::Permissions::from_mode(0o755)).unwrap();
    let creds = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_TOUCH"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_TOUCH"),
    ];
    let ext_str = ext_tool.to_str().unwrap();
    assert!(
        run_dejatest_with_env(&repo.0, &["--", ext_str], &creds)
            .status
            .success()
    );

    fs::write(&flag, "fail").unwrap();
    let failed = run_dejatest_with_env(&repo.0, &["--fresh", "--", ext_str], &creds);
    assert_eq!(failed.status.code(), Some(5));

    // Touch external tool so local_key changes while remote_key stays identical.
    let _ = Command::new("touch")
        .args(["-t", "202202020202", ext_str])
        .status();
    server.clear_requests();
    let after_touch = run_dejatest_with_env(&repo.0, &["--", ext_str], &creds);
    assert_eq!(after_touch.status.code(), Some(5));
    assert_eq!(server.count_method("GET"), 0);
}

#[test]
fn remote_tag_isolates_local_write_through_and_large_ignored_bin_preserves_identity() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://tag-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let repo = TempDir::new("tag-iso");
    init_repo(
        &repo.0,
        &[(".gitignore", "big.sh\n"), (".dejatest.toml", &config_toml)],
    );
    let ext = TempDir::new("tag-ext");
    let flag = ext.0.join("flag");
    let flag_str = flag.to_string_lossy().into_owned();
    fs::write(&flag, "one").unwrap();
    let script = r#"if [ "$(cat "$1")" = one ]; then echo one; else exit 7; fi"#;

    let env_one = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_TAG"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_TAG"),
        ("DEJATEST_REMOTE_TAG", "one"),
    ];
    let env_two = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_TAG"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_TAG"),
        ("DEJATEST_REMOTE_TAG", "two"),
    ];
    assert!(
        run_dejatest_with_env(
            &repo.0,
            &["--", "sh", "-c", script, "_", &flag_str],
            &env_one
        )
        .status
        .success()
    );
    fs::write(&flag, "two").unwrap();
    let out_two = run_dejatest_with_env(
        &repo.0,
        &["--verbose", "--", "sh", "-c", script, "_", &flag_str],
        &env_two,
    );
    assert_eq!(out_two.status.code(), Some(7));
    assert!(
        String::from_utf8_lossy(&out_two.stderr).contains("remote tag changed"),
        "{}",
        String::from_utf8_lossy(&out_two.stderr)
    );

    // Large (>1 MiB) gitignored executable replaced with preserved size & mtime still misses!
    let big = repo.0.join("big.sh");
    let mut payload_ok = b"#!/bin/sh\necho ok\nexit 0\n#".to_vec();
    payload_ok.resize(1_100_000, b'a');
    fs::write(&big, &payload_ok).unwrap();
    fs::set_permissions(&big, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        run_dejatest_with_env(&repo.0, &["--", "./big.sh"], &env_one)
            .status
            .success()
    );

    // Save mtime via a reference file, replace with same-size failing script, restore mtime.
    let ref_file = ext.0.join("ref");
    fs::write(&ref_file, b"").unwrap();
    let _ = Command::new("touch")
        .args(["-r", big.to_str().unwrap(), ref_file.to_str().unwrap()])
        .status();
    let mut payload_fail = b"#!/bin/sh\necho no\nexit 7\n#".to_vec();
    payload_fail.resize(1_100_000, b'b');
    fs::write(&big, &payload_fail).unwrap();
    fs::set_permissions(&big, fs::Permissions::from_mode(0o755)).unwrap();
    let _ = Command::new("touch")
        .args(["-r", ref_file.to_str().unwrap(), big.to_str().unwrap()])
        .status();

    let after_replace = run_dejatest_with_env(&repo.0, &["--", "./big.sh"], &env_one);
    assert_eq!(
        after_replace.status.code(),
        Some(7),
        "same-size same-mtime replacement of >1 MiB gitignored binary must miss"
    );
}

#[test]
fn remote_invalidation_works_without_creds_and_wins_against_in_flight_get() {
    let server = MockS3Server::start();
    let endpoint = server.endpoint();
    let config_toml = format!(
        "[remote]\nurl = \"s3://race-inv-cache\"\nendpoint = \"{endpoint}\"\nregion = \"auto\"\n"
    );
    let repo = TempDir::new("race-inv");
    init_repo(
        &repo.0,
        &[("a.txt", "1\n"), (".dejatest.toml", &config_toml)],
    );

    let bins = TempDir::new("race-bins");
    let flag = bins.0.join("flag");
    let dir_one = bins.0.join("d1");
    fs::create_dir_all(&dir_one).unwrap();
    let tool_one = dir_one.join("my-tool");
    let script = format!(
        "#!/bin/sh\nif [ \"$(cat '{}')\" = pass ]; then echo ok; else exit 5; fi\n",
        flag.display()
    );
    fs::write(&tool_one, &script).unwrap();
    fs::set_permissions(&tool_one, fs::Permissions::from_mode(0o755)).unwrap();

    let path_base = std::env::var("PATH").unwrap_or_default();
    let path_one = format!("{}:{path_base}", dir_one.display());
    let env_one = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_RINV"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_RINV"),
        ("PATH", &path_one),
    ];

    // 1. Seed remote pass with tool_one via PATH.
    fs::write(&flag, "pass").unwrap();
    assert!(
        run_dejatest_with_env(&repo.0, &["--", "my-tool"], &env_one)
            .status
            .success()
    );

    // 2. Remove credentials, fail `--fresh`, touch tool_one, restore creds -> MUST NOT resurrect!
    fs::write(&flag, "fail").unwrap();
    let no_cred_fail = run_dejatest_with_env(
        &repo.0,
        &["--fresh", "--", "my-tool"],
        &[("PATH", &path_one)],
    );
    assert_eq!(no_cred_fail.status.code(), Some(5));
    let _ = Command::new("touch")
        .args(["-t", "202203030303", tool_one.to_str().unwrap()])
        .status();
    server.clear_requests();
    let restored = run_dejatest_with_env(&repo.0, &["--", "my-tool"], &env_one);
    assert_eq!(restored.status.code(), Some(5));
    assert_eq!(server.count_method("GET"), 0);

    // 3. Re-pass to clear invalidation, then race delayed GET (dir_two) vs `--fresh` fail (dir_one).
    // Pick dir_two AFTER `touch` updated tool_one's local key so lock stripes are guaranteed distinct.
    fs::write(&flag, "pass").unwrap();
    assert!(
        run_dejatest_with_env(&repo.0, &["--", "my-tool"], &env_one)
            .status
            .success()
    );
    let path_two = find_distinct_stripe_tool_path(&repo.0, &bins.0, &script, &path_base, &path_one);
    let env_two = [
        ("DEJATEST_S3_ACCESS_KEY_ID", "AKIA_RINV"),
        ("DEJATEST_S3_SECRET_ACCESS_KEY", "SECRET_RINV"),
        ("PATH", &path_two),
    ];

    let sync = TempDir::new("inv-race-sync");
    let entered = sync.0.join("entered");
    let gate = sync.0.join("gate");
    server.set_mode(MockMode::GatedGet {
        entered_file: entered.clone(),
        gate_file: gate.clone(),
    });

    // dir_two/my-tool has a distinct local_key but the SAME remote_key as dir_one/my-tool.
    let child = spawn_dejatest_with_env(&repo.0, &["--", "my-tool"], &env_two);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(entered.exists(), "dir_two GET did not reach mock server");

    // While dir_two's GET is in flight, dir_one fails with `--fresh` and marks remote invalidation.
    fs::write(&flag, "fail").unwrap();
    let fresh_fail = run_dejatest_with_env(&repo.0, &["--fresh", "--", "my-tool"], &env_one);
    assert_eq!(fresh_fail.status.code(), Some(5));

    // Release dir_two's delayed GET -> it MUST reject the stale remote hit and run locally (exit 5)!
    fs::write(&gate, b"go").unwrap();
    let out_t2 = child.wait_with_output().unwrap();
    assert_eq!(
        out_t2.status.code(),
        Some(5),
        "in-flight GET must not override newer invalidation: {out_t2:?}"
    );
}

fn find_distinct_stripe_tool_path(
    repo: &Path,
    bins_root: &Path,
    script: &str,
    path_base: &str,
    path_one: &str,
) -> String {
    let key_stripe = |path_env: &str| -> String {
        let out = run_dejatest_with_env(repo, &["explain", "--", "my-tool"], &[("PATH", path_env)]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("Key:"))
            .map(|k| k.trim().chars().take(2).collect())
            .expect("explain must print Key:")
    };
    let stripe_one = key_stripe(path_one);
    for idx in 0..64 {
        let candidate_dir = bins_root.join(format!("d2-{idx}"));
        fs::create_dir_all(&candidate_dir).unwrap();
        let candidate_tool = candidate_dir.join("my-tool");
        fs::write(&candidate_tool, script).unwrap();
        fs::set_permissions(&candidate_tool, fs::Permissions::from_mode(0o755)).unwrap();
        let candidate_path = format!("{}:{path_base}", candidate_dir.display());
        if key_stripe(&candidate_path) != stripe_one {
            return candidate_path;
        }
    }
    panic!("failed to find distinct lock stripe");
}
