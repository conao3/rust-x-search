use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

fn x_search() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_x-search"));
    cmd.env_clear();
    for key in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn jwt_with_exp(exp: u64, marker: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "exp": exp,
            "jti": marker,
        }))
        .unwrap(),
    );
    format!("{header}.{payload}.signature-{marker}")
}

fn read_http_request(stream: &mut TcpStream) -> (String, String, Vec<u8>) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    assert_ne!(reader.read_line(&mut request_line).unwrap(), 0);
    let mut headers = String::new();
    let mut content_length = 0_usize;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("Content-Length") {
                content_length = value.trim().parse::<usize>().unwrap();
            }
        }
        headers.push_str(&line);
    }
    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    (request_line, headers, body)
}

fn accept_within(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && start.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("mock listener timed out waiting for request: {err}"),
        }
    }
}

fn write_http_reply(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    headers: &str,
    body: &str,
) {
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    );
    stream.write_all(reply.as_bytes()).unwrap();
    stream.flush().unwrap();
}

fn successful_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn write_auth_fixture(
    dir: &Path,
    access_token: &str,
    refresh_token: Option<&str>,
    token_endpoint: Option<&str>,
) {
    fs::create_dir_all(dir).unwrap();
    let mut doc = json!({
        "version": 1,
        "auth_mode": "oauth_pkce",
        "tokens": {
            "access_token": access_token,
            "refresh_token": refresh_token,
        }
    });
    if let Some(endpoint) = token_endpoint {
        doc["discovery"] = json!({ "token_endpoint": endpoint });
    }
    fs::write(
        dir.join("auth.json"),
        format!("{}\n", serde_json::to_string_pretty(&doc).unwrap()),
    )
    .unwrap();
}

#[test]
fn get_oauth_status_covers_states_corrupt_store_and_config_precedence() {
    let temp = tempfile::tempdir().unwrap();
    let unconfigured_dir = temp.path().join("empty");
    let valid_dir = temp.path().join("valid");
    let expiring_dir = temp.path().join("expiring");
    let corrupt_dir = temp.path().join("corrupt");
    let env_dir = temp.path().join("from-env");
    let xdg_root = temp.path().join("xdg");
    let home_root = temp.path().join("home");

    let out = x_search()
        .args([
            "auth",
            "get-oauth-status",
            "--config-dir",
            unconfigured_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let val = successful_json(&out);
    assert_eq!(val["OauthConfigured"], false);
    assert_eq!(val["AccessTokenExpiring"], false);

    let valid_jwt = jwt_with_exp(now_secs() + 3600, "secret-valid-jwt");
    write_auth_fixture(&valid_dir, &valid_jwt, Some("secret-refresh-val"), None);
    let out = x_search()
        .args([
            "auth",
            "get-oauth-status",
            "--config-dir",
            valid_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout_str.contains("secret-valid-jwt"));
    assert!(!stdout_str.contains("secret-refresh-val"));
    let val = successful_json(&out);
    assert_eq!(val["OauthConfigured"], true);
    assert_eq!(val["AccessTokenExpiring"], false);

    let expiring_jwt = jwt_with_exp(now_secs() + 60, "expiring-jwt");
    write_auth_fixture(&expiring_dir, &expiring_jwt, Some("refresh-tok"), None);
    let out = x_search()
        .args([
            "auth",
            "get-oauth-status",
            "--config-dir",
            expiring_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let val = successful_json(&out);
    assert_eq!(val["OauthConfigured"], true);
    assert_eq!(val["AccessTokenExpiring"], true);

    fs::create_dir_all(&corrupt_dir).unwrap();
    fs::write(corrupt_dir.join("auth.json"), "{not-valid-json").unwrap();
    let out = x_search()
        .args([
            "auth",
            "get-oauth-status",
            "--config-dir",
            corrupt_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(255));

    write_auth_fixture(&env_dir, &valid_jwt, Some("r1"), None);
    write_auth_fixture(&xdg_root.join("x-search"), &expiring_jwt, Some("r2"), None);
    fs::create_dir_all(home_root.join(".config").join("x-search")).unwrap();

    let out = x_search()
        .env("X_SEARCH_CONFIG_DIR", &env_dir)
        .env("XDG_CONFIG_HOME", &xdg_root)
        .env("HOME", &home_root)
        .args([
            "auth",
            "get-oauth-status",
            "--config-dir",
            expiring_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(successful_json(&out)["AccessTokenExpiring"], true);

    let out = x_search()
        .env("X_SEARCH_CONFIG_DIR", &env_dir)
        .env("XDG_CONFIG_HOME", &xdg_root)
        .env("HOME", &home_root)
        .args(["auth", "get-oauth-status"])
        .output()
        .unwrap();
    let val = successful_json(&out);
    assert_eq!(
        val["AuthFile"],
        env_dir.join("auth.json").display().to_string()
    );
    assert_eq!(val["AccessTokenExpiring"], false);

    let out = x_search()
        .env("X_SEARCH_CONFIG_DIR", "")
        .env("XDG_CONFIG_HOME", &xdg_root)
        .env("HOME", &home_root)
        .args(["auth", "get-oauth-status"])
        .output()
        .unwrap();
    let val = successful_json(&out);
    assert_eq!(
        val["AuthFile"],
        xdg_root
            .join("x-search")
            .join("auth.json")
            .display()
            .to_string()
    );
    assert_eq!(val["AccessTokenExpiring"], true);

    let out = x_search()
        .env("X_SEARCH_CONFIG_DIR", "")
        .env("XDG_CONFIG_HOME", "relative-xdg")
        .env("HOME", &home_root)
        .args(["auth", "get-oauth-status"])
        .output()
        .unwrap();
    let val = successful_json(&out);
    assert_eq!(
        val["AuthFile"],
        home_root
            .join(".config")
            .join("x-search")
            .join("auth.json")
            .display()
            .to_string()
    );
}

fn run_login_flow_against_mock(
    config_dir: &Path,
    extra_args: &[&str],
    issued_access: &str,
    issued_refresh: &str,
) -> Value {
    let oauth_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let oauth_addr = oauth_listener.local_addr().unwrap();
    let discovery_url = format!("http://{oauth_addr}/.well-known/openid-configuration");
    let authorize_endpoint = format!("http://{oauth_addr}/oauth2/authorize");
    let token_endpoint = format!("http://{oauth_addr}/oauth2/token");

    let access_copy = issued_access.to_string();
    let refresh_copy = issued_refresh.to_string();

    let server = thread::spawn(move || -> String {
        let mut s1 = accept_within(&oauth_listener, Duration::from_secs(10));
        let (req_line1, _, _) = read_http_request(&mut s1);
        assert!(
            req_line1.starts_with("GET /.well-known/openid-configuration "),
            "{req_line1}"
        );
        let disc_body = json!({
            "authorization_endpoint": authorize_endpoint,
            "token_endpoint": token_endpoint,
        })
        .to_string();
        write_http_reply(&mut s1, "200 OK", "application/json", "", &disc_body);
        drop(s1);

        let mut s2 = accept_within(&oauth_listener, Duration::from_secs(10));
        let (req_line2, _, body2) = read_http_request(&mut s2);
        assert!(req_line2.starts_with("POST /oauth2/token "), "{req_line2}");
        let form: HashMap<String, String> =
            url::form_urlencoded::parse(&body2).into_owned().collect();
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(form.get("code").map(String::as_str), Some("mock-auth-code"));
        let verifier = form
            .get("code_verifier")
            .expect("missing PKCE code_verifier")
            .clone();
        let token_body = json!({
            "access_token": access_copy,
            "refresh_token": refresh_copy,
            "id_token": "synthetic-id-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        })
        .to_string();
        write_http_reply(&mut s2, "200 OK", "application/json", "", &token_body);
        verifier
    });

    let mut child = x_search()
        .env("X_SEARCH_TEST_OAUTH_DISCOVERY_URL", &discovery_url)
        .args([
            "auth",
            "start-oauth-login",
            "--config-dir",
            config_dir.to_str().unwrap(),
            "--open-browser",
            "--no-open-browser",
        ])
        .args(extra_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stderr = child.stderr.take().unwrap();
    let mut reader = BufReader::new(stderr);
    let mut stderr_collected = String::new();
    let mut authorize_url_found = None;
    let mut callback_ready = false;

    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).unwrap();
        if bytes == 0 {
            break;
        }
        stderr_collected.push_str(&line);
        let trimmed = line.trim();
        if trimmed.starts_with("http://") && trimmed.contains("/oauth2/authorize?") {
            authorize_url_found = Some(trimmed.to_string());
        }
        if trimmed.starts_with("Waiting for callback on ") {
            callback_ready = true;
            break;
        }
    }
    assert!(
        callback_ready,
        "CLI never reached callback wait:\n{stderr_collected}"
    );
    let auth_url = Url::parse(&authorize_url_found.expect("missing authorize URL")).unwrap();
    let query: HashMap<String, String> = auth_url.query_pairs().into_owned().collect();
    let redirect_uri = Url::parse(query.get("redirect_uri").unwrap()).unwrap();
    let state = query.get("state").unwrap();
    let expected_challenge = query.get("code_challenge").unwrap().clone();
    assert_eq!(
        query.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );

    let callback_port = redirect_uri.port().unwrap();
    let mut cb_stream = TcpStream::connect(("127.0.0.1", callback_port)).unwrap();
    write!(
        cb_stream,
        "GET /callback?code=mock-auth-code&state={state} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
    )
    .unwrap();
    let mut cb_resp = String::new();
    cb_stream.read_to_string(&mut cb_resp).unwrap();
    assert!(cb_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{cb_resp}");

    reader.read_to_string(&mut stderr_collected).unwrap();
    let mut stdout_bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout_bytes)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "stderr:\n{stderr_collected}");

    let verifier = server.join().unwrap();
    let computed_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    assert_eq!(computed_challenge, expected_challenge, "PKCE S256 mismatch");

    assert!(!stderr_collected.contains(issued_access));
    assert!(!stderr_collected.contains(issued_refresh));
    let stdout_str = String::from_utf8(stdout_bytes).unwrap();
    assert!(!stdout_str.contains(issued_access));
    assert!(!stdout_str.contains(issued_refresh));
    serde_json::from_str(&stdout_str).unwrap()
}

#[test]
fn start_oauth_login_completes_loopback_flow_and_handles_already_logged_in_and_force() {
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("oauth-store");

    let first_jwt = jwt_with_exp(now_secs() + 3600, "first-login-token");
    let result1 = run_login_flow_against_mock(&config_dir, &[], &first_jwt, "first-refresh-token");
    assert_eq!(result1["Result"], "LoggedIn");

    let auth_path = config_dir.join("auth.json");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert_eq!(saved["tokens"]["access_token"], first_jwt);
    assert_eq!(saved["tokens"]["refresh_token"], "first-refresh-token");
    assert_eq!(saved["tokens"].get("id_token"), None);

    let skip_out = x_search()
        .args([
            "auth",
            "start-oauth-login",
            "--config-dir",
            config_dir.to_str().unwrap(),
            "--no-open-browser",
        ])
        .output()
        .unwrap();
    let skip_json = successful_json(&skip_out);
    assert_eq!(skip_json["Result"], "AlreadyLoggedIn");

    let near_expiry_jwt = jwt_with_exp(now_secs() + 90, "near-expiry");
    write_auth_fixture(&config_dir, &near_expiry_jwt, Some("old-refresh"), None);
    let renewed_jwt = jwt_with_exp(now_secs() + 3600, "renewed-token");
    let result2 =
        run_login_flow_against_mock(&config_dir, &[], &renewed_jwt, "renewed-refresh-token");
    assert_eq!(result2["Result"], "LoggedIn");

    let forced_jwt = jwt_with_exp(now_secs() + 3600, "forced-token");
    let result3 = run_login_flow_against_mock(
        &config_dir,
        &["--force"],
        &forced_jwt,
        "forced-refresh-token",
    );
    assert_eq!(result3["Result"], "LoggedIn");
    let saved_after_force: Value =
        serde_json::from_str(&fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert_eq!(saved_after_force["tokens"]["access_token"], forced_jwt);
}

#[test]
fn search_posts_refreshes_expiring_oauth_tokens_in_oauth_and_auto_modes() {
    for auth_flag in ["oauth", "auto"] {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join(format!("store-{auth_flag}"));

        let token_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let token_addr = token_listener.local_addr().unwrap();
        let discovery_url = format!("http://{token_addr}/.well-known/openid-configuration");
        let token_endpoint = format!("http://{token_addr}/oauth2/token");

        let api_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let api_base = format!("http://{}/v1", api_listener.local_addr().unwrap());

        let old_jwt = jwt_with_exp(now_secs() + 30, "stale-access");
        let fresh_jwt = jwt_with_exp(now_secs() + 3600, "refreshed-access");
        let fresh_jwt_for_token = fresh_jwt.clone();
        let fresh_jwt_for_api = fresh_jwt.clone();

        write_auth_fixture(
            &config_dir,
            &old_jwt,
            Some("stored-refresh-token"),
            Some(&token_endpoint),
        );

        let token_server = thread::spawn(move || {
            let mut stream = accept_within(&token_listener, Duration::from_secs(10));
            let (req_line, _, body) = read_http_request(&mut stream);
            assert!(req_line.starts_with("POST /oauth2/token "), "{req_line}");
            let form: HashMap<String, String> =
                url::form_urlencoded::parse(&body).into_owned().collect();
            assert_eq!(
                form.get("grant_type").map(String::as_str),
                Some("refresh_token")
            );
            assert_eq!(
                form.get("refresh_token").map(String::as_str),
                Some("stored-refresh-token")
            );
            let resp = json!({
                "access_token": fresh_jwt_for_token,
                "refresh_token": "rotated-refresh-token",
                "token_type": "Bearer",
                "expires_in": 3600,
            })
            .to_string();
            write_http_reply(&mut stream, "200 OK", "application/json", "", &resp);
        });

        let api_server = thread::spawn(move || {
            let mut stream = accept_within(&api_listener, Duration::from_secs(10));
            let (req_line, headers, _) = read_http_request(&mut stream);
            assert!(req_line.starts_with("POST /v1/responses "), "{req_line}");
            assert!(
                headers.to_ascii_lowercase().contains(&format!(
                    "authorization: bearer {}\r\n",
                    fresh_jwt_for_api.to_ascii_lowercase()
                )),
                "headers did not carry refreshed JWT:\n{headers}"
            );
            write_http_reply(
                &mut stream,
                "200 OK",
                "application/json",
                "",
                r#"{"output_text":"Refreshed OAuth answer"}"#,
            );
        });

        let out = x_search()
            .env("X_SEARCH_TEST_OAUTH_DISCOVERY_URL", &discovery_url)
            .args([
                "post",
                "search-posts",
                "--auth",
                auth_flag,
                "--config-dir",
                config_dir.to_str().unwrap(),
                "--base-url",
                &api_base,
                "--query",
                "Check refresh",
            ])
            .output()
            .unwrap();

        token_server.join().unwrap();
        api_server.join().unwrap();

        let val = successful_json(&out);
        assert_eq!(val["Text"], "Refreshed OAuth answer");

        let updated_store: Value =
            serde_json::from_str(&fs::read_to_string(config_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(updated_store["tokens"]["access_token"], fresh_jwt);
        assert_eq!(
            updated_store["tokens"]["refresh_token"],
            "rotated-refresh-token"
        );
    }
}

#[test]
fn oauth_rejects_307_redirects_and_preserves_html_502_status() {
    let temp = tempfile::tempdir().unwrap();

    let trap_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let trap_addr = trap_listener.local_addr().unwrap();
    let trap_server = serve(trap_listener, vec![]);

    let redirect_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let redirect_addr = redirect_listener.local_addr().unwrap();
    let discovery_url = format!("http://{redirect_addr}/.well-known/openid-configuration");
    let token_endpoint = format!("http://{redirect_addr}/oauth2/token");
    let redirect_dir = temp.path().join("redirect-store");
    let expiring = jwt_with_exp(now_secs() + 10, "redirect-test");
    write_auth_fixture(
        &redirect_dir,
        &expiring,
        Some("secret-refresh"),
        Some(&token_endpoint),
    );

    let redirect_server = thread::spawn(move || {
        let mut stream = accept_within(&redirect_listener, Duration::from_secs(10));
        let _ = read_http_request(&mut stream);
        let location = format!("Location: http://{trap_addr}/steal\r\n");
        write_http_reply(
            &mut stream,
            "307 Temporary Redirect",
            "text/plain",
            &location,
            "",
        );
    });

    let out = x_search()
        .env("X_SEARCH_TEST_OAUTH_DISCOVERY_URL", &discovery_url)
        .args([
            "post",
            "search-posts",
            "--auth",
            "oauth",
            "--config-dir",
            redirect_dir.to_str().unwrap(),
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--query",
            "Redirect check",
        ])
        .output()
        .unwrap();
    redirect_server.join().unwrap();
    trap_server.finish();

    assert_eq!(out.status.code(), Some(254));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("307 Temporary Redirect"), "{stderr}");
    assert!(!stderr.contains("secret-refresh"), "{stderr}");

    let html_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let html_addr = html_listener.local_addr().unwrap();
    let html_discovery_url = format!("http://{html_addr}/.well-known/openid-configuration");
    let html_dir = temp.path().join("html-502-store");

    let html_server = thread::spawn(move || {
        let mut stream = accept_within(&html_listener, Duration::from_secs(10));
        let _ = read_http_request(&mut stream);
        write_http_reply(
            &mut stream,
            "502 Bad Gateway",
            "text/html",
            "",
            "<html><body>502 Bad Gateway</body></html>",
        );
    });

    let out = x_search()
        .env("X_SEARCH_TEST_OAUTH_DISCOVERY_URL", &html_discovery_url)
        .args([
            "auth",
            "start-oauth-login",
            "--config-dir",
            html_dir.to_str().unwrap(),
            "--no-open-browser",
        ])
        .output()
        .unwrap();
    html_server.join().unwrap();

    assert_eq!(out.status.code(), Some(254));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("502 Bad Gateway"), "{stderr}");
    assert!(!stderr.contains("parse"), "{stderr}");
}

type Recorded = (String, String, Vec<u8>);

struct Server {
    stop: Sender<()>,
    thread: thread::JoinHandle<Vec<Recorded>>,
}

impl Server {
    /// Call after the client exits, so the last check sees every connection it made.
    fn finish(self) -> Vec<Recorded> {
        drop(self.stop);
        self.thread.join().unwrap()
    }
}

/// Answers one connection per reply in order, records the requests, and rejects any later connection.
fn serve(listener: TcpListener, replies: Vec<(&'static str, String)>) -> Server {
    let (stop, stopped) = mpsc::channel();
    let thread = thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in replies {
            let mut stream = accept_within(&listener, Duration::from_secs(10));
            requests.push(read_http_request(&mut stream));
            write_http_reply(&mut stream, status, "application/json", "", &body);
        }
        listener.set_nonblocking(true).unwrap();
        loop {
            let client_exited =
                stopped.recv_timeout(Duration::from_millis(10)) != Err(RecvTimeoutError::Timeout);
            assert!(listener.accept().is_err(), "unexpected extra request");
            if client_exited {
                return requests;
            }
        }
    });
    Server { stop, thread }
}

fn assert_bearer(request: &Recorded, token: &str) {
    assert!(
        request
            .1
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {token}\r\n")),
        "{}",
        request.1
    );
}

fn read_store(dir: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(dir.join("auth.json")).unwrap()).unwrap()
}

fn write_store(dir: &Path, store: &Value) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("auth.json"), store.to_string()).unwrap();
}

struct OauthFixture {
    temp: tempfile::TempDir,
    token_listener: TcpListener,
    api_listener: TcpListener,
}

impl OauthFixture {
    fn new() -> Self {
        Self {
            temp: tempfile::tempdir().unwrap(),
            token_listener: TcpListener::bind(("127.0.0.1", 0)).unwrap(),
            api_listener: TcpListener::bind(("127.0.0.1", 0)).unwrap(),
        }
    }

    fn write_opaque_store(&self, last_refresh: &str) {
        let token_addr = self.token_listener.local_addr().unwrap();
        write_store(
            self.temp.path(),
            &json!({
                "version": 1,
                "last_refresh": last_refresh,
                "discovery": {"token_endpoint": format!("http://{token_addr}/oauth2/token")},
                "tokens": {
                    "access_token": "opaque-old-access",
                    "refresh_token": "opaque-old-refresh",
                    "id_token": "synthetic-id-token",
                    "expires_in": 3600,
                }
            }),
        );
    }

    fn command(&self, auth: &str) -> Command {
        let token_addr = self.token_listener.local_addr().unwrap();
        let api_addr = self.api_listener.local_addr().unwrap();
        let mut command = x_search();
        command
            .env(
                "X_SEARCH_TEST_OAUTH_DISCOVERY_URL",
                format!("http://{token_addr}/.well-known/openid-configuration"),
            )
            .env("XAI_BASE_URL", format!("http://{api_addr}/v1"))
            .args(["post", "search-posts", "--query", "Fixture", "--auth", auth])
            .arg("--config-dir")
            .arg(self.temp.path());
        command
    }
}

fn refreshed_tokens() -> String {
    json!({
        "access_token": "opaque-new-access",
        "refresh_token": "opaque-new-refresh",
        "id_token": "another-synthetic-id-token",
        "expires_in": 3600,
    })
    .to_string()
}

const FUTURE: &str = "2999-01-01T00:00:00Z";
const PAST: &str = "2020-01-01T00:00:00Z";

#[test]
fn refreshes_opaque_tokens_past_their_recorded_lifetime_and_drops_id_tokens() {
    let fixture = OauthFixture::new();
    fixture.write_opaque_store(PAST);
    let mut command = fixture.command("oauth");
    let token_server = serve(fixture.token_listener, vec![("200 OK", refreshed_tokens())]);
    let api_server = serve(
        fixture.api_listener,
        vec![("200 OK", r#"{"output_text":"Answer"}"#.to_string())],
    );
    assert_eq!(
        successful_json(&command.output().unwrap())["Text"],
        "Answer"
    );
    token_server.finish();
    assert_bearer(&api_server.finish()[0], "opaque-new-access");
    let store = read_store(fixture.temp.path());
    assert_eq!(store["tokens"]["refresh_token"], "opaque-new-refresh");
    assert_eq!(store["tokens"].get("id_token"), None);
}

#[test]
fn a_refresh_without_expires_in_leaves_the_expiry_unknown() {
    let fixture = OauthFixture::new();
    fixture.write_opaque_store(PAST);
    let mut command = fixture.command("oauth");
    let token_server = serve(
        fixture.token_listener,
        vec![(
            "200 OK",
            json!({"access_token": "opaque-new-access"}).to_string(),
        )],
    );
    let api_server = serve(
        fixture.api_listener,
        vec![("200 OK", r#"{"output_text":"Answer"}"#.to_string())],
    );
    successful_json(&command.output().unwrap());
    token_server.finish();
    assert_bearer(&api_server.finish()[0], "opaque-new-access");

    let store = read_store(fixture.temp.path());
    assert_eq!(store["tokens"].get("expires_in"), None);
    let status = successful_json(
        &x_search()
            .args(["auth", "get-oauth-status", "--config-dir"])
            .arg(fixture.temp.path())
            .output()
            .unwrap(),
    );
    assert_eq!(status["AccessTokenExpiresAt"], Value::Null);
    assert_eq!(status["AccessTokenExpiring"], false);
}

#[test]
fn oauth_401_refreshes_and_resends_exactly_once() {
    let echo = json!({"output_text": "Echo opaque-old-access opaque-new-access"}).to_string();
    for (second_reply, expected_code) in [
        (("200 OK", echo), 0),
        (("401 Unauthorized", "{}".to_string()), 254),
    ] {
        let fixture = OauthFixture::new();
        fixture.write_opaque_store(FUTURE);
        let mut command = fixture.command("oauth");
        let token_server = serve(fixture.token_listener, vec![("200 OK", refreshed_tokens())]);
        let api_server = serve(
            fixture.api_listener,
            vec![("401 Unauthorized", "{}".to_string()), second_reply],
        );
        let output = command.output().unwrap();
        token_server.finish();
        let requests = api_server.finish();
        assert_bearer(&requests[0], "opaque-old-access");
        assert_bearer(&requests[1], "opaque-new-access");
        assert_eq!(requests[0].2, requests[1].2);
        assert_eq!(output.status.code(), Some(expected_code));
        if expected_code == 0 {
            assert_eq!(
                successful_json(&output)["Text"],
                "Echo [REDACTED] [REDACTED]"
            );
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains("401 Unauthorized"));
        }
    }
}

#[test]
fn oauth_401_stops_when_the_refresh_is_rejected() {
    let fixture = OauthFixture::new();
    fixture.write_opaque_store(FUTURE);
    let mut command = fixture.command("oauth");
    let token_server = serve(
        fixture.token_listener,
        vec![("400 Bad Request", "{}".to_string())],
    );
    let api_server = serve(
        fixture.api_listener,
        vec![("401 Unauthorized", "{}".to_string())],
    );
    let output = command.output().unwrap();
    token_server.finish();
    api_server.finish();
    assert_eq!(output.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&output.stderr).contains("start-oauth-login"));
}

#[test]
fn api_key_401_and_oauth_5xx_are_never_resent() {
    for (auth, status) in [
        ("api-key", "401 Unauthorized"),
        ("auto", "401 Unauthorized"),
        ("oauth", "503 Service Unavailable"),
    ] {
        let fixture = OauthFixture::new();
        fixture.write_opaque_store(FUTURE);
        let mut command = fixture.command(auth);
        command.env("XAI_API_KEY", "synthetic-key");
        let token_server = serve(fixture.token_listener, vec![]);
        let api_server = serve(fixture.api_listener, vec![(status, "{}".to_string())]);
        let output = command.output().unwrap();
        token_server.finish();
        api_server.finish();
        assert_eq!(output.status.code(), Some(254), "{auth}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(status));
    }
}

#[test]
fn a_blank_api_key_falls_back_to_oauth_only_in_auto_mode() {
    for blank in ["", " \t\n"] {
        let fixture = OauthFixture::new();
        fixture.write_opaque_store(FUTURE);
        let mut explicit = fixture.command("api-key");
        let output = explicit.env("XAI_API_KEY", blank).output().unwrap();
        assert_eq!(output.status.code(), Some(255));
        assert!(String::from_utf8_lossy(&output.stderr).contains("XAI_API_KEY is empty"));

        let mut auto = fixture.command("auto");
        let api_server = serve(
            fixture.api_listener,
            vec![("200 OK", r#"{"output_text":"Answer"}"#.to_string())],
        );
        successful_json(&auto.env("XAI_API_KEY", blank).output().unwrap());
        assert_bearer(&api_server.finish()[0], "opaque-old-access");
    }
}

#[test]
fn oauth_rejects_foreign_api_hosts_before_reading_or_refreshing_credentials() {
    let fixture = OauthFixture::new();
    fixture.write_opaque_store(PAST);
    let commands: Vec<Command> = ["oauth", "auto"]
        .into_iter()
        .map(|auth| {
            let mut command = fixture.command(auth);
            command.args(["--base-url", "https://gateway.invalid/v1"]);
            command
        })
        .collect();
    let token_server = serve(fixture.token_listener, vec![]);
    for mut command in commands {
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(252), "{stderr}");
        assert!(stderr.contains("*.x.ai"), "{stderr}");
    }
    token_server.finish();
    let store = read_store(fixture.temp.path());
    assert_eq!(store["tokens"]["access_token"], "opaque-old-access");
}

#[test]
fn loopback_requests_bypass_http_proxies() {
    let fixture = OauthFixture::new();
    fixture.write_opaque_store(FUTURE);
    let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
    let mut command = fixture.command("oauth");
    command
        .env("http_proxy", &proxy_url)
        .env("ALL_PROXY", &proxy_url);
    let proxy = serve(proxy_listener, vec![]);
    let api_server = serve(
        fixture.api_listener,
        vec![("200 OK", r#"{"output_text":"Answer"}"#.to_string())],
    );
    successful_json(&command.output().unwrap());
    api_server.finish();
    proxy.finish();
}

#[test]
fn get_oauth_status_reports_the_expiry_time_or_null() {
    let temp = tempfile::tempdir().unwrap();
    let status = || {
        successful_json(
            &x_search()
                .args(["auth", "get-oauth-status", "--config-dir"])
                .arg(temp.path())
                .output()
                .unwrap(),
        )
    };
    assert_eq!(status()["AccessTokenExpiresAt"], Value::Null);

    write_auth_fixture(temp.path(), "opaque", Some("refresh"), None);
    assert_eq!(status()["AccessTokenExpiresAt"], Value::Null);
    assert_eq!(status()["AccessTokenExpiring"], false);

    let mut store = read_store(temp.path());
    store["last_refresh"] = json!(PAST);
    store["tokens"]["expires_in"] = json!(3600);
    write_store(temp.path(), &store);
    assert_eq!(status()["AccessTokenExpiresAt"], "2020-01-01T01:00:00Z");
    assert_eq!(status()["AccessTokenExpiring"], true);
}

#[test]
fn get_oauth_status_reports_an_uninspectable_store_as_a_local_error() {
    let temp = tempfile::tempdir().unwrap();
    let not_a_dir = temp.path().join("file");
    fs::write(&not_a_dir, "").unwrap();
    let output = x_search()
        .args(["auth", "get-oauth-status", "--config-dir"])
        .arg(&not_a_dir)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(255));
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to inspect"));
}

#[test]
fn a_stored_token_with_control_characters_is_a_local_error() {
    let fixture = OauthFixture::new();
    write_auth_fixture(fixture.temp.path(), "bad\ntoken", Some("refresh"), None);
    let mut command = fixture.command("oauth");
    let api_server = serve(fixture.api_listener, vec![]);
    let output = command.output().unwrap();
    api_server.finish();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(255), "{stderr}");
    assert!(stderr.contains("control characters"), "{stderr}");
    assert!(!stderr.contains("bad"), "{stderr}");
}

#[test]
fn delete_oauth_credentials_removes_the_store_and_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("store");
    let delete = || {
        x_search()
            .args(["auth", "delete-oauth-credentials", "--config-dir"])
            .arg(&config_dir)
            .output()
            .unwrap()
    };

    let missing = successful_json(&delete());
    assert_eq!(missing["Result"], "NotFound");
    assert!(!config_dir.exists());

    for content in [r#"{"version":1}"#, "{corrupt"] {
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(config_dir.join("auth.json"), content).unwrap();
        let deleted = successful_json(&delete());
        assert_eq!(deleted["Result"], "Deleted");
        assert_eq!(
            deleted["AuthFile"],
            config_dir.join("auth.json").display().to_string()
        );
        assert!(!config_dir.join("auth.json").exists());
    }
    assert_eq!(successful_json(&delete())["Result"], "NotFound");

    #[cfg(unix)]
    {
        let target = temp.path().join("target.json");
        fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, config_dir.join("auth.json")).unwrap();
        let output = delete();
        assert_eq!(output.status.code(), Some(255));
        assert!(target.exists());
        assert!(config_dir.join("auth.json").exists());
    }
}
