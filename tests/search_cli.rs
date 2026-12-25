use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

const API_KEY: &str = "synthetic-fixture-token";
const QUERY: &str = "Summarize fixture posts";

fn bin_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_x-search"));
    command
        .env_clear()
        .env("XAI_BASE_URL", "http://127.0.0.1:1");
    for key in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    command
}

fn cli() -> Command {
    let mut command = bin_command();
    command.args(["post", "search-posts"]);
    command
}

fn run(args: &[&str]) -> Output {
    cli().args(args).output().unwrap()
}

fn successful_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_table_blocks_closed_and_aligned(rendered: &str) {
    let lines: Vec<&str> = rendered.lines().collect();
    assert!(!lines.is_empty(), "empty table output");
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    for line in lines {
        if !line.is_empty() && line.bytes().all(|b| b == b'-') {
            blocks.push(vec![line]);
        } else {
            blocks
                .last_mut()
                .expect("table must begin with a top border")
                .push(line);
        }
    }
    for block in blocks {
        assert!(block.len() >= 3, "incomplete table block: {block:?}");
        let width = block[0].width();
        for line in &block {
            assert_eq!(line.width(), width, "misaligned table:\n{rendered}");
        }
        let bottom = *block.last().unwrap();
        assert!(
            bottom.starts_with('+')
                && bottom.ends_with('+')
                && bottom.bytes().all(|b| b == b'+' || b == b'-'),
            "unclosed bottom border: {bottom}\n{rendered}"
        );
    }
}

struct Mock {
    base_url: String,
    request: JoinHandle<(String, Value)>,
}

impl Mock {
    fn new(status: &str, body: &str, delay: Duration) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let request = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture did not receive a request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            let mut length = None;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("Content-Length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                headers.push_str(&line);
            }
            let mut body = vec![0; length.expect("POST should send Content-Length")];
            reader.read_exact(&mut body).unwrap();
            thread::sleep(delay);
            let result = stream.write_all(reply.as_bytes());
            if delay.is_zero() {
                result.unwrap();
            }
            (headers, serde_json::from_slice(&body).unwrap())
        });
        Self { base_url, request }
    }

    fn run_with_key(self, api_key_env_value: &str, args: &[&str]) -> (Output, Value) {
        let output = cli()
            .env("XAI_API_KEY", api_key_env_value)
            .args([
                "--base-url",
                &self.base_url,
                "--query",
                QUERY,
                "--auth",
                "api-key",
            ])
            .args(args)
            .output()
            .unwrap();
        let (headers, body) = self.request.join().unwrap();
        assert!(headers.starts_with("POST /v1/responses HTTP/1.1\r\n"));
        assert!(headers
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {API_KEY}\r\n")));
        (output, body)
    }

    fn run(self, args: &[&str]) -> (Output, Value) {
        self.run_with_key(API_KEY, args)
    }
}

#[test]
fn dry_run_previews_the_wire_json_without_credentials() {
    let options = [
        "--query",
        QUERY,
        "--model",
        "fixture-model",
        "--allowed-handles",
        "@Sample_01",
        "sample_01",
        "Sample_02",
        "--from-date",
        "2024-02-29",
        "--to-date",
        "2024-03-01",
        "--image-understanding",
        "--no-image-understanding",
        "--video-understanding",
    ];
    let mut preview_args = options.to_vec();
    preview_args.extend([
        "--no-dry-run",
        "--dry-run",
        "--auth",
        "oauth",
        "--output",
        "table",
    ]);
    let preview = successful_json(&run(&preview_args));

    assert_eq!(preview["model"], "fixture-model");
    assert_eq!(preview["input"][1]["content"], QUERY);
    assert_eq!(
        preview["tools"],
        json!([{
            "type": "x_search",
            "allowed_x_handles": ["Sample_01", "Sample_02"],
            "from_date": "2024-02-29",
            "to_date": "2024-03-01",
            "enable_video_understanding": true
        }])
    );

    let mock = Mock::new(
        "200 OK",
        r#"{"output_text":"Fixture answer"}"#,
        Duration::ZERO,
    );
    let (output, body) = mock.run(&options[2..]);
    assert_eq!(
        successful_json(&output),
        json!({"Text":"Fixture answer", "Citations":[]})
    );
    assert_eq!(preview, body);
}

#[test]
fn rejects_bad_input_before_looking_for_credentials() {
    let cases: &[(&[&str], &str)] = &[
        (&["--query", " "], "--query"),
        (&["--model", ""], "--model"),
        (&["--model", "   "], "--model"),
        (&["--api-key-env", ""], "--api-key-env"),
        (&["--api-key-env", "   "], "--api-key-env"),
        (&["--config-dir", ""], "--config-dir"),
        (&["--from-date", "2025-02-29"], "valid date"),
        (&["--from-date", "2025-1-01"], "YYYY-MM-DD"),
        (
            &["--from-date", "2025-04-02", "--to-date", "2025-04-01"],
            "later than",
        ),
        (
            &["--from-date", "2025-04-01", "--to-date", "2025-04-01"],
            "later than",
        ),
        (&["--allowed-handles", "@"], "--allowed-handles"),
        (&["--excluded-handles", "bad,handle"], "--excluded-handles"),
        (
            &[
                "--excluded-handles",
                "Sample_01",
                "--allowed-handles",
                "Sample_02",
            ],
            "cannot be used with",
        ),
        (&["--timeout-seconds", "0"], "--timeout-seconds"),
        (&["--timeout-seconds", "86401"], "--timeout-seconds"),
        (
            &[
                "--base-url",
                "http://example.invalid/?opaque=synthetic-fixture-token",
            ],
            "API base URL",
        ),
        (
            &["--dry-run", "--base-url", "http://api.x.ai/v1"],
            "loopback host",
        ),
        (
            &["--dry-run", "--base-url", "not-a-valid-url"],
            "API base URL",
        ),
    ];
    for (options, message) in cases {
        let mut args = vec!["--auth", "api-key"];
        if !options.contains(&"--query") {
            args.extend(["--query", QUERY]);
        }
        args.extend(*options);
        let output = run(&args);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(252), "{options:?}: {stderr}");
        assert!(stderr.contains(message), "{options:?}: {stderr}");
        assert!(!stderr.contains(API_KEY), "{options:?}: {stderr}");
        assert!(output.stdout.is_empty());
    }

    for bad_timeout in ["0", "86401"] {
        let output = bin_command()
            .args([
                "auth",
                "start-oauth-login",
                "--timeout-seconds",
                bad_timeout,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(252), "{bad_timeout}");
    }

    let handles: Vec<_> = (0..21).map(|n| format!("Sample_{n:02}")).collect();
    let mut args = vec!["--query", QUERY, "--allowed-handles"];
    args.extend(handles.iter().map(String::as_str));
    let output = run(&args);
    assert_eq!(output.status.code(), Some(252));
    assert!(String::from_utf8_lossy(&output.stderr).contains("up to 20"));
}

#[test]
fn supports_paramfiles_piped_stdin_double_dash_and_help_levels() {
    let dir = tempfile::tempdir().unwrap();
    let dash_query = dir.path().join("dash.txt");
    fs::write(&dash_query, "--no-dry-run").unwrap();
    let preview = successful_json(&run(&[
        "--query",
        &format!("file://{}", dash_query.display()),
        "--dry-run",
    ]));
    assert_eq!(preview["input"][1]["content"], "--no-dry-run");

    // Piped stdin via file:///dev/stdin without opening /dev/stdin by path
    let mut child = cli()
        .args(["--query", "file:///dev/stdin", "--dry-run"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"-piped-query-text")
        .unwrap();
    let piped_out = child.wait_with_output().unwrap();
    let piped_json = successful_json(&piped_out);
    assert_eq!(piped_json["input"][1]["content"], "-piped-query-text");

    // Missing paramfile returns exit 252
    let missing = run(&["--query", "file:///nonexistent/paramfile.txt", "--dry-run"]);
    assert_eq!(missing.status.code(), Some(252));

    // Arguments after `--` do not trigger file:// expansion or help rewriting
    let after_sep = run(&[
        "--query",
        QUERY,
        "--dry-run",
        "--",
        "file:///nonexistent/ignored.txt",
        "help",
    ]);
    assert_eq!(after_sep.status.code(), Some(252));
    assert!(
        !String::from_utf8_lossy(&after_sep.stderr).contains("Unable to load paramfile"),
        "{}",
        String::from_utf8_lossy(&after_sep.stderr)
    );

    // Every hierarchy level supports `help`
    for help_args in [
        &["help"][..],
        &["post", "help"][..],
        &["auth", "help"][..],
        &["post", "search-posts", "help"][..],
        &["auth", "start-oauth-login", "help"][..],
        &["auth", "get-oauth-status", "help"][..],
        &["auth", "delete-oauth-credentials", "help"][..],
    ] {
        let out = bin_command().args(help_args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{help_args:?}");
        assert!(!out.stdout.is_empty(), "{help_args:?}");
    }

    // Invalid flag mixed with trailing `help` must fail with exit 252
    for bad_help in [
        &["post", "search-posts", "--bogus", "help"][..],
        &["auth", "start-oauth-login", "--bogus", "help"][..],
        &["post", "search-posts", "help", "extra"][..],
    ] {
        let out = bin_command().args(bad_help).output().unwrap();
        assert_eq!(out.status.code(), Some(252), "{bad_help:?}");
    }
}

#[test]
fn no_paramfile_sends_file_uris_literally() {
    let uri = "file:///nonexistent/paramfile.txt";
    let preview = successful_json(&run(&["--query", uri, "--no-paramfile", "--dry-run"]));
    assert_eq!(preview["input"][1]["content"], uri);

    let global = bin_command()
        .args(["--no-paramfile", "post", "search-posts", "--dry-run"])
        .arg(format!("--system-prompt={uri}"))
        .args(["--query", QUERY])
        .output()
        .unwrap();
    assert_eq!(successful_json(&global)["input"][0]["content"], uri);

    let reenabled = run(&["--no-paramfile", "--query", uri, "--paramfile", "--dry-run"]);
    assert_eq!(reenabled.status.code(), Some(252));

    let model = successful_json(&run(&["--query", QUERY, "--model", uri, "--dry-run"]));
    assert_eq!(model["model"], uri);
}

#[test]
fn selects_the_model_from_the_flag_then_the_environment_then_the_default() {
    for (environment, flag, expected) in [
        (None, None, "grok-4.3"),
        (Some("  "), None, "grok-4.3"),
        (Some(" env-model "), None, "env-model"),
        (Some("env-model"), Some("flag-model"), "flag-model"),
        (Some("env-model"), Some(" flag-model "), "flag-model"),
    ] {
        let mut command = cli();
        command.args(["--query", QUERY, "--dry-run"]);
        if let Some(value) = environment {
            command.env("X_SEARCH_MODEL", value);
        }
        if let Some(value) = flag {
            command.args(["--model", value]);
        }
        let preview = successful_json(&command.output().unwrap());
        assert_eq!(preview["model"], expected);
    }

    let blank = cli()
        .env("X_SEARCH_MODEL", "env-model")
        .args(["--query", QUERY, "--dry-run", "--model", "  "])
        .output()
        .unwrap();
    assert_eq!(blank.status.code(), Some(252));
}

#[test]
fn a_missing_query_does_not_consume_the_dry_run_flag() {
    let output = run(&["--query", "--dry-run"]);
    assert_eq!(output.status.code(), Some(252));
    let preview = successful_json(&run(&["--query=-literal", "--dry-run"]));
    assert_eq!(preview["input"][1]["content"], "-literal");

    // --dry-run followed by --no-dry-run turns dry-run off, requiring credentials
    let disabled = run(&[
        "--query",
        QUERY,
        "--auth",
        "api-key",
        "--dry-run",
        "--no-dry-run",
    ]);
    assert_eq!(disabled.status.code(), Some(255));
}

#[test]
fn reports_missing_or_malformed_api_key_credentials_as_local_errors() {
    let output = run(&["--query", QUERY, "--auth", "api-key"]);
    assert_eq!(output.status.code(), Some(255));
    assert!(String::from_utf8_lossy(&output.stderr).contains("XAI_API_KEY is not set"));

    let multiline_key = cli()
        .env("XAI_API_KEY", "part1\npart2")
        .args(["--query", QUERY, "--auth", "api-key"])
        .output()
        .unwrap();
    assert_eq!(multiline_key.status.code(), Some(255));
    let stderr = String::from_utf8_lossy(&multiline_key.stderr);
    assert!(stderr.contains("control characters"), "{stderr}");
    assert!(!stderr.contains("part1"), "{stderr}");
}

#[test]
fn trims_outer_whitespace_from_api_key_and_still_redacts_echoes() {
    let body = json!({"output_text": format!("Echoed {API_KEY}")});
    let mock = Mock::new("200 OK", &body.to_string(), Duration::ZERO);
    let (output, _) = mock.run_with_key(&format!("  {API_KEY}\r\n"), &["--include-response"]);
    let value = successful_json(&output);
    assert_eq!(value["Text"], "Echoed [REDACTED]");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(API_KEY));
}

#[test]
fn renders_annotations_sanitizes_control_chars_and_closes_table_borders() {
    let fixture = json!({
        "output": [{
            "type": "message",
            "content": [{
                "type": "output_text",
                "text": "First line\r\n\u{1b}[31m日本語",
                "annotations": [
                    {"type":"url_citation", "url":"https://EXAMPLE.invalid/source"},
                    {"type":"url_citation", "url":"https://example.invalid/source"}
                ]
            }]
        }],
        "metadata": {}
    })
    .to_string();

    let mock = Mock::new("200 OK", &fixture, Duration::ZERO);
    let (output, _) = mock.run(&["--output", "text"]);
    assert!(output.status.success());
    let text_stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!text_stdout.contains('\x1b'), "{text_stdout:?}");
    assert!(!text_stdout.contains('\r'), "{text_stdout:?}");
    assert_eq!(
        text_stdout,
        "First line\n[31m日本語\n\nCitations:\n- https://example.invalid/source\n"
    );

    let mock = Mock::new("200 OK", &fixture, Duration::ZERO);
    let (output, _) = mock.run(&["--output", "table", "--include-response"]);
    assert!(output.status.success());
    let rendered = String::from_utf8(output.stdout).unwrap();
    assert!(!rendered.contains('\x1b'), "{rendered:?}");
    assert!(!rendered.contains('\r'), "{rendered:?}");
    assert_table_blocks_closed_and_aligned(&rendered);
    for expected in [
        "SearchPosts",
        "First line",
        "日本語",
        "Citations",
        "https://example.invalid/source",
        "Metadata",
    ] {
        assert!(rendered.contains(expected), "{rendered}");
    }
}

#[test]
fn redacts_the_bearer_even_when_the_server_echoes_it() {
    let body = json!({"output_text": format!("Echoed {API_KEY}"), "usage":{"input_tokens":2}});
    let mock = Mock::new("200 OK", &body.to_string(), Duration::ZERO);
    let (output, _) = mock.run(&["--include-response", "--debug"]);
    let value = successful_json(&output);
    assert_eq!(value["Text"], "Echoed [REDACTED]");
    assert_eq!(value["Response"]["OutputText"], "Echoed [REDACTED]");
    assert_eq!(value["Response"]["Usage"]["InputTokens"], 2);
    for raw in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(raw);
        assert!(!text.contains(API_KEY));
        assert!(!text.contains(QUERY));
    }
}

#[test]
fn retains_http_status_without_exposing_the_error_body() {
    let mock = Mock::new(
        "502 Bad Gateway",
        &format!("Not JSON: {API_KEY}"),
        Duration::ZERO,
    );
    let (output, _) = mock.run(&["--debug"]);
    assert_eq!(output.status.code(), Some(254));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("502 Bad Gateway"), "{stderr}");
    assert!(!stderr.contains(API_KEY), "{stderr}");
    assert!(!stderr.contains(QUERY), "{stderr}");
    assert!(!stderr.contains("127.0.0.1"), "{stderr}");

    let mock = Mock::new(
        "429 Too Many Requests",
        r#"{"error":{"code":"fixture-code","message":"fixture-message"}}"#,
        Duration::ZERO,
    );
    let (output, _) = mock.run(&["--debug"]);
    assert_eq!(output.status.code(), Some(254));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("429 Too Many Requests"), "{stderr}");
    assert!(!stderr.contains("fixture-"), "{stderr}");
}

#[test]
fn distinguishes_bad_json_refusal_and_empty_output() {
    for (body, message) in [
        ("not JSON", "decode response as JSON"),
        ("[]", "not an object"),
        (
            r#"{"status":"failed","error":{"message":"fixture"}}"#,
            "failed response",
        ),
        (r#"{"output":[]}"#, "did not contain output text"),
        (
            r#"{"output":[{"type":"message","content":[{"type":"refusal","refusal":"policy"}]}]}"#,
            "refusal",
        ),
    ] {
        let mock = Mock::new("200 OK", body, Duration::ZERO);
        let (output, _) = mock.run(&[]);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(254), "{body}: {stderr}");
        assert!(stderr.contains(message), "{body}: {stderr}");
    }

    let mock = Mock::new("200 OK", r#"{"output":[]}"#, Duration::ZERO);
    let (output, _) = mock.run(&["--include-response"]);
    assert_eq!(
        successful_json(&output),
        json!({"Text":"", "Citations":[], "Response":{"Output":[]}})
    );

    let mock = Mock::new("200 OK", r#"{"output":[]}"#, Duration::ZERO);
    let (text_output, _) = mock.run(&["--output", "text", "--include-response"]);
    assert!(text_output.status.success());
    let text_stdout = String::from_utf8(text_output.stdout).unwrap();
    assert!(text_stdout.contains("Response:"), "{text_stdout}");
    assert!(text_stdout.contains("\"Output\": []"), "{text_stdout}");
}

#[test]
fn reports_a_timeout_as_a_target_failure() {
    let mock = Mock::new("200 OK", "{}", Duration::from_millis(1250));
    let (output, _) = mock.run(&["--timeout-seconds", "1"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(254), "{stderr}");
    assert!(
        stderr.contains("timed out") && stderr.contains("--timeout-seconds"),
        "{stderr}"
    );
}
