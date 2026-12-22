use clap::ValueEnum;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use crate::error::{other, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Text,
    Table,
}

pub struct Response {
    pub value: Value,
    pub text: Option<String>,
}

pub fn sanitize_text(input: &str) -> String {
    input
        .chars()
        .filter(|&ch| ch == '\n' || ch == '\t' || !ch.is_control())
        .collect()
}

fn sanitize_single_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\t' => out.push_str("    "),
            '\n' => out.push(' '),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

pub fn render(title: &str, response: Response, format: OutputFormat) -> Result<String> {
    let value = response.value;
    Ok(match format {
        OutputFormat::Json => {
            let mut out =
                serde_json::to_string_pretty(&value).map_err(|error| other(error.to_string()))?;
            out.push('\n');
            out
        }
        OutputFormat::Text => match response.text {
            Some(text) => sanitize_text(&text),
            None => {
                let mut out = String::new();
                text(&value, None, &mut out);
                out
            }
        },
        OutputFormat::Table => {
            let mut out = String::new();
            table(title, &value, &mut out);
            out
        }
    })
}

fn scalar(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(string) => sanitize_text(string),
        other => other.to_string(),
    }
}

fn is_scalar(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn line(label: Option<&str>, values: Vec<String>, out: &mut String) {
    let mut fields = Vec::new();
    if let Some(label) = label {
        fields.push(sanitize_single_line(&label.to_uppercase()));
    }
    fields.extend(values);
    out.push_str(&fields.join("\t"));
    out.push('\n');
}

fn text(value: &Value, label: Option<&str>, out: &mut String) {
    match value {
        Value::Object(map) => {
            let scalars: Vec<String> = map
                .values()
                .filter(|value| is_scalar(value))
                .map(scalar)
                .collect();
            if !scalars.is_empty() {
                line(label, scalars, out);
            }
            for (key, value) in map.iter().filter(|(_, value)| !is_scalar(value)) {
                text(value, Some(key), out);
            }
        }
        Value::Array(items) if items.iter().all(is_scalar) => {
            if !items.is_empty() {
                line(label, items.iter().map(scalar).collect(), out);
            }
        }
        Value::Array(items) => {
            for item in items {
                text(item, label, out);
            }
        }
        value => line(label, vec![scalar(value)], out),
    }
}

fn cell_lines(value: &Value) -> Vec<String> {
    let rendered = match value {
        Value::Array(items) => items.iter().map(scalar).collect::<Vec<_>>().join("\n"),
        value => scalar(value),
    };
    let rendered = sanitize_text(&rendered).replace('\t', "    ");
    if rendered.is_empty() {
        return vec![String::new()];
    }
    let lines: Vec<String> = rendered.lines().map(str::to_string).collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

fn pad(value: &str, width: usize) -> String {
    format!("{value}{}", " ".repeat(width.saturating_sub(value.width())))
}

pub(crate) fn table(title: &str, value: &Value, out: &mut String) {
    let clean_title = sanitize_single_line(title);
    match value {
        Value::Object(map) => {
            let rows: Vec<(String, Vec<String>)> = map
                .iter()
                .filter(|(_, value)| {
                    is_scalar(value)
                        || matches!(value, Value::Array(items) if items.iter().all(is_scalar))
                })
                .map(|(key, value)| (sanitize_single_line(key), cell_lines(value)))
                .collect();
            let key_width = rows.iter().map(|(key, _)| key.width()).max().unwrap_or(0);
            let value_width = rows
                .iter()
                .flat_map(|(_, lines)| lines.iter().map(|line| line.width()))
                .max()
                .unwrap_or(0);
            let inner = (key_width + value_width + 5).max(clean_title.width() + 2);
            let value_width = inner - key_width - 5;
            out.push_str(&format!("{}\n", "-".repeat(inner + 2)));
            let left = (inner - clean_title.width()) / 2;
            out.push_str(&format!(
                "|{}{}{}|\n",
                " ".repeat(left),
                clean_title,
                " ".repeat(inner - clean_title.width() - left)
            ));
            let border = format!(
                "+{}+{}+\n",
                "-".repeat(key_width + 2),
                "-".repeat(value_width + 2)
            );
            if !rows.is_empty() {
                out.push_str(&border);
                for (key, lines) in &rows {
                    for (index, line) in lines.iter().enumerate() {
                        let key = if index == 0 { key.as_str() } else { "" };
                        out.push_str(&format!(
                            "| {} | {} |\n",
                            pad(key, key_width),
                            pad(line, value_width)
                        ));
                    }
                }
                out.push_str(&border);
            } else {
                out.push_str(&format!("+{}+\n", "-".repeat(inner)));
            }
            for (key, value) in map.iter().filter(|(_, value)| match value {
                Value::Object(_) => true,
                Value::Array(items) => !items.iter().all(is_scalar),
                _ => false,
            }) {
                table(key, value, out);
            }
        }
        Value::Array(items) if !items.iter().all(is_scalar) => {
            for item in items {
                table(&clean_title, item, out);
            }
        }
        value => {
            let lines = cell_lines(value);
            let width = lines
                .iter()
                .map(|line| line.width())
                .max()
                .unwrap_or(0)
                .max(clean_title.width());
            out.push_str(&format!("{}\n", "-".repeat(width + 4)));
            out.push_str(&format!("| {} |\n", pad(&clean_title, width)));
            out.push_str(&format!("+{}+\n", "-".repeat(width + 2)));
            for line in lines {
                out.push_str(&format!("| {} |\n", pad(&line, width)));
            }
            out.push_str(&format!("+{}+\n", "-".repeat(width + 2)));
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn assert_closed_uniform_tables(rendered: &str) {
        assert!(
            !rendered.chars().any(char::is_control)
                || rendered
                    .chars()
                    .filter(|c| c.is_control())
                    .all(|c| c == '\n'),
            "table output contained non-newline control characters: {rendered:?}"
        );
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(!lines.is_empty(), "expected at least one rendered line");

        let mut blocks: Vec<Vec<&str>> = Vec::new();
        for line in lines {
            if !line.is_empty() && line.bytes().all(|b| b == b'-') {
                blocks.push(vec![line]);
            } else {
                blocks
                    .last_mut()
                    .expect("table output must begin with a top border")
                    .push(line);
            }
        }

        for block in blocks {
            assert!(
                block.len() >= 3,
                "each table block needs top, title, and bottom: {block:?}"
            );
            let expected_width = block[0].width();
            for line in &block {
                assert_eq!(
                    line.width(),
                    expected_width,
                    "misaligned block:\n{rendered}"
                );
            }
            let bottom = *block.last().unwrap();
            assert!(
                bottom.starts_with('+')
                    && bottom.ends_with('+')
                    && bottom.bytes().all(|b| b == b'+' || b == b'-'),
                "unclosed bottom border: {bottom:?}\n{rendered}"
            );
        }
    }

    fn arb_text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                any::<char>(),
                Just('\x1b'),
                Just('\r'),
                Just('\n'),
                Just('\t'),
                Just('日'),
                Just('本'),
                Just('🦀'),
            ],
            0..24,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    fn arb_json() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(|n| json!(n)),
            arb_text().prop_map(Value::String),
        ];
        leaf.prop_recursive(3, 32, 6, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
                prop::collection::btree_map(arb_text(), inner, 0..5)
                    .prop_map(|map| { Value::Object(map.into_iter().collect()) }),
            ]
        })
    }

    #[test]
    fn text_puts_scalars_on_one_line_and_lists_under_their_key() {
        let value = json!({
            "Model": "grok-4.3",
            "OauthConfigured": false,
            "Usage": [{"InputTokens": 12, "OutputTokens": 3}],
            "Citations": ["https://x.com/xai/status/1", "https://x.com/xai/status/2"],
        });
        let mut out = String::new();
        text(&value, None, &mut out);
        assert_eq!(
            out,
            "grok-4.3\tFalse\nUSAGE\t12\t3\nCITATIONS\thttps://x.com/xai/status/1\thttps://x.com/xai/status/2\n"
        );
    }

    #[test]
    fn table_aligns_wide_characters_and_closes_empty_objects() {
        let mut out = String::new();
        table(
            "SearchPosts",
            &json!({"Text": "本文\r\n\x1b[31mab", "Empty": {}}),
            &mut out,
        );
        assert_closed_uniform_tables(&out);
        assert!(!out.contains('\x1b'));
        assert!(!out.contains('\r'));
    }

    proptest! {
        #[test]
        fn table_blocks_keep_uniform_width_and_closed_borders(
            title in arb_text(),
            value in arb_json(),
        ) {
            let mut out = String::new();
            table(&title, &value, &mut out);
            assert_closed_uniform_tables(&out);
        }
    }
}
