use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::output::OutputFormat;

pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
pub const DEFAULT_MODEL: &str = "grok-4.3";
pub const DEFAULT_SYSTEM_PROMPT: &str =
    "Use X Search when useful. Answer directly, cite relevant X posts, and do not invent posts or metrics.";

#[derive(Parser)]
#[command(
    name = "x-search",
    version,
    about = "Search X through the xAI Responses API x_search tool"
)]
pub struct Cli {
    /// Output format
    #[arg(long, global = true, help_heading = "Global Options", value_enum, default_value_t = OutputFormat::Json)]
    pub output: OutputFormat,
    /// Print debug logs to stderr
    #[arg(long, global = true, help_heading = "Global Options")]
    pub debug: bool,
    /// Load file:// values of --query and --system-prompt from files (on by default)
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        overrides_with = "no_paramfile"
    )]
    pub paramfile: bool,
    /// Pass file:// values through literally
    #[arg(
        long,
        global = true,
        help_heading = "Global Options",
        overrides_with = "paramfile"
    )]
    pub no_paramfile: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Search X posts and answer a question with citations
    #[command(subcommand)]
    Post(PostCommand),
    /// Manage the xAI OAuth credentials stored in the x-search auth store
    #[command(subcommand)]
    Auth(AuthCommand),
}

#[derive(Subcommand)]
pub enum PostCommand {
    /// Answer a query with the xAI Responses API x_search tool
    #[command(name = "search-posts")]
    SearchPosts(Box<SearchPostsArgs>),
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Sign in to xAI Grok OAuth (loopback callback) and store the credentials. Progress goes to stderr
    #[command(name = "start-oauth-login")]
    StartOauthLogin(StartOauthLoginArgs),
    /// Show whether xAI OAuth credentials are stored, without printing tokens
    #[command(name = "get-oauth-status")]
    GetOauthStatus(GetOauthStatusArgs),
    /// Delete the stored xAI OAuth credentials (auth.json) from this machine
    #[command(name = "delete-oauth-credentials")]
    DeleteOauthCredentials(DeleteOauthCredentialsArgs),
}

#[derive(Args, Clone, Debug, Default)]
pub struct ConfigArgs {
    /// Directory that stores auth.json. Defaults to X_SEARCH_CONFIG_DIR, XDG_CONFIG_HOME/x-search, or ~/.config/x-search
    #[arg(long, value_parser = parse_non_empty_path)]
    pub config_dir: Option<PathBuf>,
}

fn parse_non_empty_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("--config-dir must not be empty".to_string());
    }
    Ok(PathBuf::from(raw))
}

#[derive(Args, Clone, Debug)]
pub struct SearchPostsArgs {
    /// Query or question to answer using X Search
    #[arg(long)]
    pub query: String,
    /// xAI model to call (defaults to X_SEARCH_MODEL or grok-4.3)
    #[arg(long)]
    pub model: Option<String>,
    /// xAI API base URL (defaults to XAI_BASE_URL or https://api.x.ai/v1). http:// is accepted for loopback hosts only
    #[arg(long)]
    pub base_url: Option<String>,
    /// Authentication source. auto uses the API key environment variable when it is not blank, then xAI OAuth
    #[arg(long, value_enum, default_value_t = AuthMode::Auto)]
    pub auth: AuthMode,
    /// Environment variable that contains the xAI API key
    #[arg(long, default_value = "XAI_API_KEY")]
    pub api_key_env: String,
    #[command(flatten)]
    pub config: ConfigArgs,
    /// Restrict X Search to these handles (space-separated)
    #[arg(long, num_args = 1.., conflicts_with = "excluded_handles")]
    pub allowed_handles: Vec<String>,
    /// Exclude these handles from X Search (space-separated)
    #[arg(long, num_args = 1..)]
    pub excluded_handles: Vec<String>,
    /// Start date of the search range (YYYY-MM-DD)
    #[arg(long)]
    pub from_date: Option<String>,
    /// End date of the search range (YYYY-MM-DD)
    #[arg(long)]
    pub to_date: Option<String>,
    /// Ask X Search to analyze images in posts
    #[arg(long, overrides_with = "no_image_understanding")]
    pub image_understanding: bool,
    /// Turn off --image-understanding
    #[arg(long, overrides_with = "image_understanding")]
    pub no_image_understanding: bool,
    /// Ask X Search to analyze videos in posts
    #[arg(long, overrides_with = "no_video_understanding")]
    pub video_understanding: bool,
    /// Turn off --video-understanding
    #[arg(long, overrides_with = "video_understanding")]
    pub no_video_understanding: bool,
    /// System prompt sent before the user query
    #[arg(long, default_value = DEFAULT_SYSTEM_PROMPT)]
    pub system_prompt: String,
    /// HTTP timeout in seconds (1 to 86400)
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=86_400))]
    pub timeout_seconds: u64,
    /// Print the JSON request body without reading credentials or contacting xAI
    #[arg(long, overrides_with = "no_dry_run")]
    pub dry_run: bool,
    /// Turn off --dry-run
    #[arg(long, overrides_with = "dry_run")]
    pub no_dry_run: bool,
    /// Add the full API response (keys converted to PascalCase) as Response
    #[arg(long, overrides_with = "no_include_response")]
    pub include_response: bool,
    /// Turn off --include-response
    #[arg(long, overrides_with = "include_response")]
    pub no_include_response: bool,
}

#[derive(Args, Clone, Debug)]
pub struct StartOauthLoginArgs {
    #[command(flatten)]
    pub config: ConfigArgs,
    /// Re-run the OAuth flow even when non-expiring credentials already exist
    #[arg(long, overrides_with = "no_force")]
    pub force: bool,
    /// Turn off --force
    #[arg(long, overrides_with = "force")]
    pub no_force: bool,
    /// Open the authorization URL in a browser (on by default)
    #[arg(long, overrides_with = "no_open_browser")]
    pub open_browser: bool,
    /// Only print the authorization URL to stderr
    #[arg(long, overrides_with = "open_browser")]
    pub no_open_browser: bool,
    /// OAuth HTTP timeout in seconds (1 to 86400). The callback wait is nine times this, at least 180 seconds
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=86_400))]
    pub timeout_seconds: u64,
}

#[derive(Args, Clone, Debug)]
pub struct GetOauthStatusArgs {
    #[command(flatten)]
    pub config: ConfigArgs,
}

#[derive(Args, Clone, Debug)]
pub struct DeleteOauthCredentialsArgs {
    #[command(flatten)]
    pub config: ConfigArgs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AuthMode {
    Auto,
    ApiKey,
    Oauth,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::*;

    #[test]
    fn parser_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn boolean_flag_pairs_let_the_last_flag_win() {
        let parse_login = |extra: &[&str]| {
            let mut argv = vec!["x-search", "auth", "start-oauth-login"];
            argv.extend_from_slice(extra);
            match Cli::try_parse_from(argv).unwrap().command {
                Command::Auth(AuthCommand::StartOauthLogin(args)) => !args.no_open_browser,
                _ => unreachable!(),
            }
        };
        assert!(parse_login(&[]));
        assert!(parse_login(&["--open-browser"]));
        assert!(!parse_login(&["--no-open-browser"]));
        assert!(parse_login(&["--no-open-browser", "--open-browser"]));
        assert!(!parse_login(&["--open-browser", "--no-open-browser"]));

        let parse_dry_run = |extra: &[&str]| {
            let mut argv = vec!["x-search", "post", "search-posts", "--query", "q"];
            argv.extend_from_slice(extra);
            match Cli::try_parse_from(argv).unwrap().command {
                Command::Post(PostCommand::SearchPosts(args)) => args.dry_run,
                _ => unreachable!(),
            }
        };
        assert!(!parse_dry_run(&[]));
        assert!(parse_dry_run(&["--dry-run"]));
        assert!(!parse_dry_run(&["--dry-run", "--no-dry-run"]));
        assert!(parse_dry_run(&["--no-dry-run", "--dry-run"]));
    }
}
