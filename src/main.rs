mod auth;
mod cli;
mod error;
mod grammar;
mod output;
mod search;

use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use clap::{CommandFactory, Parser};
use cli::{
    AuthCommand, Cli, Command, PostCommand, SearchPostsArgs, DEFAULT_BASE_URL, DEFAULT_MODEL,
};
use error::{classify, parameter, service};
use output::{OutputFormat, Response};
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::Value;
use url::Url;

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SearchPostsOutput {
    text: String,
    citations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<Value>,
}

fn to_value<T: Serialize>(value: &T) -> error::Result<Value> {
    serde_json::to_value(value).map_err(|error| error::other(error.to_string()))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let code = match run().await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            error.exit_code()
        }
    };
    std::process::exit(code);
}

async fn run() -> error::Result<()> {
    let mut root = Cli::command();
    root.build();
    let argv = grammar::prepare(&root, std::env::args_os().collect())?;
    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(error) => {
            let code = if error.use_stderr() { 252 } else { 0 };
            let _ = error.print();
            std::process::exit(code);
        }
    };

    let (name, response) = match cli.command {
        Command::Post(PostCommand::SearchPosts(args)) => {
            let body = search::request_body(&args, &selected_model(&args))?;
            let url = search::responses_url(&selected_base_url(&args))?;
            if args.dry_run {
                return write_output(&output::render(
                    "SearchPostsRequest",
                    Response {
                        value: body,
                        text: None,
                    },
                    OutputFormat::Json,
                )?);
            }
            if auth::uses_oauth(&args) && !auth::is_xai_https(&url) && !search::is_loopback(&url) {
                return Err(parameter(
                    "OAuth credentials are sent only to https:// on x.ai or *.x.ai (or a loopback host); use --auth api-key for other API base URLs",
                ));
            }
            let output = search_posts(&args, url, body, cli.debug)
                .await
                .map_err(classify)?;
            let text = text_response(&output);
            (
                "search-posts",
                Response {
                    value: to_value(&output)?,
                    text: Some(text),
                },
            )
        }
        Command::Auth(AuthCommand::StartOauthLogin(args)) => {
            let output = auth::start_oauth_login(&args).await.map_err(classify)?;
            (
                "start-oauth-login",
                Response {
                    value: to_value(&output)?,
                    text: None,
                },
            )
        }
        Command::Auth(AuthCommand::GetOauthStatus(args)) => {
            let output = auth::get_oauth_status(&args.config).map_err(classify)?;
            (
                "get-oauth-status",
                Response {
                    value: to_value(&output)?,
                    text: None,
                },
            )
        }
        Command::Auth(AuthCommand::DeleteOauthCredentials(args)) => {
            let output = auth::delete_oauth_credentials(&args.config).map_err(classify)?;
            (
                "delete-oauth-credentials",
                Response {
                    value: to_value(&output)?,
                    text: None,
                },
            )
        }
    };
    write_output(&output::render(
        &grammar::pascal_case(name),
        response,
        cli.output,
    )?)
}

fn write_output(value: &str) -> error::Result<()> {
    match std::io::stdout().lock().write_all(value.as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error::other(format!("failed to write output: {error}"))),
    }
}

async fn search_posts(
    args: &SearchPostsArgs,
    url: Url,
    body: Value,
    debug: bool,
) -> Result<SearchPostsOutput> {
    let timeout = Duration::from_secs(args.timeout_seconds);
    let mut bearer_tokens = vec![auth::resolve_runtime_credentials(args, timeout).await?];
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        // A POST that reached the service might already have incurred charges.
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none());
    if search::is_loopback(&url) {
        // A proxy would carry plaintext loopback requests off this machine.
        builder = builder.no_proxy();
    }
    let client = builder.build()?;

    let mut response = send_request(&client, &url, &bearer_tokens[0], &body, debug).await?;
    if response.status() == StatusCode::UNAUTHORIZED && auth::uses_oauth(args) {
        // An unauthorized request was not processed, so one resend cannot double-charge.
        if debug {
            eprintln!("debug: refreshing OAuth credentials to resend the request once");
        }
        let renewed = auth::renew_rejected_credentials(args, timeout, &bearer_tokens[0]).await?;
        response = send_request(&client, &url, &renewed, &body, debug).await?;
        bearer_tokens.push(renewed);
    }

    let status = response.status();
    if !status.is_success() {
        // Do not print server-supplied error bodies or headers; they can echo credentials.
        service_bail!("xAI API returned {status}");
    }

    let mut value: Value = response
        .json()
        .await
        .map_err(|error| search_request_error("decode response as JSON", error))?;
    if !value.is_object() {
        service_bail!("xAI API returned a JSON response that was not an object");
    }
    if value.get("error").is_some_and(|error| !error.is_null())
        || matches!(
            value.get("status").and_then(Value::as_str),
            Some("failed" | "cancelled")
        )
    {
        service_bail!("xAI API reported a failed response");
    }

    for bearer_token in &bearer_tokens {
        value = search::redact_credentials(value, bearer_token);
    }
    let (text, citations) = search::extract_response(&value);
    if text.trim().is_empty() && !args.include_response {
        if search::has_refusal(&value) {
            service_bail!(
                "xAI API returned a refusal without output text; rerun with --include-response to inspect the raw response"
            );
        }
        service_bail!(
            "response did not contain output text; rerun with --include-response to inspect the raw response"
        );
    }
    Ok(SearchPostsOutput {
        text: text.trim().to_string(),
        citations,
        response: args
            .include_response
            .then(|| grammar::pascal_case_keys(value)),
    })
}

async fn send_request(
    client: &reqwest::Client,
    url: &Url,
    bearer_token: &str,
    body: &Value,
    debug: bool,
) -> Result<reqwest::Response> {
    if debug {
        eprintln!("debug: sending Responses API request");
    }
    let response = client
        .post(url.clone())
        .bearer_auth(bearer_token)
        .json(body)
        .send()
        .await
        .map_err(|error| search_request_error("send request", error))?;
    if debug {
        eprintln!("debug: Responses API returned {}", response.status());
    }
    Ok(response)
}

fn search_request_error(action: &str, error: reqwest::Error) -> anyhow::Error {
    if error.is_timeout() {
        service("xAI request timed out; adjust --timeout-seconds if needed")
    } else {
        service(format!(
            "failed to {action} for xAI: {}",
            error.without_url()
        ))
    }
}

fn selected_model(args: &SearchPostsArgs) -> String {
    args.model
        .as_deref()
        .map(|value| value.trim().to_string())
        .or_else(|| {
            std::env::var("X_SEARCH_MODEL")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

fn selected_base_url(args: &SearchPostsArgs) -> String {
    args.base_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('/').to_string())
        .or_else(|| {
            std::env::var("XAI_BASE_URL")
                .ok()
                .map(|value| value.trim().trim_end_matches('/').to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
}

fn text_response(output: &SearchPostsOutput) -> String {
    let sanitized_text = output::sanitize_text(&output.text);
    let mut text = String::new();
    if !sanitized_text.is_empty() || (output.citations.is_empty() && output.response.is_none()) {
        text.push_str(&format!("{sanitized_text}\n"));
    }
    if !output.citations.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("Citations:\n");
        for citation in &output.citations {
            text.push_str(&format!("- {citation}\n"));
        }
    }
    if let Some(response) = &output.response {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("Response:\n");
        let rendered = serde_json::to_string_pretty(response).unwrap_or_default();
        text.push_str(&output::sanitize_text(&rendered));
        text.push('\n');
    }
    text
}
