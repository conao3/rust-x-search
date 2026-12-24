<p align="center"><img src="https://raw.githubusercontent.com/conao3/rust-x-search/master/docs/assets/banner.png" alt="x-search: Search X posts from the command line with the xAI x_search tool" width="880"></p>

<p align="center"><strong>Search X posts from the command line with the xAI x_search tool</strong></p>

<p align="center"><a href="https://github.com/conao3/rust-x-search/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-x-search/actions/workflows/ci.yml/badge.svg" alt="CI"></a> <a href="https://crates.io/crates/x-search"><img src="https://img.shields.io/crates/v/x-search" alt="crates.io"></a> <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-x-search" alt="License"></a> <a href="https://github.com/conao3/rust-x-search/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-x-search?style=flat" alt="GitHub stars"></a></p>

<p align="center"><a href="#installation">Installation</a> | <a href="#command-line">Command line</a> | <a href="#oauth-login">OAuth login</a> | <a href="#usage">Usage</a> | <a href="#development">Development</a> | <a href="#license">License</a></p>

# x-search

Querying live X posts from shell scripts or terminal workflows usually means switching to a browser or writing boilerplate around the xAI Responses API, PKCE loopback OAuth, token refresh, and citation extraction. `x-search` handles xAI OAuth login, token refresh, and `x_search` requests in a single standalone binary and returns structured answers with post URLs.

Run it in one command with Nix (using `XAI_API_KEY` when it is not blank, or stored xAI OAuth credentials from `~/.config/x-search/auth.json`):

```sh
nix run github:conao3/rust-x-search -- post search-posts \
  --from-date 2026-05-01 \
  --query "Cite specific X posts about Rust 1.89 File::lock stabilization"
```

Before (raw `curl` plumbing against `/v1/responses`):

```text
1. Provision an API key or build a custom OIDC + PKCE loopback client and token refresh lock.
2. Hand-write the nested Responses API JSON payload with tools=[{"type":"x_search", ...}].
3. Walk output[].content[].annotations[] and top-level citations[] to deduplicate post URLs.
```

After (`x-search` JSON output, ready for `jq` or `--output text` / `--output table`):

```json
{
  "Text": "Rust 1.89 stabilized File::lock and File::try_lock in std::fs, replacing external file-locking crates for advisory locks.",
  "Citations": [
    "https://x.com/rustlang/status/1953480000000000000"
  ]
}
```

## Installation

Run directly without installing via Nix:

```sh
nix run github:conao3/rust-x-search -- post search-posts --query "What are people saying about xAI?"
```

Open an interactive shell with `x-search` on `PATH`:

```sh
nix shell github:conao3/rust-x-search
```

Install from crates.io with `cargo`:

```sh
cargo install x-search
```

Or clone the repository and install from the Nix development shell:

```sh
git clone https://github.com/conao3/rust-x-search
cd rust-x-search
nix develop -c cargo install --path .
```

When installing with `cargo`, ensure `~/.cargo/bin` is on your `PATH`.

## Command line

Commands follow the AWS CLI grammar: `x-search [global options] <command> <subcommand> [--parameter value ...]`.

- Every parameter is named (`--kebab-case`) with no positional arguments. Lists are space-separated (`--allowed-handles xai grok`). Boolean flags come in pairs (`--image-understanding` / `--no-image-understanding`, `--dry-run` / `--no-dry-run`, `--open-browser` / `--no-open-browser`, `--force` / `--no-force`, `--include-response` / `--no-include-response`, `--paramfile` / `--no-paramfile`) where the last flag wins.
- `--query` and `--system-prompt` values starting with `file://` (before `--`) load their content from that file, without one final newline (`\n` or `\r\n`). Other parameters take `file://` values literally. Pass `--no-paramfile` whenever the query comes from untrusted input, so that a `file://` value is sent as text instead of the contents of a local file. `file:///dev/stdin` reads from inherited standard input once per command, so piped input over SSH works without reopening `/dev/stdin`.
- Global options: `--output json|text|table` (default `json`), `--debug`, `--no-paramfile`, `--version`.
- `help` works at every level: `x-search help`, `x-search post help`, `x-search post search-posts help`.
- Output keys use `PascalCase`.
- Exit codes:
  - `0`: success.
  - `252`: invalid command syntax or parameter value.
  - `254`: xAI or OAuth service error (HTTP error status, search or OAuth timeout, refusal without output text, callback authorization failure).
  - `255`: local failure (missing or unreadable credentials, malformed API key, corrupt `auth.json`).

## OAuth login

Start or reuse an xAI Grok OAuth login:

```sh
x-search auth start-oauth-login
```

On a remote machine over SSH, forward the callback port from your local machine and suppress browser launch on the remote host:

```sh
ssh -L 56121:127.0.0.1:56121 <remote-host>
x-search auth start-oauth-login --no-open-browser
```

Force a fresh OAuth flow even when valid credentials already exist:

```sh
x-search auth start-oauth-login --force --no-open-browser
```

Set `--timeout-seconds <1..86400>` (default `20`) to adjust the OAuth HTTP request timeout. The local callback listener waits `max(timeout_seconds * 9, 180)` seconds for the browser redirect.

The authorization URL and progress messages go to stderr; stdout prints `{"AuthFile": "...", "Result": "LoggedIn" | "AlreadyLoggedIn"}`.

Check stored credential status without printing tokens:

```sh
x-search auth get-oauth-status
```

It prints `AuthFile`, `OauthConfigured`, `AccessTokenExpiring`, and `AccessTokenExpiresAt` (an RFC 3339 time, or `null` when the expiry is unknown).

Delete the stored credentials from this machine:

```sh
x-search auth delete-oauth-credentials
```

It prints `{"AuthFile": "...", "Result": "Deleted" | "NotFound"}` and works on a corrupt `auth.json` too. It does not revoke the tokens at xAI.

OAuth state is stored at `~/.config/x-search/auth.json` by default. Resolution order:

1. `--config-dir <path>`
2. `X_SEARCH_CONFIG_DIR` (when non-empty)
3. `$XDG_CONFIG_HOME/x-search` (when `XDG_CONFIG_HOME` is an absolute path)
4. `$HOME/.config/x-search`

## Usage

Search with automatic credential selection (`XAI_API_KEY` first, then stored OAuth when the variable is unset or blank):

```sh
x-search post search-posts --query "What are people saying about Hermes Agent on X? Cite specific X posts."
```

Select OAuth or an API key explicitly, or read the key from a custom environment variable:

```sh
x-search post search-posts --auth oauth --query "Cite specific X posts about xAI"

export CUSTOM_XAI_KEY=...
x-search post search-posts --auth api-key --api-key-env CUSTOM_XAI_KEY --query "Cite specific X posts about xAI"
```

Filter by handles, date range, image/video analysis, model, or custom base URL:

```sh
x-search post search-posts --allowed-handles sample_news --from-date 2026-05-01 --query "Release notes"
x-search post search-posts --excluded-handles sample_feed --query "Release notes"
x-search post search-posts --image-understanding --video-understanding --query "Product demos with screenshots or clips"
x-search post search-posts --model grok-4.3 --base-url https://api.x.ai/v1 --include-response --query "xAI announcements"
```

`--base-url` overrides `XAI_BASE_URL`, which in turn overrides the default `https://api.x.ai/v1`. The base URL must be an `https` URL without credentials, a query string, or a fragment; `http` is accepted only for loopback hosts (`localhost`, `127.0.0.0/8`, `::1`), which are contacted without a proxy. OAuth tokens are sent only to `https` on `x.ai` or `*.x.ai`, or to a loopback host; use an API key with any other endpoint.

`--model` overrides `X_SEARCH_MODEL`, which in turn overrides the default `grok-4.3`. Blank environment values count as unset.

Dates use `YYYY-MM-DD`. `--from-date` is inclusive and `--to-date` is exclusive (midnight UTC); set `--to-date` to the following day to search a single day. Pass up to 20 distinct handles in either `--allowed-handles` or `--excluded-handles` (not both). Handles accept ASCII letters, digits, and underscores with an optional leading `@`, and deduplicate case-insensitively. Use `--query=VALUE` or `file://` if a literal value starts with a hyphen.

Preview the exact wire JSON body without reading credentials or making network requests:

```sh
x-search post search-posts --dry-run --allowed-handles @sample_news \
  --from-date 2026-05-01 --to-date 2026-05-02 --query "Release notes"
```

`--dry-run` validates parameters and the base URL, then prints the request body as JSON using the API's field names regardless of `--output`.

Standard output is `{"Text": "...", "Citations": ["https://x.com/..."]}`. `--include-response` adds the full API payload (with echoed credentials replaced by `[REDACTED]` and keys converted to `PascalCase`) under `Response`. `--output text` prints the answer, a `Citations:` list, and (when `--include-response` is passed) a `Response:` JSON block; pipe `--output json` into `jq -r .Text` when you want only the answer text.

`x-search` sends a single Responses API request without redirect following or automatic retries. The one exception is a `401` response to an OAuth request, which refreshes the token and resends the request once. Adjust the 120-second HTTP timeout with `--timeout-seconds <1..86400>`. Upstream failures report the HTTP status without echoing server error bodies, and `--debug` logs request progress to stderr without printing URLs, payloads, or credentials.

## OAuth behavior

During `x-search auth start-oauth-login`, the CLI:

- fetches endpoints from `https://auth.x.ai/.well-known/openid-configuration` and verifies `https` on `x.ai` or `*.x.ai`
- binds `127.0.0.1:56121/callback`, falling back to an ephemeral loopback port when `56121` is busy
- generates PKCE (`S256`), `state`, and `nonce` values
- opens the browser unless `--no-open-browser` is active
- ignores stray local requests with mismatched paths or `state` values while waiting for the callback
- exchanges the authorization code for access and refresh tokens and writes `auth.json` atomically (`0o700` directory and `0o600` file permissions on Unix)

During `--auth oauth` or `--auth auto` fallback, the CLI refreshes the token under an exclusive lock whenever the access token expires within 120 seconds and validates the token endpoint host before sending the refresh token. The expiry comes from the JWT `exp` claim, or from the `last_refresh` time plus `expires_in` in `auth.json` for tokens without one. A token with an unknown expiry is used until xAI answers `401`.

`auth.json` holds the access and refresh tokens and never the ID token, which carries profile claims.

The login uses a fixed public OAuth client ID (no client secret) and requests the `openid profile email offline_access grok-cli:access api:access` scopes. Whether an account can use this login is decided by xAI; use `XAI_API_KEY` when it is unavailable.

## Development

```sh
nix fmt -- --ci
nix develop --command make check
nix build
```

All unit, `proptest`, and CLI integration tests run offline against loopback HTTP mocks and synthetic tokens. See [AGENTS.md](AGENTS.md) for architecture and security invariants.

## Release

After CI passes on `master`, trigger [release.yml](.github/workflows/release.yml) with a `patch`, `minor`, or `major` bump. The workflow runs `make check` and `cargo publish --locked --dry-run`, pushes the version commit and tag atomically, publishes to crates.io via OIDC Trusted Publishing, and creates a GitHub Release with generated release notes at https://github.com/conao3/rust-x-search/releases.

```sh
gh workflow run release.yml --repo conao3/rust-x-search --ref master -f version_bump=patch
```

## License

Apache-2.0
