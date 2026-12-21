use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const API_KEY: &str = "synthetic-fixture-token";
const QUERY: &str = "Summarize fixture posts";

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_x-search"));
    command
        .env_clear()
        .env("XAI_BASE_URL", "http://127.0.0.1:1")
        .args(["post", "search-posts"]);
    for key in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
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

    fn run(self, args: &[&str]) -> (Output, Value) {
        let output = cli()
            .env("XAI_API_KEY", API_KEY)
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
    preview_args.extend(["--dry-run", "--auth", "oauth", "--output", "table"]);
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
        (
            &[
                "--base-url",
                "http://example.invalid/?opaque=synthetic-fixture-token",
            ],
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

    let handles: Vec<_> = (0..21).map(|n| format!("Sample_{n:02}")).collect();
    let mut args = vec!["--query", QUERY, "--allowed-handles"];
    args.extend(handles.iter().map(String::as_str));
    let output = run(&args);
    assert_eq!(output.status.code(), Some(252));
    assert!(String::from_utf8_lossy(&output.stderr).contains("up to 20"));
}

#[test]
fn a_missing_query_does_not_consume_the_dry_run_flag() {
    let output = run(&["--query", "--dry-run"]);
    assert_eq!(output.status.code(), Some(252));
    let preview = successful_json(&run(&["--query=-literal", "--dry-run"]));
    assert_eq!(preview["input"][1]["content"], "-literal");
}

#[test]
fn reports_missing_credentials_as_a_local_error() {
    let output = run(&["--query", QUERY, "--auth", "api-key"]);
    assert_eq!(output.status.code(), Some(255));
    assert!(String::from_utf8_lossy(&output.stderr).contains("XAI_API_KEY is not set"));
}

#[test]
fn renders_annotations_in_text_and_table() {
    let fixture = json!({
        "output": [{
            "type": "message",
            "content": [{
                "type": "output_text",
                "text": "First line\n日本語",
                "annotations": [{"type":"url_citation", "url":"https://example.invalid/source"}]
            }]
        }]
    })
    .to_string();

    let mock = Mock::new("200 OK", &fixture, Duration::ZERO);
    let (output, _) = mock.run(&["--output", "text"]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "First line\n日本語\n\nCitations:\n- https://example.invalid/source\n"
    );

    let mock = Mock::new("200 OK", &fixture, Duration::ZERO);
    let (output, _) = mock.run(&["--output", "table"]);
    assert!(output.status.success());
    let rendered = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "SearchPosts",
        "First line",
        "日本語",
        "Citations",
        "https://example.invalid/source",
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
}

#[test]
fn distinguishes_bad_json_and_empty_output() {
    for (body, message) in [
        ("not JSON", "decode response as JSON"),
        ("[]", "not an object"),
        (
            r#"{"status":"failed","error":{"message":"fixture"}}"#,
            "failed response",
        ),
        (r#"{"output":[]}"#, "did not contain output text"),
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
