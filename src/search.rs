use std::collections::HashSet;

use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use url::{Host, Url};

use crate::cli::SearchPostsArgs;
use crate::error::{parameter, Result};

const MAX_HANDLES: usize = 20;

pub fn request_body(args: &SearchPostsArgs, model: &str) -> Result<Value> {
    if args.query.trim().is_empty() {
        return Err(parameter("--query must not be empty"));
    }
    if model.trim().is_empty() {
        return Err(parameter("--model must not be empty"));
    }
    if args.api_key_env.trim().is_empty() {
        return Err(parameter("--api-key-env must not be empty"));
    }

    let from = date("--from-date", args.from_date.as_deref())?;
    let to = date("--to-date", args.to_date.as_deref())?;
    if matches!((from, to), (Some(from), Some(to)) if from >= to) {
        return Err(parameter("--to-date must be later than --from-date"));
    }

    let mut tool = Map::new();
    tool.insert("type".to_string(), json!("x_search"));
    for (flag, key, handles) in [
        (
            "--allowed-handles",
            "allowed_x_handles",
            &args.allowed_handles,
        ),
        (
            "--excluded-handles",
            "excluded_x_handles",
            &args.excluded_handles,
        ),
    ] {
        if !handles.is_empty() {
            tool.insert(key.to_string(), json!(normalize_handles(flag, handles)?));
        }
    }
    if let Some(from) = &args.from_date {
        tool.insert("from_date".to_string(), json!(from));
    }
    if let Some(to) = &args.to_date {
        tool.insert("to_date".to_string(), json!(to));
    }
    if args.image_understanding {
        tool.insert("enable_image_understanding".to_string(), json!(true));
    }
    if args.video_understanding {
        tool.insert("enable_video_understanding".to_string(), json!(true));
    }

    Ok(json!({
        "model": model,
        "input": [
            { "role": "system", "content": args.system_prompt },
            { "role": "user", "content": args.query }
        ],
        "tools": [tool]
    }))
}

fn date(flag: &str, input: Option<&str>) -> Result<Option<NaiveDate>> {
    input
        .map(|value| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .filter(|date| value.len() == 10 && date.format("%Y-%m-%d").to_string() == value)
                .ok_or_else(|| {
                    parameter(format!("{flag} must be a valid date in YYYY-MM-DD format"))
                })
        })
        .transpose()
}

pub(crate) fn normalize_handles<'a>(flag: &str, handles: &'a [String]) -> Result<Vec<&'a str>> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();
    for handle in handles {
        let handle = handle.trim();
        let handle = handle.strip_prefix('@').unwrap_or(handle);
        if handle.is_empty()
            || !handle
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(parameter(format!(
                "{flag} requires handles containing only letters, digits, or underscores, with an optional leading @"
            )));
        }
        if seen.insert(handle.to_ascii_lowercase()) {
            normalized.push(handle);
        }
    }
    if normalized.len() > MAX_HANDLES {
        return Err(parameter(format!(
            "{flag} accepts up to {MAX_HANDLES} distinct handles"
        )));
    }
    Ok(normalized)
}

pub fn responses_url(base: &str) -> Result<Url> {
    let invalid = || {
        parameter(
            "the API base URL must be an https:// URL (or http:// on a loopback host) without credentials, a query, or a fragment",
        )
    };
    let mut url = Url::parse(base).map_err(|_| invalid())?;
    if !(url.scheme() == "https" || url.scheme() == "http" && is_loopback(&url))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    url.path_segments_mut()
        .map_err(|()| invalid())?
        .pop_if_empty()
        .push("responses");
    Ok(url)
}

pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

pub fn has_refusal(raw: &Value) -> bool {
    raw.get("refusal")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
        || array(raw.get("output"))
            .filter(|item| has_optional_type(item, "message"))
            .flat_map(|item| array(item.get("content")))
            .any(|chunk| chunk.get("type").and_then(Value::as_str) == Some("refusal"))
}

pub fn extract_response(raw: &Value) -> (String, Vec<String>) {
    let chunks = array(raw.get("output"))
        .filter(|item| has_optional_type(item, "message"))
        .flat_map(|item| array(item.get("content")))
        .filter(|chunk| has_optional_type(chunk, "output_text"));

    let text = nonempty_string(raw.get("output_text"))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            chunks
                .clone()
                .filter_map(|chunk| {
                    nonempty_string(chunk.get("text"))
                        .or_else(|| nonempty_string(chunk.get("output_text")))
                })
                .collect::<Vec<_>>()
                .join("\n")
        });

    let top_level = array(raw.get("citations")).filter_map(|citation| {
        citation
            .as_str()
            .or_else(|| citation.get("url").and_then(Value::as_str))
    });
    let annotations = chunks
        .flat_map(|chunk| array(chunk.get("annotations")))
        .filter(|annotation| annotation.get("type").and_then(Value::as_str) == Some("url_citation"))
        .filter_map(|annotation| annotation.get("url").and_then(Value::as_str));

    let mut seen = HashSet::new();
    let citations = top_level
        .chain(annotations)
        .map(str::trim)
        .filter(|url| !url.chars().any(|c| c.is_whitespace() || c.is_control()))
        .filter_map(|raw_url| {
            let parsed = Url::parse(raw_url).ok()?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
                return None;
            }
            let normalized = parsed.to_string();
            seen.insert(normalized.clone()).then_some(normalized)
        })
        .collect();

    (text, citations)
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn array(value: Option<&Value>) -> impl Iterator<Item = &Value> + Clone {
    value.and_then(Value::as_array).into_iter().flatten()
}

fn has_optional_type(value: &Value, expected: &str) -> bool {
    value
        .get("type")
        .is_none_or(|kind| kind.as_str() == Some(expected))
}

pub fn redact_credentials(value: Value, credential: &str) -> Value {
    if credential.is_empty() {
        return value;
    }
    match value {
        Value::String(text) => Value::String(text.replace(credential, "[REDACTED]")),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| redact_credentials(item, credential))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| {
                    (
                        key.replace(credential, "[REDACTED]"),
                        redact_credentials(item, credential),
                    )
                })
                .collect(),
        ),
        value => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_nonempty_top_level_text_but_still_collects_annotations() {
        let value = json!({
            "output_text": "Top-level answer",
            "citations": [" https://example.invalid/first ", {"url": "https://example.invalid/second"}, null, "not a URL"],
            "output": [{"type": "message", "content": [{
                "type": "output_text",
                "text": "Nested answer",
                "annotations": [
                    {"type": "url_citation", "url": "https://EXAMPLE.invalid/second"},
                    {"type": "url_citation", "url": "https://example.invalid/third"},
                    {"type": "file_citation", "url": "https://example.invalid/ignored"},
                    {"type": "url_citation", "url": "javascript:example"}
                ]
            }]}]
        });
        assert_eq!(
            extract_response(&value),
            (
                "Top-level answer".to_string(),
                vec![
                    "https://example.invalid/first".to_string(),
                    "https://example.invalid/second".to_string(),
                    "https://example.invalid/third".to_string(),
                ]
            )
        );
    }

    #[test]
    fn uses_nested_text_if_the_top_level_text_is_blank() {
        let value = json!({
            "output_text": " \n",
            "output": [
                {"type": "tool_call", "content": [{"text": "Not an answer"}]},
                {"type": "message", "content": [
                    {"type": "output_text", "text": "First paragraph"},
                    {"type": "refusal", "text": "Not an output text block"},
                    {"type": "output_text", "text": "", "output_text": "Second paragraph"}
                ]}
            ]
        });
        assert_eq!(
            extract_response(&value).0,
            "First paragraph\nSecond paragraph"
        );
    }

    #[test]
    fn api_url_retains_encoded_path_segments() {
        assert_eq!(
            responses_url("http://127.0.0.1/v%201/").unwrap().as_str(),
            "http://127.0.0.1/v%201/responses"
        );
        assert!(responses_url("http://127.0.0.1/?sensitive=value").is_err());
        assert!(responses_url("http://example:password@127.0.0.1/").is_err());
    }

    #[test]
    fn api_url_accepts_plaintext_http_on_loopback_hosts_only() {
        for accepted in [
            "https://api.x.ai/v1",
            "https://gateway.example/v1",
            "http://127.0.0.1:8080/v1",
            "http://[::1]:8080/v1",
            "http://LOCALHOST/v1",
        ] {
            assert!(responses_url(accepted).is_ok(), "{accepted}");
        }
        for rejected in [
            "http://api.x.ai/v1",
            "http://localhost.example/v1",
            "http://127.0.0.1.example/v1",
            "http://192.168.0.1/v1",
            "http://0.0.0.0/v1",
            "ftp://127.0.0.1/v1",
        ] {
            assert_eq!(
                responses_url(rejected).unwrap_err().exit_code(),
                252,
                "{rejected}"
            );
        }
    }

    #[test]
    fn redacts_credentials_in_response_keys_and_values() {
        let response = json!({"synthetic-secret": ["Bearer synthetic-secret", 21]});
        assert_eq!(
            redact_credentials(response, "synthetic-secret"),
            json!({"[REDACTED]": ["Bearer [REDACTED]", 21]})
        );
    }

    mod pbt {
        use proptest::prelude::*;

        use super::*;

        fn arb_json_with_secret(secret: String) -> impl Strategy<Value = Value> {
            let s1 = secret.clone();
            let s2 = secret.clone();
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(|n| json!(n)),
                "[a-zA-Z0-9 _:/.-]{0,20}".prop_map(Value::String),
                ("[a-zA-Z0-9 ]{0,10}", "[a-zA-Z0-9 ]{0,10}")
                    .prop_map(move |(pre, post)| Value::String(format!("{pre}{s1}{post}"))),
            ];
            leaf.prop_recursive(3, 32, 6, move |inner| {
                let key_secret = s2.clone();
                let key_strategy = prop_oneof![
                    "[a-zA-Z0-9_-]{1,12}",
                    "[a-zA-Z0-9_]{0,6}".prop_map(move |prefix| format!("{prefix}{key_secret}")),
                ];
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
                    prop::collection::btree_map(key_strategy, inner, 0..5)
                        .prop_map(|map| Value::Object(map.into_iter().collect())),
                ]
            })
        }

        proptest! {
            #[test]
            fn redacted_json_never_retains_the_secret(
                (secret, payload) in "[a-z0-9_-]{6,24}"
                    .prop_flat_map(|s| (Just(s.clone()), arb_json_with_secret(s)))
            ) {
                let redacted = redact_credentials(payload, &secret);
                let serialized = serde_json::to_string(&redacted).unwrap();
                prop_assert!(!serialized.contains(&secret), "leaked {secret} in {serialized}");
            }

            #[test]
            fn normalize_handles_deduplicates_case_insensitively_and_caps_at_twenty(
                handles in prop::collection::vec(
                    (" {0,2}", prop::bool::ANY, "[A-Za-z0-9_]{1,12}", " {0,2}")
                        .prop_map(|(lpad, at, core, rpad)| {
                            format!("{lpad}{}{core}{rpad}", if at { "@" } else { "" })
                        }),
                    1..28,
                )
            ) {
                let mut distinct = HashSet::new();
                for raw in &handles {
                    let trimmed = raw.trim();
                    let stripped = trimmed.strip_prefix('@').unwrap_or(trimmed);
                    distinct.insert(stripped.to_ascii_lowercase());
                }
                let result = normalize_handles("--allowed-handles", &handles);
                if distinct.len() > MAX_HANDLES {
                    prop_assert!(result.is_err());
                } else {
                    let out = result.unwrap();
                    prop_assert_eq!(out.len(), distinct.len());
                    prop_assert!(out.len() <= MAX_HANDLES);
                    let mut seen_lower = HashSet::new();
                    for item in out {
                        prop_assert!(!item.is_empty());
                        prop_assert!(!item.starts_with('@'));
                        prop_assert!(item.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
                        prop_assert!(seen_lower.insert(item.to_ascii_lowercase()));
                    }
                }
            }
        }
    }
}
