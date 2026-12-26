use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, SecondsFormat, Utc};
use rand::Rng;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::cli::{AuthMode, ConfigArgs, SearchPostsArgs, StartOauthLoginArgs};
use crate::error::service;
use crate::service_bail;

const XAI_OAUTH_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_OAUTH_DISCOVERY_URL: &str = "https://auth.x.ai/.well-known/openid-configuration";
const XAI_REFRESH_SKEW_SECONDS: i64 = 120;
const XAI_OAUTH_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const XAI_OAUTH_REDIRECT_HOST: &str = "127.0.0.1";
const XAI_OAUTH_REDIRECT_PORT: u16 = 56121;
const XAI_OAUTH_REDIRECT_PATH: &str = "/callback";
const MAX_CALLBACK_HEADER_BYTES: usize = 16 * 1024;
const CALLBACK_HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_CONFIG_SUBDIR: &str = "x-search";
const AUTH_FILE_NAME: &str = "auth.json";
const AUTH_STORE_VERSION: u64 = 1;
const TEST_DISCOVERY_ENV: &str = "X_SEARCH_TEST_OAUTH_DISCOVERY_URL";

#[derive(Serialize)]
pub enum LoginResult {
    LoggedIn,
    AlreadyLoggedIn,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct StartOauthLoginOutput {
    pub auth_file: String,
    pub result: LoginResult,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct GetOauthStatusOutput {
    pub auth_file: String,
    pub oauth_configured: bool,
    pub access_token_expiring: bool,
    /// RFC 3339 expiry time, or null when neither the token nor the store reveals it.
    pub access_token_expires_at: Option<String>,
}

#[derive(Serialize)]
pub enum DeleteResult {
    Deleted,
    NotFound,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeleteOauthCredentialsOutput {
    pub auth_file: String,
    pub result: DeleteResult,
}

#[derive(Clone, Debug)]
pub(crate) struct OauthEndpoints {
    pub discovery_url: String,
    loopback_origin: Option<(url::Host<String>, u16)>,
}

impl OauthEndpoints {
    pub fn from_env_or_default() -> Result<Self> {
        if let Some(raw) = std::env::var_os(TEST_DISCOVERY_ENV) {
            let raw = raw
                .into_string()
                .map_err(|_| anyhow!("{TEST_DISCOVERY_ENV} is not valid UTF-8"))?;
            if !raw.trim().is_empty() {
                return Self::loopback(raw.trim());
            }
        }
        Ok(Self::production())
    }

    pub fn production() -> Self {
        Self {
            discovery_url: XAI_OAUTH_DISCOVERY_URL.to_string(),
            loopback_origin: None,
        }
    }

    pub fn loopback(discovery_url: &str) -> Result<Self> {
        let url = Url::parse(discovery_url)
            .with_context(|| format!("invalid test OAuth discovery URL: {discovery_url}"))?;
        let host = match url.host() {
            Some(url::Host::Ipv4(ip)) if ip.is_loopback() => url::Host::Ipv4(ip),
            Some(url::Host::Ipv6(ip)) if ip.is_loopback() => url::Host::Ipv6(ip),
            _ => bail!("test OAuth discovery URL must use a loopback IP literal"),
        };
        let Some(port) = url.port() else {
            bail!("test OAuth discovery URL must specify an explicit port");
        };
        if url.scheme() != "http"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!(
                "test OAuth discovery URL must be an http:// loopback URL without credentials, query, or fragment"
            );
        }
        Ok(Self {
            discovery_url: discovery_url.to_string(),
            loopback_origin: Some((host, port)),
        })
    }

    fn allows_loopback_url(&self, url: &Url) -> bool {
        let Some((expected_host, expected_port)) = &self.loopback_origin else {
            return false;
        };
        url.scheme() == "http"
            && url.port() == Some(*expected_port)
            && url.host().map(|h| h.to_owned()).as_ref() == Some(expected_host)
    }
}

fn oauth_http_client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?)
}

fn ensure_config_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    Ok(())
}

fn open_private_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn open_private_new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn acquire_auth_lock(auth_file: &Path) -> Result<File> {
    let lock_path = auth_file.with_extension("lock");
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_config_dir(parent)?;
    }
    let lock_file = open_private_lock_file(&lock_path)
        .with_context(|| format!("failed to open {}", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("failed to lock {}", lock_path.display()))?;
    Ok(lock_file)
}

pub fn get_oauth_status(config: &ConfigArgs) -> Result<GetOauthStatusOutput> {
    let auth_file = auth_file_path(config)?;
    let mut output = GetOauthStatusOutput {
        auth_file: auth_file.display().to_string(),
        oauth_configured: false,
        access_token_expiring: false,
        access_token_expires_at: None,
    };
    if !auth_file
        .try_exists()
        .with_context(|| format!("failed to inspect {}", auth_file.display()))?
    {
        return Ok(output);
    }
    let auth_store = read_auth_store(&auth_file)?;
    output.oauth_configured =
        xai_access_token(&auth_store).is_ok() && xai_refresh_token(&auth_store).is_ok();
    output.access_token_expiring = access_token_is_expiring(&auth_store);
    output.access_token_expires_at = access_token_expiry(&auth_store)
        .and_then(|expiry| DateTime::from_timestamp(expiry, 0))
        .map(|expiry| expiry.to_rfc3339_opts(SecondsFormat::Secs, true));
    Ok(output)
}

pub fn delete_oauth_credentials(config: &ConfigArgs) -> Result<DeleteOauthCredentialsOutput> {
    let auth_file = auth_file_path(config)?;
    let result = delete_auth_store(&auth_file)?;
    Ok(DeleteOauthCredentialsOutput {
        auth_file: auth_file.display().to_string(),
        result,
    })
}

fn delete_auth_store(auth_file: &Path) -> Result<DeleteResult> {
    // Checking before locking avoids creating the config directory for a missing store.
    if !is_deletable_auth_store(auth_file)? {
        return Ok(DeleteResult::NotFound);
    }
    let _lock = acquire_auth_lock(auth_file)?;
    if !is_deletable_auth_store(auth_file)? {
        return Ok(DeleteResult::NotFound);
    }
    fs::remove_file(auth_file)
        .with_context(|| format!("failed to delete {}", auth_file.display()))?;
    Ok(DeleteResult::Deleted)
}

fn is_deletable_auth_store(auth_file: &Path) -> Result<bool> {
    match fs::symlink_metadata(auth_file) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        // Unlinking a symbolic link would leave the credentials in its target.
        Ok(_) => bail!(
            "{} is not a regular file; delete it and any file it links to manually",
            auth_file.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("failed to inspect {}", auth_file.display()))
        }
    }
}

pub async fn start_oauth_login(login_args: &StartOauthLoginArgs) -> Result<StartOauthLoginOutput> {
    let endpoints = OauthEndpoints::from_env_or_default()?;
    start_oauth_login_with(login_args, &endpoints).await
}

pub(crate) async fn start_oauth_login_with(
    login_args: &StartOauthLoginArgs,
    endpoints: &OauthEndpoints,
) -> Result<StartOauthLoginOutput> {
    let client = oauth_http_client(Duration::from_secs(login_args.timeout_seconds))?;
    let auth_file = auth_file_path(&login_args.config)?;
    if !login_args.force {
        if let Ok(auth_store) = read_auth_store(&auth_file) {
            if xai_access_token(&auth_store).is_ok()
                && xai_refresh_token(&auth_store).is_ok()
                && !access_token_is_expiring(&auth_store)
            {
                eprintln!(
                    "Existing xAI OAuth credentials are already available. Run with --force to start a new OAuth login."
                );
                return Ok(StartOauthLoginOutput {
                    auth_file: auth_file.display().to_string(),
                    result: LoginResult::AlreadyLoggedIn,
                });
            }
        }
    }

    let discovery = xai_oauth_discovery(&client, endpoints).await?;
    let authorization_endpoint = discovery
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| service("xAI OIDC discovery response was missing authorization_endpoint"))?
        .trim()
        .to_string();
    let token_endpoint = discovery
        .get("token_endpoint")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| service("xAI OIDC discovery response was missing token_endpoint"))?
        .trim()
        .to_string();
    validate_xai_endpoint_with("authorization endpoint", &authorization_endpoint, endpoints)
        .map_err(|error| service(error.to_string()))?;
    validate_xai_endpoint_with("token endpoint", &token_endpoint, endpoints)
        .map_err(|error| service(error.to_string()))?;

    let listener = bind_xai_callback_listener()?;
    let actual_port = listener.local_addr()?.port();
    let redirect_uri = format!(
        "http://{}:{}{}",
        XAI_OAUTH_REDIRECT_HOST, actual_port, XAI_OAUTH_REDIRECT_PATH
    );
    let code_verifier = oauth_pkce_code_verifier();
    let code_challenge = oauth_pkce_code_challenge(&code_verifier);
    let state = random_hex(16);
    let nonce = random_hex(16);
    let authorize_url = xai_oauth_authorize_url(
        &authorization_endpoint,
        &redirect_uri,
        &code_challenge,
        &state,
        &nonce,
    )?;

    eprintln!("Open this URL to authorize x-search with xAI:");
    eprintln!("{authorize_url}");
    eprintln!();
    eprintln!("Waiting for callback on {redirect_uri}");
    eprintln!("If this runs over SSH, forward the callback port to this machine.");

    if !login_args.no_open_browser {
        if webbrowser::open(&authorize_url).is_ok() {
            eprintln!("Browser opened for xAI authorization.");
        } else {
            eprintln!("Could not open a browser automatically; use the URL above.");
        }
    }

    let callback_wait = Duration::from_secs(login_args.timeout_seconds.saturating_mul(9).max(180));
    let callback =
        wait_for_oauth_callback(listener, XAI_OAUTH_REDIRECT_PATH, &state, callback_wait)?;

    let code = callback
        .code
        .filter(|code| !code.trim().is_empty())
        .ok_or_else(|| service("xAI authorization failed: missing authorization code"))?;

    let token_payload = exchange_xai_oauth_code(
        &client,
        &token_endpoint,
        &code,
        &redirect_uri,
        &code_verifier,
    )
    .await?;

    save_xai_oauth_login(
        &auth_file,
        token_payload,
        json!({
            "authorization_endpoint": authorization_endpoint,
            "token_endpoint": token_endpoint,
        }),
        redirect_uri,
    )?;

    eprintln!("Login successful. Tokens were saved without printing them.");
    Ok(StartOauthLoginOutput {
        auth_file: auth_file.display().to_string(),
        result: LoginResult::LoggedIn,
    })
}

async fn xai_oauth_discovery(
    client: &reqwest::Client,
    endpoints: &OauthEndpoints,
) -> Result<Value> {
    let response = client
        .get(&endpoints.discovery_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| {
            service(format!(
                "xAI OIDC discovery failed: {}",
                error.without_url()
            ))
        })?;
    let status = response.status();
    if !status.is_success() {
        service_bail!("xAI OIDC discovery returned {status}");
    }
    let value: Value = response.json().await.map_err(|error| {
        service(format!(
            "failed to parse xAI OIDC discovery response as JSON: {}",
            error.without_url()
        ))
    })?;
    if !value.is_object() {
        service_bail!("xAI OIDC discovery response was not a JSON object");
    }
    Ok(value)
}

fn bind_xai_callback_listener() -> Result<TcpListener> {
    TcpListener::bind((XAI_OAUTH_REDIRECT_HOST, XAI_OAUTH_REDIRECT_PORT))
        .or_else(|_| TcpListener::bind((XAI_OAUTH_REDIRECT_HOST, 0)))
        .context("failed to bind xAI OAuth callback listener")
}

#[derive(Debug, Default)]
pub(crate) struct CallbackResult {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

enum CallbackDisposition {
    BadRequest,
    NotFound,
    Authorized(CallbackResult),
    AuthorizationError(String),
}

pub(crate) fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_path: &str,
    expected_state: &str,
    timeout: Duration,
) -> Result<CallbackResult> {
    listener.set_nonblocking(true)?;
    let start = Instant::now();
    while start.elapsed() < timeout {
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                stream.set_nonblocking(false)?;
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    break;
                }
                // One deadline covers all reads, so a slow client cannot extend the wait.
                let header_deadline = Instant::now() + remaining.min(CALLBACK_HEADER_TIMEOUT);
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                let mut buffer = Vec::with_capacity(1024);
                let mut chunk = [0_u8; 1024];
                let mut complete_headers = false;
                let mut read_failed = false;
                while buffer.len() < MAX_CALLBACK_HEADER_BYTES {
                    let read_timeout = header_deadline.saturating_duration_since(Instant::now());
                    // A zero timeout is an error, which also ends the read at the deadline.
                    if stream.set_read_timeout(Some(read_timeout)).is_err() {
                        read_failed = true;
                        break;
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(size) => {
                            let take = size.min(MAX_CALLBACK_HEADER_BYTES - buffer.len());
                            buffer.extend_from_slice(&chunk[..take]);
                            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                                complete_headers = true;
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            read_failed = true;
                            break;
                        }
                    }
                }

                if buffer.is_empty() && !read_failed {
                    continue;
                }
                if !complete_headers {
                    write_callback_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "<html><body><h1>Bad Request</h1></body></html>",
                    );
                    continue;
                }

                let header_end = buffer
                    .windows(2)
                    .position(|window| window == b"\r\n")
                    .unwrap_or(buffer.len());
                let Some(target) = std::str::from_utf8(&buffer[..header_end])
                    .ok()
                    .and_then(parse_get_request_target)
                else {
                    write_callback_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "<html><body><h1>Bad Request</h1></body></html>",
                    );
                    continue;
                };

                match classify_callback_target(target, expected_path, expected_state) {
                    CallbackDisposition::BadRequest => {
                        write_callback_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "<html><body><h1>Bad Request</h1></body></html>",
                        );
                    }
                    CallbackDisposition::NotFound => {
                        write_callback_http_response(
                            &mut stream,
                            "404 Not Found",
                            "<html><body><h1>Not Found</h1></body></html>",
                        );
                    }
                    CallbackDisposition::Authorized(result) => {
                        write_callback_http_response(
                            &mut stream,
                            "200 OK",
                            "<html><body><h1>x-search authorization received.</h1>You can close this tab.</body></html>",
                        );
                        return Ok(result);
                    }
                    CallbackDisposition::AuthorizationError(detail) => {
                        write_callback_http_response(
                            &mut stream,
                            "200 OK",
                            "<html><body><h1>x-search authorization failed.</h1>You can close this tab.</body></html>",
                        );
                        service_bail!("xAI authorization failed: {detail}");
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error).context("failed while waiting for OAuth callback"),
        }
    }
    service_bail!("xAI authorization timed out waiting for the local callback")
}

fn parse_get_request_target(request_line: &str) -> Option<&str> {
    let mut parts = request_line.split_ascii_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if method != "GET"
        || !version.starts_with("HTTP/")
        || !target.starts_with('/')
        || target.starts_with("//")
    {
        return None;
    }
    Some(target)
}

fn classify_callback_target(
    target: &str,
    expected_path: &str,
    expected_state: &str,
) -> CallbackDisposition {
    let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        return CallbackDisposition::BadRequest;
    };
    if url.host_str() != Some("127.0.0.1") {
        return CallbackDisposition::BadRequest;
    }
    if url.path() != expected_path {
        return CallbackDisposition::NotFound;
    }

    let mut result = CallbackResult::default();
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => result.code = Some(value.into_owned()),
            "state" => result.state = Some(value.into_owned()),
            "error" => result.error = Some(value.into_owned()),
            "error_description" => result.error_description = Some(value.into_owned()),
            _ => {}
        }
    }

    if result.state.as_deref() != Some(expected_state) {
        return CallbackDisposition::BadRequest;
    }

    let non_empty_error = result
        .error
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let non_empty_code = result
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if let Some(error_code) = non_empty_error {
        let raw_detail = result
            .error_description
            .as_deref()
            .filter(|desc| !desc.trim().is_empty())
            .unwrap_or(error_code);
        let detail = sanitize_terminal_single_line(raw_detail);
        let detail = if detail.is_empty() {
            "authorization error".to_string()
        } else {
            detail
        };
        return CallbackDisposition::AuthorizationError(detail);
    }

    if non_empty_code.is_none() {
        return CallbackDisposition::BadRequest;
    }

    CallbackDisposition::Authorized(result)
}

fn sanitize_terminal_single_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(ch, '\n' | '\r' | '\t') {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn write_callback_http_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn xai_oauth_authorize_url(
    authorization_endpoint: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    nonce: &str,
) -> Result<String> {
    let mut url = Url::parse(authorization_endpoint)?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", XAI_OAUTH_CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", XAI_OAUTH_SCOPE)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("plan", "generic")
        .append_pair("referrer", "x-search");
    Ok(url.to_string())
}

async fn exchange_xai_oauth_code(
    client: &reqwest::Client,
    token_endpoint: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<Value> {
    let body = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", XAI_OAUTH_CLIENT_ID),
        ("code_verifier", code_verifier),
    ])?;
    let response = client
        .post(token_endpoint)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .map_err(|error| {
            service(format!(
                "xAI token exchange failed: {}",
                error.without_url()
            ))
        })?;
    let status = response.status();
    if !status.is_success() {
        service_bail!("xAI token exchange failed with {status}");
    }
    let value: Value = response.json().await.map_err(|error| {
        service(format!(
            "failed to parse xAI token exchange response as JSON: {}",
            error.without_url()
        ))
    })?;
    if !value.is_object() {
        service_bail!("xAI token exchange response was not a JSON object");
    }
    if value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .is_none()
    {
        service_bail!("xAI token exchange did not return an access_token");
    }
    if value
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .is_none()
    {
        service_bail!("xAI token exchange did not return a refresh_token");
    }
    Ok(value)
}

fn save_xai_oauth_login(
    auth_file: &Path,
    token_payload: Value,
    discovery: Value,
    redirect_uri: String,
) -> Result<()> {
    let _lock = acquire_auth_lock(auth_file)?;

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let auth_store = json!({
        "version": AUTH_STORE_VERSION,
        "updated_at": now,
        "last_refresh": now,
        "auth_mode": "oauth_pkce",
        "redirect_uri": redirect_uri,
        "discovery": discovery,
        "tokens": {
            "access_token": token_payload.get("access_token").cloned().unwrap_or(Value::Null),
            "refresh_token": token_payload.get("refresh_token").cloned().unwrap_or(Value::Null),
            "expires_in": token_payload.get("expires_in").cloned().unwrap_or(Value::Null),
            "token_type": token_payload.get("token_type").cloned().unwrap_or_else(|| json!("Bearer")),
        },
    });
    write_auth_store(auth_file, &auth_store)?;
    Ok(())
}

fn oauth_pkce_code_verifier() -> String {
    let mut bytes = [0_u8; 64];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn oauth_pkce_code_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn random_hex(byte_len: usize) -> String {
    let mut bytes = vec![0_u8; byte_len];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub async fn resolve_runtime_credentials(
    args: &SearchPostsArgs,
    timeout: Duration,
) -> Result<String> {
    let endpoints = OauthEndpoints::from_env_or_default()?;
    resolve_runtime_credentials_with(args, timeout, &endpoints).await
}

pub(crate) async fn resolve_runtime_credentials_with(
    args: &SearchPostsArgs,
    timeout: Duration,
    endpoints: &OauthEndpoints,
) -> Result<String> {
    if uses_oauth(args) {
        resolve_oauth_credentials(args, timeout, endpoints).await
    } else {
        resolve_api_key_credentials(args)
    }
}

/// Whether the request uses stored OAuth credentials; `auto` treats a blank API key variable as unset.
pub fn uses_oauth(args: &SearchPostsArgs) -> bool {
    match args.auth {
        AuthMode::ApiKey => false,
        AuthMode::Oauth => true,
        AuthMode::Auto => std::env::var_os(args.api_key_env.trim())
            .is_none_or(|value| value.to_string_lossy().trim().is_empty()),
    }
}

/// Returns a token that replaces `rejected`, refreshing unless another process already rotated it.
pub async fn renew_rejected_credentials(
    args: &SearchPostsArgs,
    timeout: Duration,
    rejected: &str,
) -> Result<String> {
    let endpoints = OauthEndpoints::from_env_or_default()?;
    let auth_file = auth_file_path(&args.config)?;
    let client = oauth_http_client(timeout)?;
    refresh_xai_oauth_tokens(&auth_file, &client, &endpoints, Some(rejected)).await
}

fn resolve_api_key_credentials(args: &SearchPostsArgs) -> Result<String> {
    let env_name = args.api_key_env.trim();
    let raw = std::env::var(env_name)
        .with_context(|| format!("{env_name} is not set or is not valid UTF-8"))?;
    let bearer_token = raw.trim();
    if bearer_token.is_empty() {
        bail!("{env_name} is empty");
    }
    if bearer_token.chars().any(char::is_control) {
        bail!("{env_name} contains control characters");
    }
    Ok(bearer_token.to_string())
}

async fn resolve_oauth_credentials(
    args: &SearchPostsArgs,
    timeout: Duration,
    endpoints: &OauthEndpoints,
) -> Result<String> {
    let auth_file = auth_file_path(&args.config)?;
    let auth_store = read_auth_store(&auth_file)?;
    let access_token = xai_access_token(&auth_store)?;

    if access_token_is_expiring(&auth_store) {
        let client = oauth_http_client(timeout)?;
        refresh_xai_oauth_tokens(&auth_file, &client, endpoints, None).await
    } else {
        sendable_stored_token(access_token)
    }
}

async fn refresh_xai_oauth_tokens(
    auth_file: &Path,
    client: &reqwest::Client,
    endpoints: &OauthEndpoints,
    rejected: Option<&str>,
) -> Result<String> {
    let _lock = acquire_auth_lock(auth_file)?;

    let mut auth_store = read_auth_store(auth_file)?;
    let access_token = xai_access_token(&auth_store)?;
    if rejected != Some(access_token.as_str()) && !access_token_is_expiring(&auth_store) {
        return sendable_stored_token(access_token);
    }

    let refresh_token = xai_refresh_token(&auth_store)?;
    let token_endpoint = validated_token_endpoint(&auth_store, client, endpoints).await?;

    let body = serde_urlencoded::to_string([
        ("grant_type", "refresh_token"),
        ("client_id", XAI_OAUTH_CLIENT_ID),
        ("refresh_token", refresh_token.as_str()),
    ])?;

    let response = client
        .post(&token_endpoint)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .map_err(|error| {
            service(format!(
                "failed to refresh xAI OAuth token: {}",
                error.without_url()
            ))
        })?;
    let status = response.status();
    if !status.is_success() {
        if matches!(status.as_u16(), 400 | 401) {
            service_bail!(
                "xAI OAuth token refresh failed with {status}. Run x-search auth start-oauth-login to re-authenticate."
            );
        }
        service_bail!("xAI OAuth token refresh failed with {status}");
    }
    let value: Value = response.json().await.map_err(|error| {
        service(format!(
            "failed to parse xAI token refresh response as JSON: {}",
            error.without_url()
        ))
    })?;
    if !value.is_object() {
        service_bail!("xAI token refresh response was not a JSON object");
    }

    let root = auth_store
        .as_object_mut()
        .ok_or_else(|| anyhow!("auth store is not a JSON object"))?;
    let tokens = root
        .entry("tokens".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("auth store tokens field is not a JSON object"))?;
    let refreshed_access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| service("xAI token refresh response was missing access_token"))?;
    tokens.insert("access_token".to_string(), json!(refreshed_access_token));
    tokens.insert(
        "refresh_token".to_string(),
        json!(value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|token| !token.trim().is_empty())
            .unwrap_or(&refresh_token)),
    );
    // The ID token carries profile claims that no command reads.
    tokens.remove("id_token");
    if let Some(expires_in) = value.get("expires_in") {
        tokens.insert("expires_in".to_string(), expires_in.clone());
    } else {
        // The previous lifetime says nothing about the new access token.
        tokens.remove("expires_in");
    }
    if let Some(token_type) = value.get("token_type").and_then(Value::as_str) {
        tokens.insert("token_type".to_string(), json!(token_type));
    }

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    root.insert("last_refresh".to_string(), json!(now.clone()));
    root.insert("auth_mode".to_string(), json!("oauth_pkce"));
    root.entry("discovery".to_string())
        .or_insert_with(|| json!({ "token_endpoint": token_endpoint }));
    root.insert("updated_at".to_string(), json!(now));
    root.insert("version".to_string(), json!(AUTH_STORE_VERSION));

    write_auth_store(auth_file, &auth_store)?;
    xai_access_token(&auth_store)
}

async fn validated_token_endpoint(
    auth_store: &Value,
    client: &reqwest::Client,
    endpoints: &OauthEndpoints,
) -> Result<String> {
    if let Some(endpoint) = auth_store
        .pointer("/discovery/token_endpoint")
        .and_then(Value::as_str)
        .filter(|endpoint| !endpoint.trim().is_empty())
    {
        let endpoint = endpoint.trim().to_string();
        validate_xai_endpoint_with("token endpoint", &endpoint, endpoints)?;
        return Ok(endpoint);
    }

    let value = xai_oauth_discovery(client, endpoints).await?;
    let endpoint = value
        .get("token_endpoint")
        .and_then(Value::as_str)
        .filter(|endpoint| !endpoint.trim().is_empty())
        .ok_or_else(|| service("xAI OIDC discovery response was missing token_endpoint"))?
        .trim()
        .to_string();
    validate_xai_endpoint_with("token endpoint", &endpoint, endpoints)
        .map_err(|error| service(error.to_string()))?;
    Ok(endpoint)
}

fn auth_file_path(config: &ConfigArgs) -> Result<PathBuf> {
    auth_file_path_with(config, |key| std::env::var_os(key))
}

pub(crate) fn auth_file_path_with(
    config: &ConfigArgs,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    if let Some(dir) = &config.config_dir {
        if dir.as_os_str().is_empty() || dir.to_string_lossy().trim().is_empty() {
            bail!("--config-dir must not be empty");
        }
        return Ok(dir.join(AUTH_FILE_NAME));
    }
    let config_dir = get_env("X_SEARCH_CONFIG_DIR")
        .filter(|value| !value.is_empty() && !value.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| default_config_dir_with(&get_env))
        .ok_or_else(|| {
            anyhow!(
                "could not resolve x-search config dir; set --config-dir or X_SEARCH_CONFIG_DIR"
            )
        })?;
    Ok(config_dir.join(AUTH_FILE_NAME))
}

fn default_config_dir_with(get_env: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(xdg) = get_env("XDG_CONFIG_HOME") {
        let xdg = PathBuf::from(xdg);
        if !xdg.as_os_str().is_empty() && xdg.is_absolute() {
            return Some(xdg.join(DEFAULT_CONFIG_SUBDIR));
        }
    }
    get_env("HOME")
        .filter(|home| !home.is_empty() && !home.to_string_lossy().trim().is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join(DEFAULT_CONFIG_SUBDIR)
        })
}

fn read_auth_store(auth_file: &Path) -> Result<Value> {
    let text = match fs::read_to_string(auth_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(error).with_context(|| {
                format!(
                    "x-search auth store was not found at {}. Run x-search auth start-oauth-login to authenticate.",
                    auth_file.display()
                )
            });
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to read x-search auth store at {}",
                    auth_file.display()
                )
            });
        }
    };
    serde_json::from_str(&text).with_context(|| {
        format!(
            "failed to parse x-search auth store at {}",
            auth_file.display()
        )
    })
}

pub(crate) fn write_auth_store(auth_file: &Path, auth_store: &Value) -> Result<()> {
    if let Some(parent) = auth_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_config_dir(parent)?;
    }
    let payload = format!("{}\n", serde_json::to_string_pretty(auth_store)?);
    let tmp_path = auth_file.with_file_name(format!(
        "{}.tmp.{}.{}",
        auth_file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(AUTH_FILE_NAME),
        std::process::id(),
        random_hex(8)
    ));
    let result = (|| -> Result<()> {
        let mut file = open_private_new_file(&tmp_path)
            .with_context(|| format!("failed to create {}", tmp_path.display()))?;
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, auth_file).with_context(|| {
            format!(
                "failed to replace {} with {}",
                auth_file.display(),
                tmp_path.display()
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn xai_access_token(auth_store: &Value) -> Result<String> {
    auth_store
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow!(
                "xAI OAuth state is missing access_token. Run x-search auth start-oauth-login to re-authenticate."
            )
        })
}

/// Rejects a stored token that cannot be sent in a header, as `resolve_api_key_credentials` does.
fn sendable_stored_token(access_token: String) -> Result<String> {
    if access_token.chars().any(char::is_control) {
        bail!(
            "xAI OAuth access_token contains control characters. Run x-search auth start-oauth-login --force to re-authenticate."
        );
    }
    Ok(access_token)
}

fn xai_refresh_token(auth_store: &Value) -> Result<String> {
    auth_store
        .pointer("/tokens/refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow!(
                "xAI OAuth state is missing refresh_token. Run x-search auth start-oauth-login to re-authenticate."
            )
        })
}

fn access_token_is_expiring(auth_store: &Value) -> bool {
    access_token_is_expiring_at(auth_store, Utc::now().timestamp(), XAI_REFRESH_SKEW_SECONDS)
}

/// An unknown expiry counts as not expiring; a `401` response then triggers the refresh.
fn access_token_is_expiring_at(auth_store: &Value, now_secs: i64, skew_seconds: i64) -> bool {
    access_token_expiry(auth_store)
        .is_some_and(|expiry| expiry <= now_secs.saturating_add(skew_seconds))
}

/// Unix expiry time from the JWT `exp` claim, or from `last_refresh + expires_in` for other tokens.
fn access_token_expiry(auth_store: &Value) -> Option<i64> {
    let access_token = xai_access_token(auth_store).ok()?;
    jwt_expiry(&access_token).or_else(|| {
        let last_refresh = auth_store.get("last_refresh")?.as_str()?;
        let last_refresh = DateTime::parse_from_rfc3339(last_refresh).ok()?;
        let expires_in = whole_seconds(auth_store.pointer("/tokens/expires_in")?)?;
        Some(last_refresh.timestamp().saturating_add(expires_in))
    })
}

fn jwt_expiry(access_token: &str) -> Option<i64> {
    let mut parts = access_token.split('.');
    let (Some(header), Some(payload), Some(_signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if header.is_empty() || payload.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    whole_seconds(claims.get("exp")?)
}

fn whole_seconds(value: &Value) -> Option<i64> {
    // Float-to-integer casts saturate, so out-of-range values stay ordered.
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|seconds| seconds.ceil() as i64))
}

/// Whether the URL uses `https` on `x.ai` or a `*.x.ai` subdomain.
pub fn is_xai_https(url: &Url) -> bool {
    url.scheme() == "https" && has_xai_host(url)
}

fn has_xai_host(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host == "x.ai" || host.ends_with(".x.ai"))
}

#[cfg(test)]
pub(crate) fn validate_xai_endpoint(kind: &str, endpoint: &str) -> Result<()> {
    validate_xai_endpoint_with(kind, endpoint, &OauthEndpoints::production())
}

fn validate_xai_endpoint_with(
    kind: &str,
    endpoint: &str,
    endpoints: &OauthEndpoints,
) -> Result<()> {
    let url = Url::parse(endpoint).map_err(|_| anyhow!("invalid xAI OAuth {kind}"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("xAI OAuth {kind} must not contain credentials, a query, or a fragment");
    }
    if endpoints.allows_loopback_url(&url) {
        return Ok(());
    }
    if url.scheme() != "https" {
        bail!("xAI OAuth {kind} must use https");
    }
    if !has_xai_host(&url) {
        bail!("xAI OAuth {kind} host must be x.ai or a *.x.ai subdomain");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::TcpStream;
    use std::thread;

    use base64::engine::general_purpose::URL_SAFE;

    use super::*;
    use crate::error::classify;

    fn make_jwt(payload: &Value, padded: bool) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let raw_payload = serde_json::to_vec(payload).unwrap();
        let body = if padded {
            URL_SAFE.encode(raw_payload)
        } else {
            URL_SAFE_NO_PAD.encode(raw_payload)
        };
        format!("{header}.{body}.sig")
    }

    #[test]
    fn validates_xai_endpoint_hosts_components_and_kind_labels() {
        assert!(validate_xai_endpoint("token endpoint", "https://auth.x.ai/oauth2/token").is_ok());
        assert!(validate_xai_endpoint("authorization endpoint", "https://x.ai/authorize").is_ok());

        let bad_host =
            validate_xai_endpoint("authorization endpoint", "https://evil.example/authorize")
                .unwrap_err()
                .to_string();
        assert!(bad_host.contains("authorization endpoint"), "{bad_host}");

        let bad_scheme = validate_xai_endpoint("token endpoint", "http://auth.x.ai/token")
            .unwrap_err()
            .to_string();
        assert!(bad_scheme.contains("token endpoint"), "{bad_scheme}");

        for url in [
            "https://user:pass@auth.x.ai/oauth2/token",
            "https://auth.x.ai/oauth2/token?leak=1",
            "https://auth.x.ai/oauth2/token#frag",
        ] {
            let err = validate_xai_endpoint("token endpoint", url)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("credentials, a query, or a fragment"),
                "{url}: {err}"
            );
        }
    }

    #[test]
    fn checks_jwt_expiry_boundaries_padding_and_numeric_formats() {
        let now = 1_700_000_000_i64;
        let skew = XAI_REFRESH_SKEW_SECONDS;
        let expiring = |token: String| {
            access_token_is_expiring_at(&json!({"tokens": {"access_token": token}}), now, skew)
        };

        for undated in ["opaque-token", "two.parts", "four.parts.extra.tail"] {
            assert!(!expiring(undated.to_string()), "{undated}");
        }
        for (exp, padded, expected) in [
            (json!(now - 1), false, true),
            (json!(now + skew), true, true),
            (json!(now + skew + 1), true, false),
            (json!(-1), false, true),
            (json!(-12.5), false, true),
            (json!((now + skew) as f64), false, true),
            (json!((now + skew) as f64 + 0.5), false, false),
            (json!(u64::MAX), false, false),
            (json!("not a number"), false, false),
        ] {
            assert_eq!(
                expiring(make_jwt(&json!({ "exp": exp }), padded)),
                expected,
                "{exp}"
            );
        }
    }

    #[test]
    fn dates_opaque_tokens_from_the_last_refresh_and_prefers_the_jwt_claim() {
        let refreshed = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .timestamp();
        let store = |token: &str, last_refresh: Value, expires_in: Value| {
            json!({
                "last_refresh": last_refresh,
                "tokens": {"access_token": token, "expires_in": expires_in}
            })
        };
        let opaque = store("opaque", json!("2026-01-01T00:00:00Z"), json!(3600));
        assert_eq!(access_token_expiry(&opaque), Some(refreshed + 3600));
        assert!(!access_token_is_expiring_at(&opaque, refreshed + 3479, 120));
        assert!(access_token_is_expiring_at(&opaque, refreshed + 3480, 120));

        let undated_jwt = make_jwt(&json!({"sub": "fixture"}), false);
        assert_eq!(
            access_token_expiry(&store(
                &undated_jwt,
                json!("2026-01-01T00:00:00Z"),
                json!(60)
            )),
            Some(refreshed + 60)
        );
        let dated_jwt = make_jwt(&json!({"exp": 42}), false);
        assert_eq!(
            access_token_expiry(&store(
                &dated_jwt,
                json!("2026-01-01T00:00:00Z"),
                json!(3600)
            )),
            Some(42)
        );

        for (last_refresh, expires_in) in [
            (Value::Null, json!(3600)),
            (json!("yesterday"), json!(3600)),
            (json!("2026-01-01T00:00:00Z"), Value::Null),
        ] {
            assert_eq!(
                access_token_expiry(&store("opaque", last_refresh, expires_in)),
                None
            );
        }
    }

    #[test]
    fn recognizes_https_xai_hosts() {
        for (url, expected) in [
            ("https://api.x.ai/v1", true),
            ("https://X.AI/v1", true),
            ("http://api.x.ai/v1", false),
            ("https://notx.ai/v1", false),
            ("https://x.ai.example/v1", false),
        ] {
            assert_eq!(is_xai_https(&Url::parse(url).unwrap()), expected, "{url}");
        }
    }

    #[test]
    fn matches_rfc7636_pkce_s256_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            oauth_pkce_code_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn reads_tokens_from_flat_auth_store() {
        let store = json!({
            "version": 1,
            "tokens": {
                "access_token": "access",
                "refresh_token": "refresh"
            }
        });
        assert_eq!(xai_access_token(&store).unwrap(), "access");
        assert_eq!(xai_refresh_token(&store).unwrap(), "refresh");
    }

    #[test]
    fn callback_listener_ignores_noise_and_accepts_delayed_fragmented_request() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();

        let client_thread = thread::spawn(move || {
            // 1. Empty connection immediately closed
            drop(TcpStream::connect(addr).unwrap());

            let send = |req: &str| -> String {
                let mut stream = TcpStream::connect(addr).unwrap();
                stream.write_all(req.as_bytes()).unwrap();
                let mut resp = String::new();
                stream.read_to_string(&mut resp).unwrap();
                resp
            };

            // 2. Unrelated path -> 404 Not Found
            let favicon = send("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            assert!(
                favicon.starts_with("HTTP/1.1 404 Not Found\r\n"),
                "{favicon}"
            );
            assert!(favicon.contains("Cache-Control: no-store\r\n"), "{favicon}");

            // 3. Mismatched state even with error + ANSI escape -> 400 Bad Request, keeps waiting
            let bad_state = send(
                "GET /callback?state=wrong&error=access_denied&error_description=%1B%5B31mFake HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            );
            assert!(
                bad_state.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{bad_state}"
            );

            // 4. Authority-injection target -> 400 Bad Request
            let authority_bypass =
                send("GET @evil.example/callback?code=x&state=expected-state HTTP/1.1\r\n\r\n");
            assert!(
                authority_bypass.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{authority_bypass}"
            );

            // 5. Missing both code and error with matching state -> 400 Bad Request
            let missing_params =
                send("GET /callback?state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            assert!(
                missing_params.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{missing_params}"
            );

            // 6. Real callback: 100ms delay after connect (macOS O_NONBLOCK simulation) + split TCP segments
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.set_nodelay(true).unwrap();
            thread::sleep(Duration::from_millis(100));
            stream.write_all(b"GET /callback?code=valid-code&").unwrap();
            thread::sleep(Duration::from_millis(40));
            stream
                .write_all(b"state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .unwrap();
            let mut ok_resp = String::new();
            stream.read_to_string(&mut ok_resp).unwrap();
            assert!(ok_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{ok_resp}");
        });

        let callback = wait_for_oauth_callback(
            listener,
            XAI_OAUTH_REDIRECT_PATH,
            "expected-state",
            Duration::from_secs(5),
        )
        .unwrap();
        client_thread.join().unwrap();
        assert_eq!(callback.code.as_deref(), Some("valid-code"));
    }

    #[test]
    fn a_slow_client_cannot_extend_the_callback_wait() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        // Stops at the first failed write, or after 2 s if the wait ignores its deadline.
        let client_thread = thread::spawn(move || {
            for _ in 0..100 {
                if stream.write_all(b"G").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });

        let start = Instant::now();
        let error = wait_for_oauth_callback(
            listener,
            XAI_OAUTH_REDIRECT_PATH,
            "expected-state",
            Duration::from_millis(200),
        )
        .unwrap_err();
        let elapsed = start.elapsed();
        client_thread.join().unwrap();
        assert_eq!(classify(error).exit_code(), 254);
        assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");
    }

    #[test]
    fn callback_sanitizes_ansi_escapes_on_authenticated_oauth_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();

        let client_thread = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .write_all(
                    b"GET /callback?state=expected&error=access_denied&error_description=%1B%5B31mDenied%1B%5B0m%0Ainjected HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                )
                .unwrap();
            let mut resp = String::new();
            let _ = stream.read_to_string(&mut resp);
        });

        let err = wait_for_oauth_callback(
            listener,
            XAI_OAUTH_REDIRECT_PATH,
            "expected",
            Duration::from_secs(5),
        )
        .unwrap_err();
        client_thread.join().unwrap();

        let classified = classify(err);
        assert_eq!(classified.exit_code(), 254);
        assert!(
            classified.message().contains("Denied injected"),
            "{classified}"
        );
        assert!(!classified.message().contains('\x1b'), "{classified}");
        assert!(!classified.message().contains('\n'), "{classified}");
    }

    #[test]
    fn auth_store_enforces_private_permissions_and_cleans_up_temp_files_on_error() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("nested").join("x-search");
        let auth_file = config_dir.join("auth.json");

        write_auth_store(&auth_file, &json!({"version": 1})).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&auth_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // Force fs::rename failure by pointing auth_file at an existing directory
        let directory_target = temp.path().join("is_a_dir");
        fs::create_dir(&directory_target).unwrap();
        assert!(write_auth_store(&directory_target, &json!({"version": 1})).is_err());

        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn config_dir_resolution_rejects_empty_and_relative_xdg_fallbacks() {
        let env_from = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, OsString> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), OsString::from(*v)))
                .collect();
            move |key: &str| map.get(key).cloned()
        };

        // Empty X_SEARCH_CONFIG_DIR, relative XDG_CONFIG_HOME, empty HOME -> error (no CWD fallback)
        let res = auth_file_path_with(
            &ConfigArgs::default(),
            env_from(&[
                ("X_SEARCH_CONFIG_DIR", ""),
                ("XDG_CONFIG_HOME", "relative/xdg"),
                ("HOME", ""),
            ]),
        );
        assert!(res.is_err());

        // Relative XDG_CONFIG_HOME falls back to absolute HOME
        let res = auth_file_path_with(
            &ConfigArgs::default(),
            env_from(&[("XDG_CONFIG_HOME", "relative/xdg"), ("HOME", "/home/alice")]),
        )
        .unwrap();
        assert_eq!(res, PathBuf::from("/home/alice/.config/x-search/auth.json"));

        // Absolute XDG_CONFIG_HOME overrides HOME
        let res = auth_file_path_with(
            &ConfigArgs::default(),
            env_from(&[("XDG_CONFIG_HOME", "/xdg/root"), ("HOME", "/home/alice")]),
        )
        .unwrap();
        assert_eq!(res, PathBuf::from("/xdg/root/x-search/auth.json"));

        // Non-empty X_SEARCH_CONFIG_DIR overrides XDG_CONFIG_HOME
        let res = auth_file_path_with(
            &ConfigArgs::default(),
            env_from(&[
                ("X_SEARCH_CONFIG_DIR", "/custom/store"),
                ("XDG_CONFIG_HOME", "/xdg/root"),
            ]),
        )
        .unwrap();
        assert_eq!(res, PathBuf::from("/custom/store/auth.json"));
    }
}
