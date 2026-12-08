use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use uuid::Uuid;

mod cli;
mod headless;

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum ExportFormat {
    Sqlite,
    Jsonl,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum SessionOutputFormat {
    Text,
    Json,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum SearchOutputFormat {
    Text,
    Json,
    Jsonl,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum SearchField {
    All,
    Session,
    Message,
    Content,
    Reasoning,
    ToolCall,
    Metadata,
    AppData,
    Attachment,
    ToolOutput,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum SearchRole {
    System,
    User,
    Assistant,
    Tool,
    Error,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum ProviderListFormat {
    Text,
    Json,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum ProviderShowFormat {
    Text,
    Json,
    Toml,
}

impl SearchRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::Error => "error",
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "tidev",
    version = tidev_utils::build_info::DISPLAY_VERSION,
    about = "tidev — A terminal-based AI coding agent"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Start the TUI (default when no subcommand is given)
    #[cfg(feature = "tui")]
    Tui,
    /// Start the TUI (not enabled in this build)
    #[cfg(not(feature = "tui"))]
    Tui,

    /// Run one agent session without starting the TUI
    Run {
        /// Workspace root (defaults to the current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,

        /// User instruction for this run
        #[arg(long, conflicts_with_all = ["instruction_file", "stdin"])]
        instruction: Option<String>,

        /// Read the user instruction from a file
        #[arg(long, conflicts_with_all = ["instruction", "stdin"])]
        instruction_file: Option<PathBuf>,

        /// Read the user instruction from stdin
        #[arg(long, conflicts_with_all = ["instruction", "instruction_file"])]
        stdin: bool,
    },

    // ── Session portability ─────────────────────────────────────────
    /// Start as an ACP agent over stdio
    #[cfg(feature = "acp")]
    Acp,
    /// Start as an ACP agent over stdio (not enabled in this build)
    #[cfg(not(feature = "acp"))]
    Acp,

    /// Start the Web frontend and API server
    #[cfg(feature = "web")]
    Web {
        /// Bind address (defaults to 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Listen port (defaults to 26502)
        #[arg(long, default_value_t = 26502)]
        port: u16,

        /// Workspace root (defaults to the current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Start the Web frontend and API server (not enabled in this build)
    #[cfg(not(feature = "web"))]
    Web {
        /// Bind address (defaults to 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Listen port (defaults to 26502)
        #[arg(long, default_value_t = 26502)]
        port: u16,

        /// Workspace root (defaults to the current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
    },

    /// Export session(s) to SQLite or JSONL
    Export {
        /// Session UUID(s) to export (repeat for multiple)
        #[arg(short, long)]
        session: Vec<String>,

        /// Export all sessions
        #[arg(short, long)]
        all: bool,

        /// Export format
        #[arg(short, long, value_enum, default_value_t = ExportFormat::Sqlite)]
        format: ExportFormat,

        /// Output file path (defaults to a format-specific file)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Skip the confirmation prompt when overwriting an existing file
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Import sessions from an uncompressed SQLite export file
    Import {
        /// Path to the export SQLite file
        file: PathBuf,

        /// Session UUID(s) to import (repeat for multiple; all if omitted)
        #[arg(short, long)]
        session: Vec<String>,

        /// Replace existing sessions with the same UUID
        #[arg(short, long)]
        replace: bool,
        /// Skip the confirmation prompt when replacing existing sessions
        #[arg(short = 'y', long)]
        yes: bool,
    },

    // ── Authentication ──────────────────────────────────────────────
    /// Manage API keys
    #[command(subcommand)]
    Auth(AuthCommand),

    // ── Provider management ──────────────────────────────────────────
    /// Manage provider configurations
    #[command(subcommand)]
    Provider(ProviderCommand),

    // ── Model management ────────────────────────────────────────────
    /// Manage models
    #[command(subcommand)]
    Model(ModelCommand),

    // ── Configuration ───────────────────────────────────────────────
    /// Manage configuration
    #[command(subcommand)]
    Config(ConfigCommand),

    // ── Diagnostics ─────────────────────────────────────────────────
    /// Show diagnostic information about the tidev installation
    Info,

    // ── Database maintenance ────────────────────────────────────────
    /// Manage the tidev database
    #[command(subcommand)]
    Db(DbCommand),

    // ── Temporary files ─────────────────────────────────────────────
    /// Manage tidev temporary files
    #[command(subcommand)]
    Tmp(TmpCommand),

    // ── Session maintenance ─────────────────────────────────────────
    /// Manage sessions
    #[command(subcommand)]
    Session(SessionCommand),

    /// Output the complete content of a stored tool execution result to stdout
    #[command(name = "tool-output")]
    ToolOutput {
        /// The tool output ID (e.g. out-a8f3b9c1)
        id: String,
    },
}

// ── Auth subcommands ─────────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
enum AuthCommand {
    /// Set an API key for a provider
    Set {
        /// Provider name (e.g. "openai", "anthropic")
        provider: String,
        /// API key value
        #[arg(long, value_name = "API_KEY")]
        api_key: String,
    },
    /// Log in to a Codex subscription provider with OAuth
    Login {
        /// Provider name
        #[arg(long, default_value = "openai-codex")]
        provider: String,
        /// Use the headless device-code flow
        #[arg(long)]
        device_code: bool,
    },
    /// List configured credentials (masked)
    List,
    /// Remove all credentials for a provider
    Remove {
        /// Provider name
        provider: String,
        /// Confirm removal without an interactive prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

// ── Provider subcommands ──────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
enum ProviderCommand {
    /// List provider configurations
    List {
        /// Output format
        #[arg(long, value_enum, default_value_t = ProviderListFormat::Text)]
        format: ProviderListFormat,
    },
    /// Show one provider configuration
    Show {
        /// Provider name
        provider: String,
        /// Output format
        #[arg(long, value_enum, default_value_t = ProviderShowFormat::Text)]
        format: ProviderShowFormat,
    },
    /// Add a provider configuration from a TOML file
    Add {
        /// Provider name
        provider: String,
        /// Standalone provider TOML file
        #[arg(long)]
        file: PathBuf,
    },
    /// Replace a provider configuration from a TOML file
    Edit {
        /// Provider name
        provider: String,
        /// Standalone provider TOML file
        #[arg(long)]
        file: PathBuf,
    },
    /// Remove a provider configuration
    #[command(alias = "delete")]
    Remove {
        /// Provider name
        provider: String,
        /// Confirm removal without an interactive prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

// ── Model subcommands ────────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
enum ModelCommand {
    /// List all available models from configuration
    List,
    /// Set the default provider and model
    Set {
        /// Provider name (e.g. "openai")
        provider: String,
        /// Model ID (e.g. "gpt-4o")
        model_id: String,
    },
}

// ── Config subcommands ───────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
enum ConfigCommand {
    /// Show the current configuration
    Show,
}

// ── Db subcommands ───────────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
enum DbCommand {
    /// Run database maintenance (VACUUM + ANALYZE)
    Maintain,
    /// Run pending schema migrations
    Migrate,
}

// ── Tmp subcommands ──────────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
enum TmpCommand {
    /// List tidev temporary files
    List {
        /// Minimum age in minutes (only show files older than this)
        #[arg(short, long, default_value = "0")]
        min_age_minutes: u64,
    },
    /// Clean tidev temporary files older than the given age
    Clean {
        /// Minimum age in minutes (clean files older than this)
        #[arg(short, long, default_value = "60")]
        min_age_minutes: u64,
        /// Perform a dry run without deleting anything
        #[arg(short, long)]
        dry_run: bool,
        /// Skip the confirmation prompt when deleting files
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

// ── Session subcommands ──────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
enum SessionCommand {
    /// List sessions, including child sessions
    List {
        /// Search session titles or UUIDs
        #[arg(short, long)]
        query: Option<String>,
        /// Maximum number of sessions to display
        #[arg(short, long, default_value_t = 50)]
        limit: u64,
        /// Number of sessions to skip
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Output format
        #[arg(long, value_enum, default_value_t = SessionOutputFormat::Text)]
        format: SessionOutputFormat,
    },
    /// Show a complete session or one message without starting the TUI
    #[command(alias = "view")]
    Show {
        /// Session UUID or unique UUID prefix
        session_id: String,
        /// Show only this message in the session
        #[arg(long)]
        message_id: Option<String>,
        /// Output format
        #[arg(long, value_enum, default_value_t = SessionOutputFormat::Text)]
        format: SessionOutputFormat,
    },
    /// Search textual session history by keyword
    Search {
        /// Literal keyword or phrase to search for
        query: String,
        /// Fields to search; defaults to message fields
        #[arg(long, value_enum, value_delimiter = ',')]
        field: Option<Vec<SearchField>>,
        /// Restrict message matches to these roles
        #[arg(long, value_enum, value_delimiter = ',')]
        role: Vec<SearchRole>,
        /// Restrict results to this session UUID or unique prefix
        #[arg(long)]
        session: Option<String>,
        /// Restrict results to this workspace root
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Maximum number of results
        #[arg(short, long, default_value_t = 50)]
        limit: u64,
        /// Number of results to skip
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Number of surrounding characters included in each snippet
        #[arg(long, default_value_t = 120)]
        context: u64,
        /// Match letter case exactly
        #[arg(long)]
        case_sensitive: bool,
        /// Output format
        #[arg(long, value_enum, default_value_t = SearchOutputFormat::Text)]
        format: SearchOutputFormat,
    },
    /// Delete sessions not updated for more than N days
    Prune {
        /// Number of days
        older_than_days: u64,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

// ── Main ─────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        None => default_action().await,
        Some(Command::Tui) => run_tui().await,
        Some(Command::Run {
            workspace,
            instruction,
            instruction_file,
            stdin,
        }) => headless::run(workspace, instruction, instruction_file, stdin).await,
        Some(Command::Acp) => run_acp().await,
        Some(Command::Web {
            host,
            port,
            workspace,
        }) => run_web(host, port, workspace).await,

        // ── Export ──────────────────────────────────────────────
        Some(Command::Export {
            session,
            all,
            format,
            output,
            yes,
        }) => run_export(session, all, format, output, yes),

        // ── Import ──────────────────────────────────────────────
        Some(Command::Import {
            file,
            session,
            replace,
            yes,
        }) => cli::import(file, session, replace, yes),

        // ── Auth ────────────────────────────────────────────────
        Some(Command::Auth(cmd)) => match cmd {
            AuthCommand::Set { provider, api_key } => cli::auth_set(&provider, &api_key),
            AuthCommand::Login {
                provider,
                device_code,
            } => cli::auth_login(&provider, device_code).await,
            AuthCommand::List => cli::auth_list(),
            AuthCommand::Remove { provider, yes } => cli::auth_remove(&provider, yes),
        },

        // ── Provider ────────────────────────────────────────────
        Some(Command::Provider(cmd)) => match cmd {
            ProviderCommand::List { format } => cli::provider_list(format),
            ProviderCommand::Show { provider, format } => cli::provider_show(&provider, format),
            ProviderCommand::Add { provider, file } => cli::provider_add(&provider, &file),
            ProviderCommand::Edit { provider, file } => cli::provider_edit(&provider, &file),
            ProviderCommand::Remove { provider, yes } => cli::provider_remove(&provider, yes),
        },

        // ── Model ───────────────────────────────────────────────
        Some(Command::Model(cmd)) => match cmd {
            ModelCommand::List => cli::model_list(),
            ModelCommand::Set { provider, model_id } => cli::model_set(&provider, &model_id),
        },

        // ── Config ──────────────────────────────────────────────
        Some(Command::Config(cmd)) => match cmd {
            ConfigCommand::Show => cli::config_show(),
        },

        // ── Info ────────────────────────────────────────────────
        Some(Command::Info) => cli::info(),

        // ── Db ──────────────────────────────────────────────────
        Some(Command::Db(cmd)) => match cmd {
            DbCommand::Maintain => cli::db_maintain(),
            DbCommand::Migrate => cli::db_migrate(),
        },

        // ── Tmp ─────────────────────────────────────────────────
        Some(Command::Tmp(cmd)) => match cmd {
            TmpCommand::List { min_age_minutes } => cli::tmp_list(min_age_minutes),
            TmpCommand::Clean {
                min_age_minutes,
                dry_run,
                yes,
            } => cli::tmp_clean(min_age_minutes, dry_run, yes),
        },

        // ── Session ─────────────────────────────────────────────
        Some(Command::Session(cmd)) => match cmd {
            SessionCommand::List {
                query,
                limit,
                offset,
                format,
            } => cli::session_list(query, limit, offset, format),
            SessionCommand::Show {
                session_id,
                message_id,
                format,
            } => cli::session_show(&session_id, message_id.as_deref(), format),
            SessionCommand::Search {
                query,
                field,
                role,
                session,
                workspace,
                limit,
                offset,
                context,
                case_sensitive,
                format,
            } => cli::session_search(
                &query,
                field.as_deref().unwrap_or(&[]),
                &role,
                session.as_deref(),
                workspace.as_deref(),
                limit,
                offset,
                context,
                case_sensitive,
                format,
            ),
            SessionCommand::Prune {
                older_than_days,
                yes,
            } => cli::session_prune(older_than_days, yes),
        },

        // ── Tool output dump ────────────────────────────────────
        Some(Command::ToolOutput { id }) => cli::print_tool_output(&id),
    }
}

// ── Frontend entry points (feature-gated) ────────────────────────────

#[cfg(feature = "tui")]
async fn default_action() -> Result<()> {
    tidev_tui::run().await
}

#[cfg(not(feature = "tui"))]
async fn default_action() -> Result<()> {
    anyhow::bail!(
        "`tidev` with no subcommand defaults to `tidev tui`, \
         but this build was compiled without the `tui` feature"
    )
}

#[cfg(feature = "tui")]
async fn run_tui() -> Result<()> {
    tidev_tui::run().await
}

#[cfg(not(feature = "tui"))]
async fn run_tui() -> Result<()> {
    anyhow::bail!(
        "the `tui` subcommand is not enabled in this build \
         (compiled without the `tui` feature)"
    )
}

#[cfg(feature = "acp")]
async fn run_acp() -> Result<()> {
    tidev_acp::run_acp_agent().await
}

#[cfg(not(feature = "acp"))]
async fn run_acp() -> Result<()> {
    anyhow::bail!(
        "the `acp` subcommand is not enabled in this build \
         (compiled without the `acp` feature)"
    )
}

#[cfg(feature = "web")]
async fn run_web(host: String, port: u16, workspace: Option<PathBuf>) -> Result<()> {
    tidev_web::run(tidev_web::WebOptions {
        host,
        port,
        workspace,
    })
    .await
}

#[cfg(not(feature = "web"))]
async fn run_web(_host: String, _port: u16, _workspace: Option<PathBuf>) -> Result<()> {
    anyhow::bail!(
        "the `web` subcommand is not enabled in this build \
         (compiled without the `web` feature)"
    )
}
// ── Export handler (kept from the original) ──────────────────────────

/// Export one or more sessions in the requested format.
fn run_export(
    session: Vec<String>,
    all: bool,
    format: ExportFormat,
    output: Option<PathBuf>,
    yes: bool,
) -> Result<()> {
    if session.is_empty() && !all {
        anyhow::bail!("Specify at least one --session <UUID> or --all to export all sessions");
    }

    let paths = tidev_config::paths::ConfigPaths::discover()?;
    let database = tidev_storage::database::Database::open(&paths.database_file)
        .context("failed to open database")?;
    let store = database.create_store()?;

    let session_ids: Vec<Uuid> = if all {
        store
            .list_sessions(i64::MAX, 0)?
            .into_iter()
            .map(|s| s.session_id)
            .collect()
    } else {
        session
            .into_iter()
            .map(|s| Uuid::parse_str(&s).with_context(|| format!("invalid session UUID: {s}")))
            .collect::<Result<Vec<_>>>()?
    };

    if session_ids.is_empty() {
        anyhow::bail!("No sessions to export");
    }

    let output = output.unwrap_or_else(|| match format {
        ExportFormat::Sqlite => PathBuf::from("./tidev-export.db"),
        ExportFormat::Jsonl => PathBuf::from("./tidev-export.jsonl"),
    });

    if output.exists()
        && !yes
        && !cli::confirm_action(&format!(
            "Overwrite existing export file '{}'",
            output.display()
        ))?
    {
        println!("Export cancelled.");
        return Ok(());
    }

    match format {
        ExportFormat::Sqlite => {
            store.export_to_sqlite(&session_ids, &output)?;
            eprintln!(
                "Exported {} session(s) to {}",
                session_ids.len(),
                output.display()
            );
        }
        ExportFormat::Jsonl => {
            let message_count = store.export_to_jsonl(&session_ids, &output)?;
            eprintln!(
                "Exported {} session(s) and {} message(s) to {}",
                session_ids.len(),
                message_count,
                output.display()
            );
        }
    }
    Ok(())
}
