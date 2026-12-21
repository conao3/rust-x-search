<p align="center"><img src="docs/assets/banner.png" alt="x-search: Search X posts from the command line with the xAI x_search tool" width="880"></p>

<p align="center"><strong>Search X posts from the command line with the xAI x_search tool</strong></p>

<p align="center"><a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-x-search" alt="License"></a> <a href="https://github.com/conao3/rust-x-search/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-x-search?style=flat" alt="GitHub stars"></a></p>

<p align="center"><a href="#installation">Installation</a> | <a href="#command-line">Command line</a> | <a href="#usage">Usage</a> | <a href="#development">Development</a> | <a href="#license">License</a></p>

<h1>x-search</h1>

`x-search` is a small CLI wrapper around the xAI Responses API `x_search` tool. It runs the xAI OAuth loopback login itself and stores its own credentials, so it does not depend on any other tool.

By default it uses:

1. `XAI_API_KEY`, when set.
2. xAI OAuth credentials from `~/.config/x-search/auth.json`, when no API key is set.

## Installation

With `cargo`:

```sh
cargo install x-search
```

With Nix (run the binary directly from the source tree):

```sh
nix shell github:conao3/rust-x-search
```

Or enter the project dev shell and build locally:

```sh
git clone https://github.com/conao3/rust-x-search
cd rust-x-search
nix develop -c cargo install --path .
```

After install, make sure `~/.cargo/bin` is on your `PATH` so `x-search` is found.

## Command line

Commands follow the AWS CLI grammar: `x-search [global options] <command> <subcommand> [--parameter value ...]`.

- Every parameter is named. Lists are space-separated (`--allowed-handles xai grok`). Booleans come in pairs (`--image-understanding` / `--no-image-understanding`). A value starting with `file://` is read from that file, and `file:///dev/stdin` reads standard input.
- Global options: `--output json|text|table` (default `json`), `--debug`, `--version`.
- `help` works at every level: `x-search help`, `x-search post help`, `x-search post search-posts help`.
- Output keys are PascalCase.
- Exit codes: 0 success, 252 invalid command or parameter, 254 xAI returned an error or could not be reached (including search timeouts), 255 other failures such as missing credentials.

## OAuth login

Start or reuse an xAI Grok OAuth login:

```sh
x-search auth start-oauth-login
```

On a remote machine, print the URL instead of opening a browser:

```sh
x-search auth start-oauth-login --no-open-browser
```

Force a fresh OAuth flow even when credentials already exist:

```sh
x-search auth start-oauth-login --force --no-open-browser
```

The authorization URL and progress messages go to stderr; the result is printed as `{"AuthFile": "...", "Result": "LoggedIn" | "AlreadyLoggedIn"}`.

Check credential state without printing tokens:

```sh
x-search auth get-oauth-status
```

It prints `AuthFile`, `OauthConfigured`, and `AccessTokenExpiring`.

OAuth state is written to `~/.config/x-search/auth.json`. The location can be overridden with `--config-dir` or `X_SEARCH_CONFIG_DIR`; if neither is set, `$XDG_CONFIG_HOME/x-search` is used when `XDG_CONFIG_HOME` is set.

## Usage

Use OAuth credentials from the auth store:

```sh
x-search post search-posts --query "What are people saying about Hermes Agent on X?"
```

Force OAuth explicitly:

```sh
x-search post search-posts --auth oauth --query "Hermes Agent"
```

Use an API key explicitly:

```sh
export XAI_API_KEY=...
x-search post search-posts --auth api-key --query "Hermes Agent"
```

Useful filters:

```sh
x-search post search-posts --allowed-handles sample_news --from-date 2026-05-01 --query "Release notes"
x-search post search-posts --excluded-handles sample_feed --query "Release notes"
x-search post search-posts --image-understanding --query "AI posts with screenshots"
x-search post search-posts --include-response --query "What are people saying about xAI?"
```

Dates must use `YYYY-MM-DD`. The start date is inclusive and the end date is exclusive (midnight UTC); to search a single day, set the end date to the following day. Use at most 20 distinct handles in either the allowed or excluded list, not both. Handles may contain ASCII letters, digits, or underscores. A leading `@` is optional, and duplicate handles are collapsed case-insensitively. Use `--query=VALUE` or `--system-prompt=VALUE` if the value begins with a hyphen.

Preview the exact JSON body without reading credentials, opening a browser, or making any network request:

```sh
x-search post search-posts --dry-run --allowed-handles @sample_news \
  --from-date 2026-05-01 --to-date 2026-05-02 --query "Release notes"
```

The preview always prints the body as JSON in the API's field names, regardless of `--output`. It contains the query and system prompt, but no URL, request headers, or credentials.

The output is `{"Text": "...", "Citations": ["https://x.com/..."]}`; `--include-response` adds the full API response (credential echoes redacted and keys converted to PascalCase) as `Response`. `--output text` prints the answer followed by a `Citations:` list; pipe the JSON into `jq -r .Text` to print only the answer.

Citations combine top-level URLs and structured response annotations, without duplicates. Table output displays the answer and citations in separate rows; JSON is best for inspecting the full response.

The CLI sends a single Responses API request and does not automatically retry or follow redirects. Set `--timeout-seconds` to change the 120-second HTTP timeout. Errors report the HTTP status without printing the server's error body. `--debug` logs request progress without printing request content.

The request contains:

- model: `grok-4.3` by default (`--model`)
- system prompt: `--system-prompt`
- tool: `x_search`
- optional filters: `allowed_x_handles` (`--allowed-handles`), `excluded_x_handles` (`--excluded-handles`), `from_date`, `to_date`, `enable_image_understanding`, `enable_video_understanding`

## OAuth behavior

When using `x-search auth start-oauth-login`, the CLI runs an xAI OAuth loopback flow:

- discovers xAI OAuth endpoints from `https://auth.x.ai/.well-known/openid-configuration`
- starts a local callback listener on `127.0.0.1:56121/callback`, falling back to another local port if needed
- uses PKCE (`S256`), state, and nonce
- opens the authorization URL unless `--no-open-browser` is passed
- exchanges the callback code for access and refresh tokens
- writes the result to `~/.config/x-search/auth.json` with owner-only temp-file permissions on Unix

When using `--auth oauth` or the automatic OAuth fallback, the CLI:

- reads tokens from `~/.config/x-search/auth.json` (or `--config-dir`/`X_SEARCH_CONFIG_DIR`)
- refreshes the access token when a JWT `exp` claim is within 120 seconds
- writes refreshed tokens back to `auth.json`
- validates the OAuth token endpoint host before sending a refresh token

The CLI does not print access tokens or refresh tokens.

## Development

```sh
nix develop -c cargo fmt --check
nix develop -c cargo check
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test
```

The CLI integration tests use a loopback HTTP fixture and synthetic credentials. They do not require access to xAI.

## Release

After CI passes on `master`, run [release.yml](.github/workflows/release.yml)
with a `patch`, `minor`, or `major` bump. The workflow verifies the package,
pushes the version commit and tag together, publishes to crates.io using
OIDC Trusted Publishing, and creates a GitHub Release with generated notes.

```sh
gh workflow run release.yml --repo conao3/rust-x-search --ref master -f version_bump=patch
```

## License

Apache-2.0
