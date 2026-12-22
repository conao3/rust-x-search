use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};

use clap::{builder::ValueRange, Arg, Command};
use serde_json::Value;

use crate::error::{parameter, Result};

pub fn pascal_case(input: &str) -> String {
    input
        .split(['_', '-'])
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        })
        .collect()
}

pub fn pascal_case_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (pascal_case(&key), pascal_case_keys(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(pascal_case_keys).collect()),
        value => value,
    }
}

fn load_paramfile(
    uri: &str,
    path: &str,
    stdin: &mut impl Read,
    stdin_used: &mut bool,
) -> Result<String> {
    if path == "/dev/stdin" {
        if *stdin_used {
            return Err(parameter(
                "Error parsing parameter: file:///dev/stdin cannot be read more than once",
            ));
        }
        *stdin_used = true;
        let mut content = String::new();
        stdin.read_to_string(&mut content).map_err(|error| {
            parameter(format!(
                "Error parsing parameter: Unable to load paramfile {uri}: {error}"
            ))
        })?;
        return Ok(content);
    }
    fs::read_to_string(path).map_err(|error| {
        parameter(format!(
            "Error parsing parameter: Unable to load paramfile {uri}: {error}"
        ))
    })
}

fn find_long<'a>(command: &'a Command, root: &'a Command, name: &str) -> Option<&'a Arg> {
    command
        .get_arguments()
        .find(|arg| arg.get_long() == Some(name))
        .or_else(|| {
            root.get_arguments()
                .find(|arg| arg.is_global_set() && arg.get_long() == Some(name))
        })
}

fn value_range(arg: &Arg) -> ValueRange {
    arg.get_num_args().unwrap_or_else(|| {
        if arg.get_action().takes_values() {
            ValueRange::SINGLE
        } else {
            ValueRange::EMPTY
        }
    })
}

fn into_utf8(token: OsString) -> Result<String> {
    token
        .into_string()
        .map_err(|token| parameter(format!("argument is not UTF-8: {token:?}")))
}

/// Expands `file://` values before `--` and rewrites a trailing `help` on a leaf operation into `--help`.
pub fn prepare(root: &Command, raw: Vec<OsString>) -> Result<Vec<OsString>> {
    let stdin = io::stdin();
    let mut handle = stdin.lock();
    prepare_with_stdin(root, raw, &mut handle)
}

pub(crate) fn prepare_with_stdin(
    root: &Command,
    raw: Vec<OsString>,
    stdin: &mut impl Read,
) -> Result<Vec<OsString>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(raw.len());
    out.push(raw[0].clone());

    let mut command = root;
    let mut path = Vec::new();
    let mut saw_unknown = false;
    let mut stdin_used = false;
    let mut index = 1;

    while index < raw.len() {
        if raw[index] == "--" {
            out.push(OsString::from("--"));
            out.extend_from_slice(&raw[index + 1..]);
            break;
        }

        let token = into_utf8(raw[index].clone())?;

        if let Some((flag, inline_value)) =
            token.split_once('=').filter(|(f, _)| f.starts_with("--"))
        {
            let name = &flag[2..];
            if find_long(command, root, name).is_none() && !matches!(name, "help" | "version") {
                saw_unknown = true;
            }
            if let Some(file_path) = inline_value.strip_prefix("file://") {
                let content = load_paramfile(inline_value, file_path, stdin, &mut stdin_used)?;
                out.push(OsString::from(format!("{flag}={content}")));
            } else {
                out.push(OsString::from(token));
            }
            index += 1;
            continue;
        }

        if let Some(name) = token.strip_prefix("--") {
            if let Some(arg) = find_long(command, root, name) {
                let range = value_range(arg);
                if range.takes_values() && range.max_values() == 1 {
                    if index + 1 < raw.len() && raw[index + 1] != "--" {
                        let next_token = into_utf8(raw[index + 1].clone())?;
                        if let Some(file_path) = next_token.strip_prefix("file://") {
                            let content =
                                load_paramfile(&next_token, file_path, stdin, &mut stdin_used)?;
                            out.push(OsString::from(format!("--{name}={content}")));
                            index += 2;
                            continue;
                        }
                        if !next_token.starts_with('-')
                            && (range.min_values() > 0
                                || arg
                                    .get_possible_values()
                                    .iter()
                                    .any(|value| value.matches(&next_token, false)))
                        {
                            out.push(OsString::from(token));
                            out.push(OsString::from(next_token));
                            index += 2;
                            continue;
                        }
                    }
                    out.push(OsString::from(token));
                    index += 1;
                    continue;
                }

                if range.takes_values() {
                    let flag_pos = out.len();
                    out.push(OsString::from(&token));
                    let mut taken = 0;
                    while index + 1 < raw.len()
                        && taken < range.max_values()
                        && raw[index + 1] != "--"
                    {
                        let next_token = into_utf8(raw[index + 1].clone())?;
                        if next_token.starts_with('-') {
                            break;
                        }
                        if !(range.min_values() > 0
                            || arg
                                .get_possible_values()
                                .iter()
                                .any(|value| value.matches(&next_token, false)))
                        {
                            break;
                        }
                        index += 1;
                        taken += 1;
                        if let Some(file_path) = next_token.strip_prefix("file://") {
                            let content =
                                load_paramfile(&next_token, file_path, stdin, &mut stdin_used)?;
                            let next_is_boundary = index + 1 >= raw.len()
                                || raw[index + 1] == "--"
                                || raw[index + 1].to_string_lossy().starts_with('-');
                            if taken == 1 && content.starts_with('-') && next_is_boundary {
                                out[flag_pos] = OsString::from(format!("--{name}={content}"));
                            } else {
                                out.push(OsString::from(content));
                            }
                        } else {
                            out.push(OsString::from(next_token));
                        }
                    }
                    index += 1;
                    continue;
                }

                out.push(OsString::from(token));
                index += 1;
                continue;
            }

            if !matches!(name, "help" | "version") {
                saw_unknown = true;
            }
            out.push(OsString::from(token));
            index += 1;
            continue;
        }

        if token.starts_with('-') {
            if !matches!(token.as_str(), "-h" | "-V") {
                saw_unknown = true;
            }
            out.push(OsString::from(token));
            index += 1;
            continue;
        }

        if let Some(file_path) = token.strip_prefix("file://") {
            let content = load_paramfile(&token, file_path, stdin, &mut stdin_used)?;
            saw_unknown = true;
            out.push(OsString::from(content));
            index += 1;
            continue;
        }

        if let Some(subcommand) = command.find_subcommand(&token) {
            command = subcommand;
            path.push(token.clone());
            out.push(OsString::from(token));
            index += 1;
            continue;
        }

        if !saw_unknown
            && token == "help"
            && !command.has_subcommands()
            && !path.is_empty()
            && index + 1 == raw.len()
        {
            out.push(OsString::from("--help"));
            index += 1;
            continue;
        }

        saw_unknown = true;
        out.push(OsString::from(token));
        index += 1;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use clap::CommandFactory;
    use serde_json::json;

    use super::*;
    use crate::cli::Cli;

    fn root_command() -> Command {
        let mut root = Cli::command();
        root.build();
        root
    }

    #[test]
    fn pascal_case_joins_kebab_words() {
        assert_eq!(pascal_case("search-posts"), "SearchPosts");
        assert_eq!(pascal_case("start-oauth-login"), "StartOauthLogin");
    }

    #[test]
    fn converts_response_keys_to_pascal_case() {
        assert_eq!(
            pascal_case_keys(json!({ "output_text": "a", "usage": { "input_tokens": 1 } })),
            json!({ "OutputText": "a", "Usage": { "InputTokens": 1 } })
        );
    }

    #[test]
    fn ignores_argv0_for_file_expansion_and_utf8_validation() {
        let root = root_command();
        #[cfg(unix)]
        let argv0 = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![b'f', b'i', b'l', b'e', b':', b'/', b'/', 0xff])
        };
        #[cfg(not(unix))]
        let argv0 = OsString::from("file:///nonexistent-binary-path");

        let prepared = prepare_with_stdin(
            &root,
            vec![
                argv0.clone(),
                OsString::from("post"),
                OsString::from("search-posts"),
                OsString::from("help"),
            ],
            &mut Cursor::new(""),
        )
        .unwrap();
        assert_eq!(prepared[0], argv0);
        assert_eq!(prepared[3], OsString::from("--help"));
    }

    #[test]
    fn reads_inherited_stdin_for_dev_stdin_and_rejects_reuse() {
        let root = root_command();
        let prepared = prepare_with_stdin(
            &root,
            vec![
                OsString::from("x-search"),
                OsString::from("post"),
                OsString::from("search-posts"),
                OsString::from("--query"),
                OsString::from("file:///dev/stdin"),
            ],
            &mut Cursor::new("--dry-run-like query"),
        )
        .unwrap();
        assert_eq!(
            prepared,
            vec![
                OsString::from("x-search"),
                OsString::from("post"),
                OsString::from("search-posts"),
                OsString::from("--query=--dry-run-like query"),
            ]
        );

        let duplicate = prepare_with_stdin(
            &root,
            vec![
                OsString::from("x-search"),
                OsString::from("post"),
                OsString::from("search-posts"),
                OsString::from("--query"),
                OsString::from("file:///dev/stdin"),
                OsString::from("--system-prompt=file:///dev/stdin"),
            ],
            &mut Cursor::new("once"),
        )
        .unwrap_err();
        assert_eq!(duplicate.exit_code(), 252);
    }

    #[test]
    fn expands_hyphen_prefixed_paramfiles_and_stops_at_double_dash() {
        let root = root_command();
        let dir = tempfile::tempdir().unwrap();
        let query_file = dir.path().join("query.txt");
        fs::write(&query_file, "--dry-run").unwrap();
        let uri = format!("file://{}", query_file.display());

        let prepared = prepare_with_stdin(
            &root,
            vec![
                OsString::from("x-search"),
                OsString::from("post"),
                OsString::from("search-posts"),
                OsString::from("--query"),
                OsString::from(&uri),
                OsString::from("--"),
                OsString::from("file:///definitely/does/not/exist"),
                OsString::from("help"),
            ],
            &mut Cursor::new(""),
        )
        .unwrap();
        assert_eq!(
            prepared,
            vec![
                OsString::from("x-search"),
                OsString::from("post"),
                OsString::from("search-posts"),
                OsString::from("--query=--dry-run"),
                OsString::from("--"),
                OsString::from("file:///definitely/does/not/exist"),
                OsString::from("help"),
            ]
        );
    }

    #[test]
    fn rewrites_leaf_help_only_when_trailing_and_without_unknown_flags() {
        let root = root_command();
        let run_prepare = |tokens: &[&str]| {
            prepare_with_stdin(
                &root,
                tokens.iter().map(OsString::from).collect(),
                &mut Cursor::new(""),
            )
            .unwrap()
        };

        assert_eq!(
            run_prepare(&[
                "x-search",
                "--output",
                "table",
                "post",
                "search-posts",
                "help"
            ])
            .last(),
            Some(&OsString::from("--help"))
        );
        assert_eq!(
            run_prepare(&["x-search", "post", "search-posts", "--bogus", "help"]).last(),
            Some(&OsString::from("help"))
        );
        assert_eq!(
            run_prepare(&["x-search", "post", "search-posts", "help", "extra"])[3],
            OsString::from("help")
        );
        assert_eq!(
            run_prepare(&["x-search", "post", "search-posts", "--query", "help"]).last(),
            Some(&OsString::from("help"))
        );
    }
}
