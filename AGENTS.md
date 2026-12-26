# AGENTS.md

Repository guidelines for human contributors and coding agents working on `x-search`.

## Module layout

Keep module dependencies acyclic (`error` -> `cli`, `grammar`, `output` -> `search`, `auth` -> `main`):

- `src/main.rs`: async entry point (`current_thread` Tokio runtime), Responses API HTTP execution (including the single OAuth `401` resend), model and base URL selection, and output dispatch.
- `src/cli.rs`: `clap` derive command tree, parameter validators, and default model/prompt/URL constants.
- `src/auth.rs`: xAI OIDC discovery, PKCE (`S256`), loopback OAuth callback server, token exchange and refresh, access token expiry checks, and locked atomic `auth.json` I/O and deletion.
- `src/search.rs`: `x_search` request body builder, handle, date, and base URL validation, Responses API output and citation extraction, refusal detection, and bearer-token redaction.
- `src/grammar.rs`: AWS CLI-style `argv` preprocessor (`file://` expansion of `--query` and `--system-prompt` before `--`, inherited stdin reading for `file:///dev/stdin`, trailing `help` rewrite on leaf operations, and `PascalCase` key conversion).
- `src/output.rs`: `json`, `text`, and Unicode-aligned `table` renderers with terminal control-character sanitization.
- `src/error.rs`: structured exit-code classification (`252`, `254`, `255`) and `ServiceError` tagging.
- `tests/search_cli.rs` and `tests/auth_cli.rs`: end-to-end binary tests driven by loopback TCP fixtures.

## Verification

Run all checks inside the Nix development shell so Rust, `aws-lc`, and formatter versions match CI:

```sh
nix fmt -- --ci
nix develop --command make check
nix build
```

`make verify` runs `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked`. `make check` runs `make verify` and then `cargo build --locked --release`. CI runs `make verify` because its `nix build` step already builds the release binary.

When editing `.github/workflows/*.yml`, keep `uses:` pinned to immutable release tags (`owner/repo@vX.Y.Z`) and verify `.github/workflows/actions.lock` with `nix develop --command gh-actions-lock --verify`, which CI also runs. It needs an authenticated `gh` or `GH_TOKEN`; `--verify-local` checks coverage offline.

## CLI grammar contract

`x-search` follows the AWS CLI input grammar:

- Syntax: `x-search [global options] <command> <subcommand> [--parameter value ...]`.
- Every parameter is a named `--kebab-case` flag. Positional arguments are unused.
- Boolean options come in `--flag` / `--no-flag` pairs with mutual `overrides_with` so the last flag on the command line wins.
- `--query` and `--system-prompt` values starting with `file://` before `--` load file contents without one final newline (`\n` or `\r\n`). Every other parameter takes `file://` values literally, and the global `--no-paramfile` turns expansion off. `file:///dev/stdin` reads from inherited `std::io::stdin()` once per invocation without reopening `/dev/stdin` by path (reopening fails across SSH pipes).
- `help` works at every hierarchy level (`x-search help`, `x-search post help`, `x-search post search-posts help`), and fails with exit `252` when mixed with unrecognized flags.
- JSON and table output keys use `PascalCase`.
- Exit codes:
  - `0`: success.
  - `252`: CLI syntax or parameter validation failure.
  - `254`: upstream xAI or OAuth failure (HTTP error status, timeout, malformed server JSON, refusal without text, callback failure).
  - `255`: local failure (missing or unreadable credentials, corrupt `auth.json`, I/O error).

## Security invariants

Preserve these properties across changes:

- `--query` and `--system-prompt` are the only parameters that read local files. Extend `PARAMFILE_OPTIONS` only for free-text parameters.
- HTTP clients for both the Responses API and OAuth disable redirects (`Policy::none()`) and automatic retries (`retry::never()`). A Responses API request is resent only once, only for OAuth credentials, and only after a `401` response and a token refresh. API key requests are never resent.
- The API base URL must use `https`, or `http` on a loopback host, and loopback requests bypass proxies. OAuth access tokens go only to `https` on `x.ai` or `*.x.ai`, or to a loopback host, and this check runs before credentials are read or refreshed.
- Check `response.status().is_success()` before parsing JSON bodies, format `reqwest::Error` values with `without_url()`, and never print upstream error bodies, structured error fields, or raw tokens to stdout or stderr, even with `--debug`.
- OAuth endpoints from discovery or `auth.json` must use `https` on `x.ai` or `*.x.ai` with no credentials, query string, or fragment.
- The loopback OAuth callback listener resets accepted sockets to blocking mode (`set_nonblocking(false)`), reads until `\r\n\r\n` (up to 16 KiB), verifies `state` before inspecting `error`, and strips control characters before printing error descriptions.
- Config directories use `0o700` on Unix. `auth.json` writes go through a `0o600` randomized sibling temp file, `sync_all`, and atomic `rename` under an exclusive `.lock` file, removing the temp file on failure. Deletion takes the same lock and refuses anything but a regular file. Never store `id_token`. `XDG_CONFIG_HOME` is honored only when set to an absolute path.
- Trim outer whitespace from API key environment variables, reject keys containing internal control characters as exit `255`, and redact every bearer token used by the command in API responses with `[REDACTED]`.
- Strip C0, DEL, and C1 control characters (other than `\n` and `\t`) from `text` and `table` terminal output.

## Testing and releases

Automated tests must run completely offline using loopback `127.0.0.1` mocks and synthetic credentials. Never call live `x.ai` endpoints from unit, property-based (`proptest`), or integration tests.

Releases run manually via `.github/workflows/release.yml` (`workflow_dispatch` on green `master`), which validates SemVer, runs `make check` and `cargo publish --locked --dry-run`, pushes the version commit and tag atomically, publishes to crates.io via OIDC Trusted Publishing, and creates a GitHub Release with generated notes.
