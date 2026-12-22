use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{SecondsFormat, Utc};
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
pub const XAI_REFRESH_SKEW_SECONDS: u64 = 120;
const XAI_OAUTH_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const XAI_OAUTH_REDIRECT_HOST: &str = "127.0.0.1";
const XAI_OAUTH_REDIRECT_PORT: u16 = 56121;
const XAI_OAUTH_REDIRECT_PATH: &str = "/callback";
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
    Ok(reqwest::Client::builder().timeout(timeout).build()?)
}

fn acquire_auth_lock(auth_file: &Path) -> Result<File> {
    let lock_path = auth_file.with_extension("lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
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
    };
    if !auth_file.exists() {
        return Ok(output);
    }
    let auth_store = read_auth_store(&auth_file)?;
    output.oauth_configured =
        xai_access_token(&auth_store).is_ok() && xai_refresh_token(&auth_store).is_ok();
    output.access_token_expiring = xai_access_token(&auth_store)
        .map(|token| access_token_is_expiring(&token, XAI_REFRESH_SKEW_SECONDS))
        .unwrap_or(false);
    Ok(output)
}

pub async fn start_oauth_login(login_args: &StartOauthLoginArgs) -> Result<StartOauthLoginOutput> {
    let endpoints = OauthEndpoints::from_env_or_default()?;
    start_oauth_login_with(login_args, &endpoints).await
}

pub(crate) async fn start_oauth_login_with(
    login_args: &StartOauthLoginArgs,
    endpoints: &OauthEndpoints,
) -> Result<StartOauthLoginOutput> {
    let client = oauth_http_client(Duration::from_secs(login_args.timeout_seconds.max(20)))?;
    let auth_file = auth_file_path(&login_args.config)?;
    if !login_args.force {
        if let Ok(auth_store) = read_auth_store(&auth_file) {
            if let Ok(access_token) = xai_access_token(&auth_store) {
                if !access_token_is_expiring(&access_token, 60) {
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
    validate_xai_endpoint_with(&authorization_endpoint, endpoints)?;
    validate_xai_endpoint_with(&token_endpoint, endpoints)?;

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

    if login_args.open_browser && !login_args.no_open_browser {
        if webbrowser::open(&authorize_url).is_ok() {
            eprintln!("Browser opened for xAI authorization.");
        } else {
            eprintln!("Could not open a browser automatically; use the URL above.");
        }
    }

    let callback = wait_for_oauth_callback(
        listener,
        XAI_OAUTH_REDIRECT_PATH,
        Duration::from_secs(login_args.timeout_seconds.max(20) * 9),
    )?;

    if let Some(error) = callback.error {
        service_bail!(
            "xAI authorization failed: {}",
            callback.error_description.unwrap_or(error)
        );
    }
    if callback.state.as_deref() != Some(state.as_str()) {
        service_bail!("xAI authorization failed: state mismatch");
    }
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
        .map_err(|e| service(format!("xAI OIDC discovery failed: {e}")))?;
    let status = response.status();
    let value: Value = response.json().await.map_err(|e| {
        service(format!(
            "failed to parse xAI OIDC discovery response as JSON: {e}"
        ))
    })?;
    if !status.is_success() {
        service_bail!("xAI OIDC discovery returned {status}");
    }
    Ok(value)
}

fn bind_xai_callback_listener() -> Result<TcpListener> {
    TcpListener::bind((XAI_OAUTH_REDIRECT_HOST, XAI_OAUTH_REDIRECT_PORT))
        .or_else(|_| TcpListener::bind((XAI_OAUTH_REDIRECT_HOST, 0)))
        .context("failed to bind xAI OAuth callback listener")
}

#[derive(Default)]
struct CallbackResult {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_path: &str,
    timeout: Duration,
) -> Result<CallbackResult> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout.max(Duration::from_secs(30));
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                let mut buffer = [0_u8; 4096];
                let size = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..size]);
                let first_line = request.lines().next().unwrap_or_default();
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let result = parse_callback_path(path, expected_path);
                let ok = result.as_ref().map(|r| r.error.is_none()).unwrap_or(false);
                write_callback_response(&mut stream, ok)?;
                if let Ok(result) = result {
                    return Ok(result);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error).context("failed while waiting for OAuth callback"),
        }
    }
    service_bail!("xAI authorization timed out waiting for the local callback")
}

fn parse_callback_path(path: &str, expected_path: &str) -> Result<CallbackResult> {
    let url = Url::parse(&format!("http://127.0.0.1{path}"))?;
    if url.path() != expected_path {
        bail!("unexpected OAuth callback path: {}", url.path());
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
    Ok(result)
}

fn write_callback_response(stream: &mut std::net::TcpStream, ok: bool) -> Result<()> {
    let body = if ok {
        "<html><body><h1>x-search authorization received.</h1>You can close this tab.</body></html>"
    } else {
        "<html><body><h1>x-search authorization failed.</h1>You can close this tab.</body></html>"
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    Ok(())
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
        .map_err(|e| service(format!("xAI token exchange failed: {e}")))?;
    let status = response.status();
    let value: Value = response.json().await.map_err(|e| {
        service(format!(
            "failed to parse xAI token exchange response as JSON: {e}"
        ))
    })?;
    if !status.is_success() {
        service_bail!("xAI token exchange failed with {status}");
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
            "id_token": token_payload.get("id_token").cloned().unwrap_or_else(|| json!("")),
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

fn oauth_pkce_code_challenge(code_verifier: &str) -> String {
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
    match args.auth {
        AuthMode::ApiKey => resolve_api_key_credentials(args),
        AuthMode::Oauth => resolve_oauth_credentials(args, timeout, endpoints).await,
        AuthMode::Auto => {
            if std::env::var_os(&args.api_key_env).is_some() {
                resolve_api_key_credentials(args)
            } else {
                resolve_oauth_credentials(args, timeout, endpoints).await
            }
        }
    }
}

fn resolve_api_key_credentials(args: &SearchPostsArgs) -> Result<String> {
    let bearer_token = std::env::var(&args.api_key_env)
        .with_context(|| format!("{} is not set or is not valid UTF-8", args.api_key_env))?;
    if bearer_token.trim().is_empty() {
        bail!("{} is empty", args.api_key_env);
    }
    Ok(bearer_token)
}

async fn resolve_oauth_credentials(
    args: &SearchPostsArgs,
    timeout: Duration,
    endpoints: &OauthEndpoints,
) -> Result<String> {
    let auth_file = auth_file_path(&args.config)?;
    let auth_store = read_auth_store(&auth_file)?;
    let access_token = xai_access_token(&auth_store)?;

    if access_token_is_expiring(&access_token, XAI_REFRESH_SKEW_SECONDS) {
        let client = oauth_http_client(timeout)?;
        refresh_xai_oauth_tokens(&auth_file, &client, endpoints).await?;
        let refreshed_store = read_auth_store(&auth_file)?;
        xai_access_token(&refreshed_store)
    } else {
        Ok(access_token)
    }
}

async fn refresh_xai_oauth_tokens(
    auth_file: &Path,
    client: &reqwest::Client,
    endpoints: &OauthEndpoints,
) -> Result<()> {
    let _lock = acquire_auth_lock(auth_file)?;

    let mut auth_store = read_auth_store(auth_file)?;
    let access_token = xai_access_token(&auth_store)?;
    if !access_token_is_expiring(&access_token, XAI_REFRESH_SKEW_SECONDS) {
        return Ok(());
    }

    let refresh_token = xai_refresh_token(&auth_store)?;
    let token_endpoint = token_endpoint(&auth_store, client, endpoints).await?;
    validate_xai_endpoint_with(&token_endpoint, endpoints)?;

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
        .map_err(|e| service(format!("failed to refresh xAI OAuth token: {e}")))?;
    let status = response.status();
    let value: Value = response.json().await.map_err(|e| {
        service(format!(
            "failed to parse xAI token refresh response as JSON: {e}"
        ))
    })?;
    if !status.is_success() {
        service_bail!("xAI OAuth token refresh failed with {status}");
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
        .ok_or_else(|| anyhow!("xAI token refresh response was missing access_token"))?;
    tokens.insert("access_token".to_string(), json!(refreshed_access_token));
    tokens.insert(
        "refresh_token".to_string(),
        json!(value
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or(&refresh_token)),
    );
    if let Some(id_token) = value.get("id_token").and_then(Value::as_str) {
        tokens.insert("id_token".to_string(), json!(id_token));
    }
    if let Some(expires_in) = value.get("expires_in") {
        tokens.insert("expires_in".to_string(), expires_in.clone());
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
    Ok(())
}

async fn token_endpoint(
    auth_store: &Value,
    client: &reqwest::Client,
    endpoints: &OauthEndpoints,
) -> Result<String> {
    if let Some(endpoint) = auth_store
        .pointer("/discovery/token_endpoint")
        .and_then(Value::as_str)
        .filter(|endpoint| !endpoint.trim().is_empty())
    {
        return Ok(endpoint.trim().to_string());
    }

    let value = xai_oauth_discovery(client, endpoints).await?;
    let endpoint = value
        .get("token_endpoint")
        .and_then(Value::as_str)
        .filter(|endpoint| !endpoint.trim().is_empty())
        .ok_or_else(|| anyhow!("xAI OIDC discovery response was missing token_endpoint"))?;
    Ok(endpoint.trim().to_string())
}

fn auth_file_path(config: &ConfigArgs) -> Result<PathBuf> {
    let config_dir = config
        .config_dir
        .clone()
        .or_else(|| {
            std::env::var_os("X_SEARCH_CONFIG_DIR")
                .map(PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty())
        })
        .or_else(default_config_dir)
        .ok_or_else(|| {
            anyhow!(
                "could not resolve x-search config dir; set --config-dir or X_SEARCH_CONFIG_DIR"
            )
        })?;
    Ok(config_dir.join(AUTH_FILE_NAME))
}

fn default_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let xdg = PathBuf::from(xdg);
        if !xdg.as_os_str().is_empty() {
            return Some(xdg.join(DEFAULT_CONFIG_SUBDIR));
        }
    }
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join(DEFAULT_CONFIG_SUBDIR)
    })
}

fn read_auth_store(auth_file: &Path) -> Result<Value> {
    let text = fs::read_to_string(auth_file).with_context(|| {
        format!(
            "failed to read x-search auth store at {}",
            auth_file.display()
        )
    })?;
    serde_json::from_str(&text).with_context(|| {
        format!(
            "failed to parse x-search auth store at {}",
            auth_file.display()
        )
    })
}

fn write_auth_store(auth_file: &Path, auth_store: &Value) -> Result<()> {
    let payload = format!("{}\n", serde_json::to_string_pretty(auth_store)?);
    let tmp_path = auth_file.with_file_name(format!(
        "{}.tmp.{}",
        auth_file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(AUTH_FILE_NAME),
        std::process::id()
    ));
    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .with_context(|| format!("failed to create {}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp_path, auth_file).with_context(|| {
        format!(
            "failed to replace {} with {}",
            auth_file.display(),
            tmp_path.display()
        )
    })?;
    Ok(())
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
                "xAI OAuth state is missing access_token. Run `x-search auth start-oauth-login` to re-authenticate."
            )
        })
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
                "xAI OAuth state is missing refresh_token. Run `x-search auth start-oauth-login` to re-authenticate."
            )
        })
}

fn access_token_is_expiring(access_token: &str, skew_seconds: u64) -> bool {
    let Some(payload) = access_token.split('.').nth(1) else {
        return false;
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(exp) = value.get("exp").and_then(Value::as_u64) else {
        return false;
    };
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return false;
    };
    exp <= now.as_secs().saturating_add(skew_seconds)
}

#[cfg(test)]
fn validate_xai_endpoint(endpoint: &str) -> Result<()> {
    validate_xai_endpoint_with(endpoint, &OauthEndpoints::production())
}

fn validate_xai_endpoint_with(endpoint: &str, endpoints: &OauthEndpoints) -> Result<()> {
    let url = Url::parse(endpoint).with_context(|| format!("invalid xAI endpoint: {endpoint}"))?;
    if endpoints.allows_loopback_url(&url) {
        return Ok(());
    }
    if url.scheme() != "https" {
        bail!("xAI OAuth token endpoint must use https");
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "x.ai" && !host.ends_with(".x.ai") {
        bail!("xAI OAuth token endpoint host must be x.ai or a *.x.ai subdomain");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_xai_endpoint_hosts() {
        assert!(validate_xai_endpoint("https://auth.x.ai/oauth2/token").is_ok());
        assert!(validate_xai_endpoint("https://evil.example/token").is_err());
        assert!(validate_xai_endpoint("http://auth.x.ai/token").is_err());
    }

    #[test]
    fn treats_non_jwt_tokens_as_not_expiring() {
        assert!(!access_token_is_expiring(
            "opaque-token",
            XAI_REFRESH_SKEW_SECONDS
        ));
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
}
