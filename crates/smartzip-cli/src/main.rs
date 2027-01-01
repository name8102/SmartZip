mod bridge;
mod database;
mod grouping;
mod integrity;
mod names;
mod pipes;
mod presets;
mod render;
mod service;
mod session;
mod stream;
mod write;
use render::*;
mod commands;
use commands::*;
mod bootstrap;
use bootstrap::*;
mod command_requests;
use async_trait::async_trait;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use command_requests::{DetectCommand, ExtractCommand, ListCommand, TestCommand};
use smartzip_archive::BackendRouter;
use smartzip_core::{EncodingMode, TaskEvent};
use smartzip_db::{password::PasswordRepository, SmartZipDb};
use smartzip_engine::{
    EmbeddedSelectionChoice, EncodingConfirmationChoice, ExtractWorkflowRequest,
    FileAwareDetectResult, InspectRequest, InteractiveEmbeddedPrompter,
    InteractiveEncodingPrompter, InteractiveOutputPrompter, InteractivePasswordPrompter,
    ListArchiveRequest, OutputCollisionStrategy, SmartZipEngine,
};
use smartzip_passwords::{PasswordCandidateRequest, PasswordService};
use smartzip_platform::PlatformPaths;
use smartzip_scanner::{Confidence, ScanMode, ScannerConfig};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Parser)]
#[command(name = "smartzip", version)]
#[command(about = "SmartZip cross-platform archive helper")]
struct Cli {
    /// Apply a named preset between global configuration and explicit arguments.
    #[arg(long, global = true)]
    preset: Option<String>,
    /// Path to database file. Defaults to the platform data directory if not set.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Open an existing group-writable Unix database without changing ownership or mode.
    #[arg(long, requires = "db", conflicts_with = "stateless")]
    shared_db: bool,

    /// Path to the TOML configuration.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Ignore external TOML (does not disable state).
    #[arg(long, global = true, conflicts_with = "config")]
    no_config: bool,
    /// Do not read or write persistent runtime state.
    #[arg(long, global = true)]
    stateless: bool,
    #[arg(long = "set", global = true)]
    runtime_set: Vec<String>,
    #[arg(long, global = true)]
    no_recursive: bool,
    #[arg(long, global = true)]
    explain: bool,

    /// Print router warnings and route diagnostics.
    #[arg(long)]
    verbose_routing: bool,

    #[command(flatten)]
    safety: SafetyOptions,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, clap::Args)]
struct SafetyOptions {
    /// Maximum stored password candidates (0 = unlimited; manual passwords are tried first).
    #[arg(long, global = true, default_value_t = smartzip_config::DEFAULT_PASSWORD_LIMIT)]
    password_limit: usize,

    /// Maximum total output entries, including directories and nested outputs (0 = unlimited).
    #[arg(long, global = true)]
    max_files: Option<u64>,
    /// Maximum cumulative output bytes (0 = unlimited except pipes: 8 GiB).
    #[arg(long, global = true)]
    max_output_bytes: Option<u64>,
    /// Minimum free disk space (0 disables capacity queries).
    #[arg(long, global = true)]
    min_free_bytes: Option<u64>,
    #[arg(long, global = true)]
    max_nested_candidates: Option<usize>,
    /// Disable all prompts, even when stdin is a terminal.
    #[arg(long, global = true)]
    non_interactive: bool,
    /// Existing output policy. Ask becomes skip without an interactive terminal.
    #[arg(long, global = true, value_enum, default_value_t = ConflictArg::Ask)]
    on_conflict: ConflictArg,
    /// Suspicious names policy. Ask becomes skip without an interactive terminal.
    #[arg(long, global = true, value_enum, default_value_t = SuspiciousEncodingArg::Ask)]
    suspicious_encoding: SuspiciousEncodingArg,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum ConflictArg {
    Ask,
    Skip,
    Overwrite,
    Rename,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum SuspiciousEncodingArg {
    Ask,
    Skip,
    Accept,
}

#[derive(Debug)]
struct CommandExit(i32);
impl std::fmt::Display for CommandExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command exited with {}", self.0)
    }
}
impl std::error::Error for CommandExit {}
fn command_exit(code: i32) -> Result<(), Box<dyn std::error::Error>> {
    if code == 0 {
        Ok(())
    } else {
        Err(Box::new(CommandExit(code)))
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum EmbeddedModeArg {
    #[default]
    Auto,
    Ask,
    Largest,
    Aggressive,
    All,
    Ignore,
}

impl From<EmbeddedModeArg> for smartzip_core::EmbeddedScanMode {
    fn from(value: EmbeddedModeArg) -> Self {
        match value {
            EmbeddedModeArg::Auto => Self::Auto,
            EmbeddedModeArg::Ask => Self::Ask,
            EmbeddedModeArg::Largest => Self::Largest,
            EmbeddedModeArg::Aggressive => Self::Aggressive,
            EmbeddedModeArg::All => Self::All,
            EmbeddedModeArg::Ignore => Self::Ignore,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Checksums, selected and recursive archive checks, and data recovery.
    Integrity(integrity::Request),
    /// List presets, save one JSON preset from stdin, or remove a stored preset.
    Presets {
        /// Read only the portable presets in --db, ignoring host configuration.
        #[arg(long, conflicts_with_all=["put","remove"])]
        shared: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, conflicts_with = "remove")]
        put: Option<String>,
        #[arg(long)]
        remove: Option<String>,
    },
    /// Create an archive, separately per input, or grouped by directory.
    #[command(visible_aliases=["a","create"])]
    Write(write::Create),
    /// Apply changes to an existing archive as one verified save.
    #[command(visible_alias = "u")]
    Update(write::Update),
    /// Recompress or change the archive format.
    Convert(write::Convert),
    /// Export a JSON member list with stable original indices.
    Manifest(write::Manifest),
    /// Compare verified uncompressed contents by name, including duplicates.
    Compare(write::Compare),
    /// Restore a volume group from a retained save journal.
    RecoverWrite { directory: PathBuf },

    /// Inspect or edit configuration without accessing archives, databases or backends.
    #[command(subcommand)]
    Config(ConfigCmd),

    /// Diagnose backend availability, versions, capabilities and database location.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Inspect archive format, encoding, embedded findings, and password requirements.
    #[command(visible_alias = "d")]
    Detect(DetectCommand),

    /// List archive entries using shared password and encoding resolution.
    #[command(visible_alias = "l")]
    List(ListCommand),

    /// Write one verified archive member to stdout, without any text.
    #[command(visible_alias = "p")]
    Cat(pipes::Cat),

    /// Test archive groups and diagnose damaged volumes (exit: 0 all intact, 1 none, 2 mixed, 130 cancelled; argument errors also use 2).
    #[command(visible_alias = "t")]
    Test(TestCommand),

    /// Extract archives, optionally with nested scanning.
    #[command(visible_alias = "x")]
    Extract(ExtractCommand),

    /// Preview archive entry names under several encodings.
    #[command(name = "enc")]
    EncodingPreview {
        path: PathBuf,
        #[command(flatten)]
        preview: names::Preview,
        #[arg(long)]
        json: bool,
    },

    /// Open a scoped archive session on stdin (NDJSON and framed binary output).
    Session {
        /// Consult the same configured private database as the desktop.
        #[arg(long)]
        default_db: bool,
    },
    /// Non-interactive archive request on stdin.
    Service {
        /// A single JSON line followed by p (pause), r (resume) or c (cancel).
        #[arg(long)]
        controlled: bool,
    },
    /// Manage passwords and archive memory using one JSON request on stdin.
    Library,
    /// Exchange incremental archive memory with a local FileFlux adapter.
    SyncBridge {
        #[arg(value_enum)]
        role: bridge::Role,
    },

    /// Save a private consistent snapshot, including committed WAL data.
    Backup(database::Output),
    /// Copy and upgrade --db SOURCE offline. Does not activate or delete either file.
    Migrate {
        #[command(flatten)]
        output: database::Output,
        /// Confirm this replaces the original on this device, not a second live replica.
        #[arg(long, required = true)]
        same_device: bool,
    },

    /// Manage password database.
    #[command(subcommand, visible_alias = "pw")]
    Password(PasswordCmd),

    /// Inspect recorded task history. Defaults to recent tasks.
    #[command(visible_alias = "hist")]
    History {
        #[command(subcommand)]
        command: Option<HistoryCmd>,
    },
}

impl Command {
    fn json_output(&self) -> bool {
        match self {
            Self::Session { .. } | Self::Service { .. } => true,
            Self::Backup(out) | Self::Migrate { output: out, .. } => out.json,
            Self::Integrity(request) => request.json,
            Self::Write(_)
            | Self::Update(_)
            | Self::Convert(_)
            | Self::Manifest(_)
            | Self::Compare(_) => write::json(self),
            Self::Presets { json, .. }
            | Self::Doctor { json }
            | Self::EncodingPreview { json, .. } => *json,
            Self::Detect(request) => request.json,
            Self::List(request) => request.json,
            Self::Test(request) => request.json,
            Self::Extract(request) => request.json,
            _ => false,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ConfigCmd {
    Path,
    Init {
        #[arg(long)]
        full: bool,
    },
    Show {
        #[arg(long)]
        defaults: bool,
        #[arg(long)]
        effective: bool,
        #[arg(long)]
        sources: bool,
    },
    Get {
        key: String,
        #[arg(long)]
        sources: bool,
    },
    Set {
        key: String,
        value: String,
    },
    Unset {
        key: String,
    },
    Check,
}

#[derive(Debug, Subcommand)]
enum PasswordCmd {
    /// List masked library records with statistics.
    List {
        #[arg(long)]
        json: bool,
        /// Include the actual values in the requested output.
        #[arg(long)]
        reveal: bool,
        /// Only show top N passwords.
        #[arg(long, default_value = "50")]
        limit: usize,
    },

    /// Add one known password from stdin (hidden when using a terminal).
    Add {
        // Consume the legacy positional argument only to reject it without
        // clap printing its value in the error or generated usage.
        #[arg(hide = true)]
        legacy_value: Option<std::ffi::OsString>,
        /// Source label for this password (e.g. "manual", "import").
        #[arg(long, default_value = "manual")]
        source: String,
        /// Pin this password so it always ranks at top.
        #[arg(long)]
        pin: bool,
    },

    /// Remove a password by id.
    Remove { id: i64 },

    /// Import passwords from a text file (one per line).
    Import {
        path: PathBuf,
        #[arg(long, default_value = "import")]
        source: String,
    },

    /// Export passwords to a text file.
    Export {
        #[arg(long)]
        path: Option<PathBuf>,
    },

    /// Remove low-value passwords (long-failed, unused, over limit).
    Cleanup {
        /// Keep at most this many passwords.
        #[arg(long, default_value = "500")]
        max_passwords: usize,
        /// Disable passwords that have not been used successfully in N days.
        #[arg(long)]
        stale_days: Option<u64>,
        /// Also apply cleanup, not just preview.
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HistoryCmd {
    /// Search synchronized activity or the last successful extraction of each archive.
    Recent {
        #[arg(long)]
        json: bool,
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u32).range(1..=10000))]
        limit: u32,
        #[arg(long, default_value_t = 0)]
        offset: u32,
        #[arg(long, default_value = "")]
        search: String,
        #[arg(long, default_value = "")]
        status: String,
        #[arg(long)]
        local: bool,
        #[arg(long)]
        archives: bool,
    },
    /// List recent tasks (operations), newest first.
    Tasks {
        #[arg(long)]
        json: bool,
        /// Show at most this many tasks.
        #[arg(long, default_value = "20")]
        limit: usize,
    },

    /// List recent per-file extraction actions, newest first.
    Files {
        #[arg(long)]
        json: bool,
        /// Show at most this many rows.
        #[arg(long, default_value = "50")]
        limit: usize,
        /// Filter by status (e.g. extracted / skipped / failed).
        #[arg(long)]
        status: Option<String>,
        /// Filter by reason (e.g. duplicate / wrong_password / password_required).
        #[arg(long)]
        reason: Option<String>,
    },

    /// Clear finished task logs, or only long-term archive memory.
    Clear {
        #[arg(
            long,
            help = "Clear archive fingerprints and password associations, not tasks or passwords"
        )]
        archives: bool,
    },

    /// Show a single task: its event timeline plus every file action logged.
    Show {
        task_id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum ConfidenceArg {
    Low,
    #[default]
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum DiagnoseArg {
    #[default]
    Auto,
    Off,
}

impl From<ConfidenceArg> for Confidence {
    fn from(value: ConfidenceArg) -> Self {
        match value {
            ConfidenceArg::Low => Self::Low,
            ConfidenceArg::Medium => Self::Medium,
            ConfidenceArg::High => Self::High,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum LayoutPolicyArg {
    #[default]
    Conservative,
    Smart,
    Raw,
    FlatSingle,
}

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum SingleRootNameArg {
    #[default]
    Auto,
    Archive,
    Inner,
    PreserveBoth,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).expect("clap validated arguments");
    let library = matches!(cli.command, Command::Library);
    let json = cli.command.json_output() && !pipes::binary(&cli.command);
    let mut events = stream::Events::for_command(&cli.command);
    if let Err(error) = run(cli, &matches, &mut events).await {
        if let Some(exit) = error.downcast_ref::<CommandExit>() {
            return std::process::ExitCode::from(exit.0 as u8);
        }
        let cancelled = matches!(
            error.downcast_ref::<smartzip_core::SmartZipError>(),
            Some(smartzip_core::SmartZipError::Cancelled)
        );
        let code = if cancelled { 130 } else { 1 };
        if let Some(sink) = events {
            sink.failure(error.as_ref(), code);
        } else if library {
            println!(
                "{}",
                serde_json::json!({"ok":false,"error":error.to_string()})
            );
        } else if json {
            println!(
                "{}",
                serde_json::json!({"schema_version": 1, "command":matches.subcommand_name(),"status": if cancelled { "cancelled" } else { "failed" }, "exit_code": code, "error": error.to_string(),"category":error.downcast_ref::<smartzip_core::SmartZipError>().map(|e|e.category()), "payloads":stream::payloads(error.as_ref())})
            );
        } else {
            eprintln!("error: {error}");
        }
        return std::process::ExitCode::from(code as u8);
    }
    std::process::ExitCode::SUCCESS
}

async fn run(
    mut cli: Cli,
    matches: &clap::ArgMatches,
    events: &mut Option<stream::Events>,
) -> Result<(), Box<dyn std::error::Error>> {
    if matches!(cli.command, Command::Backup(_) | Command::Migrate { .. }) {
        return database::run(&cli);
    }
    pipes::check_secret_arguments(&cli.command)?;
    pipes::redirect_extract(&mut cli.command, matches)?;
    if let Command::Cat(request) = &mut cli.command {
        if cli.explain
            || cli.preset.is_some()
            || cli.config.is_some()
            || !cli.runtime_set.is_empty()
        {
            return Err(
                "cat is stateless and does not accept --config, --set, --explain or --preset"
                    .into(),
            );
        }
        return pipes::cat(request, cli.safety.max_output_bytes).await;
    }
    if let Command::Presets { shared: true, .. } = &cli.command {
        if !cli.no_config || cli.stateless {
            return Err("shared presets require --no-config and --db".into());
        }
        return presets::shared(
            &cli.command,
            cli.db.as_deref().ok_or("missing --db")?,
            cli.shared_db,
        );
    }
    if let Command::Integrity(request) = &cli.command {
        return integrity::run(request, cli.safety.max_output_bytes).await;
    }
    if matches!(
        cli.command,
        Command::Write(_)
            | Command::Update(_)
            | Command::Convert(_)
            | Command::Manifest(_)
            | Command::Compare(_)
            | Command::RecoverWrite { .. }
    ) {
        if let Some(name) = cli.preset.clone() {
            let (selected, _) = config_selection(&cli)?;
            let mut resolved = smartzip_config::ResolvedConfig::load(selected.as_deref())?;
            let preset = resolved.apply_preset(&name, smartzip_config::PresetAction::Create)?;
            write::apply_preset(&mut cli.command, &preset)?;
        }
        return write::run(&cli.command, cli.explain, cli.safety.max_output_bytes).await;
    }
    if let Command::Session { default_db } = cli.command {
        return Ok(session::run(session::Memory::open(&cli, default_db)?).await?);
    }
    if let Command::Service { controlled } = cli.command {
        let request = service::read(controlled)?;
        // Volume validation can fail before an engine task is even created.
        // Use the requested framing for *every* exit, including setup errors.
        if request.events {
            *events = Some(stream::Events {
                command: "extract",
                binary: false,
            });
        }
        if controlled && (!request.events || request.op != smartzip_sdk::Operation::Extract) {
            return Err("controlled service requires extraction with events".into());
        }
        if request.op == smartzip_sdk::Operation::Groups {
            return service::groups(request);
        }
        let (cancellation, signal) = watch_interrupt();
        let result = service::run(
            request,
            cli.db,
            cli.stateless,
            cli.shared_db,
            controlled,
            cancellation,
        )
        .await;
        signal.abort();
        return result;
    }
    let (selected, default_path) = config_selection(&cli)?;
    if let Command::Config(command) = &cli.command {
        return config_command(command, selected.as_deref(), &default_path);
    }
    let mut resolved = smartzip_config::ResolvedConfig::load(selected.as_deref())?;
    if let Command::Presets { put, remove, .. } = &cli.command {
        if cli.no_config && (put.is_some() || remove.is_some()) {
            return Err("cannot modify presets with --no-config".into());
        }
        return presets::run(
            &cli.command,
            &resolved,
            selected.as_deref().unwrap_or(&default_path),
        );
    }
    if let Some(name) = &cli.preset {
        if !matches!(&cli.command, Command::Extract(_)) {
            return Err("--preset requires a create or extract operation".into());
        }
        resolved.apply_preset(name, smartzip_config::PresetAction::Extract)?;
    }
    apply_cli_overrides(&cli, matches, &mut resolved)?;
    pipes::configure(&cli, &mut resolved)?;
    let policy = smartzip_engine::CompiledRunPolicy::compile(resolved)?;
    let c = policy.values();
    if cli.explain {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({"schema_version": 1, "configuration": policy.resolved(), "inactive": policy.resolved().explanation(), "stages": policy.stage_plan(), "dynamic_content": "unknown_until_run", "root_archives": "keep", "transaction": "staged"})
            )?
        );
        return Ok(());
    }
    if c.interaction.mode == smartzip_config::InteractionMode::Always {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return Err("interaction.mode=always requires an interactive terminal".into());
        }
    }
    let db_path = c.state.database.clone();
    if !matches!(
        policy.values().logging.level,
        smartzip_config::LogLevel::Off | smartzip_config::LogLevel::Error
    ) {
        for diagnostic in &policy.resolved().diagnostics {
            eprintln!("configuration: {diagnostic}");
        }
    }
    // Management commands don't require discovering or starting archive backends.
    if let Command::Password(command) = &cli.command {
        if !policy.reads_state()
            || !policy.writes_state()
                && !matches!(
                    command,
                    PasswordCmd::List { .. }
                        | PasswordCmd::Export { .. }
                        | PasswordCmd::Cleanup { apply: false, .. }
                )
        {
            return Err("password command forbidden by state.mode".into());
        }
    }
    match cli.command {
        Command::Library | Command::SyncBridge { .. } => {
            if !policy.writes_state() {
                return Err("management command requires writable state".into());
            }
            let db = open_state_db(cli.shared_db, db_path, policy.values().state.mode)?;
            return match cli.command {
                Command::SyncBridge { role } => bridge::run(
                    db,
                    role,
                    (!cli.no_config).then(|| selected.unwrap_or(default_path)),
                ),
                _ => bridge::library(&db),
            };
        }
        Command::Password(command) => {
            let db = open_state_db(cli.shared_db, db_path, policy.values().state.mode)?;
            return password(&db, command);
        }
        Command::History { command } => {
            if !policy.reads_state() {
                return Err("history unavailable with state.mode=off".into());
            }
            let db = open_state_db(cli.shared_db, db_path, policy.values().state.mode)?;
            return history(
                &db,
                command.unwrap_or(HistoryCmd::Tasks {
                    json: false,
                    limit: 20,
                }),
            );
        }
        _ => {}
    }
    let verbose_routing = cli.verbose_routing;
    let (cancellation, signal) = watch_interrupt();
    let backend = BackendRouter::native()?.with_rar_diagnostics();
    let _spool = pipes::prepare(&mut cli.command, cancellation.clone()).await?;
    let run =
        |json: bool, events: bool, dry_run: bool| -> Result<Run<'_>, Box<dyn std::error::Error>> {
            Ok(Run {
                backend: &backend,
                policy: &policy,
                verbose_routing,
                cancellation: cancellation.clone(),
                db: if dry_run {
                    None
                } else {
                    open_task_db(cli.shared_db, db_path.clone(), &policy)?
                },
                json: json || events,
                events,
            })
        };
    let result = match cli.command {
        Command::Doctor { json } => {
            let db_path = if let Some(path) = db_path {
                path
            } else {
                PlatformPaths::try_new()?.db_path()
            };
            let adapters = backend.diagnostics();
            let healthy = adapters
                .iter()
                .any(|a| a["family"] == "7z" && a["version"].is_string());
            let result = serde_json::json!({"schema_version": 1, "version": env!("CARGO_PKG_VERSION"), "database": db_path,
                "backends": adapters, "warnings": [], "status": if healthy { "completed" } else { "failed" },
                "exit_code": if healthy { 0 } else { 1 }, "extraction_limits": policy.values().limits, "scan_default_bytes": ScannerConfig::default().max_scan_bytes,
                "scan_hard_limit_bytes": null, "root_scan_strategy": "bounded_metadata_scan_to_eof"});
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!(
                    "SmartZip {}\nDatabase: {}",
                    env!("CARGO_PKG_VERSION"),
                    db_path.display()
                );
                for adapter in &adapters {
                    println!(
                        "{}: {} ({}) {}",
                        adapter["id"], adapter["version"], adapter["family"], adapter["library"]
                    );
                }
                if !healthy {
                    eprintln!(
                        "7-Zip backend missing or unusable; install the bundled 7-Zip library"
                    );
                }
            }
            command_exit(if healthy { 0 } else { 1 })
        }
        Command::Detect(x) if x.parts => print_parts(x.path, x.json || x.io.events, x.io.events),
        Command::Detect(x) => {
            run(x.json, x.io.events, false)?
                .detect(
                    InspectRequest {
                        path: x.path,
                        scanner: ScannerConfig {
                            min_confidence: x.min_confidence.into(),
                            ..scanner_config(x.deep, x.max_scan_bytes)
                        },
                    },
                    x.volumes,
                )
                .await
        }
        Command::List(x) => {
            run(x.json, x.io.events, false)?
                .list_archive(
                    ListArchiveRequest {
                        path: x.path,
                        scanner: ScannerConfig {
                            min_confidence: x.min_confidence.into(),
                            ..scanner_config(x.deep, x.max_scan_bytes)
                        },
                        encoding_mode: x.names.mode(policy.encoding(), 1)?,
                        password_candidates: PasswordCandidateRequest {
                            manual: x.password,
                            include_empty: !x.no_empty,
                        },
                    },
                    x.payload,
                    x.pick_encoding,
                    x.volumes,
                )
                .await
        }
        Command::Test(x) => {
            run(x.json, x.io.events, false)?
                .test_archives(
                    smartzip_engine::TestWorkflowRequest {
                        encoding: x.names.mode(policy.encoding(), x.paths.len())?,
                        paths: x.paths,
                        scanner: ScannerConfig {
                            min_confidence: x.min_confidence.into(),
                            ..scanner_config(x.deep, x.max_scan_bytes)
                        },
                        password_candidates: PasswordCandidateRequest {
                            manual: x.password,
                            include_empty: !x.no_empty,
                        },
                        diagnose: match x.diagnose {
                            DiagnoseArg::Auto => smartzip_engine::DiagnoseMode::Auto,
                            DiagnoseArg::Off => smartzip_engine::DiagnoseMode::Off,
                        },
                        diagnostic_timeout: x
                            .diagnostic_timeout
                            .map(std::time::Duration::from_secs),
                        control: smartzip_archive::diagnostic::DiagnosticControl::with_cancellation(
                            cancellation.clone(),
                        ),
                    },
                    x.no_history,
                    x.volumes,
                )
                .await
        }
        Command::Extract(x) => {
            if matches!(
                x.planning.destination,
                command_requests::DestinationArg::Beside
            ) && x.output.is_some()
            {
                return Err("beside conflicts with an explicit output directory".into());
            }
            let engine = SmartZipEngine::default()
                .with_payload(x.payload)
                .with_catalog_id(x.catalog_id)
                .with_plan_options(x.planning.into_options(x.members, policy.values())?)
                .with_incomplete_retention(!x.discard_incomplete)
                .with_manifest(x.manifest)
                .with_parts(&x.paths, x.volumes)?;
            let mut request = ExtractWorkflowRequest::from_inputs(
                x.paths,
                x.output,
                PasswordCandidateRequest {
                    manual: x.password,
                    include_empty: !x.no_empty,
                },
                x.force,
            )?;
            request.encoding_mode = x.names.mode(policy.encoding(), request.inputs.len())?;
            request.scanner = scanner_config(x.deep, x.max_scan_bytes);
            request.embedded_scan_mode = x.embedded.into();
            run(x.json, x.io.events, x.dry_run)?
                .extract(
                    engine,
                    request,
                    ExtractMode::Interactive {
                        pick_encoding: x.pick_encoding,
                        dry_run: x.dry_run,
                    },
                )
                .await
        }
        Command::EncodingPreview {
            path,
            preview,
            json,
        } => {
            let db = open_task_db(cli.shared_db, db_path, &policy)?;
            preview_encodings(
                &backend,
                db.as_ref(),
                &policy,
                path,
                preview,
                json,
                verbose_routing,
                cancellation.clone(),
            )
            .await
        }
        Command::Write(_)
        | Command::Update(_)
        | Command::Convert(_)
        | Command::Manifest(_)
        | Command::Compare(_)
        | Command::RecoverWrite { .. }
        | Command::Presets { .. }
        | Command::Cat(_)
        | Command::Integrity(_)
        | Command::Session { .. }
        | Command::Service { .. }
        | Command::SyncBridge { .. }
        | Command::Library
        | Command::Backup(_)
        | Command::Migrate { .. }
        | Command::Config(_)
        | Command::Password(_)
        | Command::History { .. } => {
            unreachable!("handled before creating backends")
        }
    };
    signal.abort();
    result
}

fn watch_interrupt() -> (
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let cancellation = tokio_util::sync::CancellationToken::new();
    let signal_token = cancellation.clone();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_token.cancel();
        }
    });
    (cancellation, signal)
}

fn task_listener(
    json: bool,
    verbose: bool,
    policy: &smartzip_engine::CompiledRunPolicy,
) -> Option<smartzip_engine::TaskEventListener> {
    use smartzip_config::LogLevel;
    let level = policy.values().logging.level;
    if level == LogLevel::Off {
        return None;
    }
    let listener = routing_listener(json, verbose || level == LogLevel::Debug)?;
    Some(Arc::new(move |event| {
        let required = match event.kind {
            smartzip_core::TaskEventKind::Failed { .. } => 1,
            smartzip_core::TaskEventKind::Warning { .. } => 2,
            _ => 3,
        };
        let allowed = match level {
            LogLevel::Off => 0,
            LogLevel::Error => 1,
            LogLevel::Warn => 2,
            LogLevel::Info | LogLevel::Debug => 3,
        };
        if required <= allowed {
            listener(event);
        }
    }))
}

fn routing_listener(
    json: bool,
    verbose_routing: bool,
) -> Option<smartzip_engine::TaskEventListener> {
    (!json).then(|| {
        std::sync::Arc::new(move |event: &smartzip_core::TaskEvent| {
            render_extract_event(event, verbose_routing)
        }) as smartzip_engine::TaskEventListener
    })
}

async fn preview_encodings(
    backend: &BackendRouter,
    db: Option<&SmartZipDb>,
    policy: &smartzip_engine::CompiledRunPolicy,
    path: PathBuf,
    preview: names::Preview,
    json: bool,
    verbose_routing: bool,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    // Resolve input, volumes and access once. Encoding variants are views of
    // that catalog, not independent archive operations.
    let mut resolved = policy.resolved().clone();
    resolved.values.extraction.encoding.mode = "backend".into();
    let listing_policy = smartzip_engine::CompiledRunPolicy::compile(resolved)?;
    let engine = SmartZipEngine::default()
        .with_payload(preview.payload.clone())
        .with_cancellation_token(cancellation.clone())
        .with_run_policy(listing_policy);
    let mut services = policy.services(db.map(SmartZipDb::connection));
    services.history = None;
    if let Some(store) = &mut services.known {
        store.writable = false;
    }
    let recorder = services.stores();
    let control = StdinLock::configured(cancellation.clone(), policy, json);
    let prompt = StdinPrompter {
        lock: control.clone(),
    };
    let listing = engine
        .open_archive(
            backend,
            &services.passwords,
            ListArchiveRequest {
                path,
                scanner: ScannerConfig::default(),
                encoding_mode: EncodingMode::Auto,
                password_candidates: PasswordCandidateRequest {
                    manual: preview.password()?.into_iter().collect(),
                    include_empty: true,
                },
            },
            smartzip_engine::ExtractInteraction {
                password: control
                    .interactive
                    .then_some(&prompt as &dyn InteractivePasswordPrompter),
                ..Default::default()
            },
            task_listener(json, verbose_routing, policy),
            services
                .has_stores()
                .then_some(&recorder as &dyn smartzip_engine::history::TaskHistoryRecorder),
        )
        .await?;
    if cancellation.is_cancelled() {
        return Err(smartzip_core::SmartZipError::Cancelled.into());
    }
    preview.render(&listing.catalog, json)
}

fn password(db: &SmartZipDb, cmd: PasswordCmd) -> Result<(), Box<dyn std::error::Error>> {
    let repo = PasswordRepository::new(db.connection());
    let service = PasswordService::new(repo);

    match cmd {
        PasswordCmd::List {
            json,
            limit,
            reveal,
        } => {
            let repo = PasswordRepository::new(db.connection());
            let mut passwords = repo.ranked_candidates(limit)?;
            if !reveal {
                for row in &mut passwords {
                    row.value = "••••••••".into();
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&passwords)?);
            } else if passwords.is_empty() {
                println!("No passwords in database.");
            } else {
                println!(
                    "{:>6} {:>2} {:>4} {:20} {:30}",
                    "id", "P", "ok", "last_ok", "value"
                );
                for p in &passwords {
                    let value = if p.value.len() > 30 {
                        format!("{}...", p.value.chars().take(27).collect::<String>())
                    } else {
                        p.value.clone()
                    };
                    println!(
                        "{:>6} {:>2} {:>4} {:20} {}",
                        p.id,
                        if p.pinned { "*" } else { "" },
                        p.success_count,
                        p.last_success_at.as_deref().unwrap_or("-"),
                        value
                    );
                }
            }
        }
        PasswordCmd::Add { source, pin, .. } => {
            let cancel = tokio_util::sync::CancellationToken::new();
            let signal = cancel.clone();
            let task = tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    signal.cancel();
                }
            });
            let value = pipes::required_password(&cancel);
            task.abort();
            let password = value?;
            if password.len() > 16384 || source.len() > 512 || password.contains(['\r', '\n', '\0'])
            {
                return Err("invalid library value or source".into());
            }
            let id = service.add_password(&password, &source, pin)?;
            println!("added password id={id}");
        }
        PasswordCmd::Remove { id } => {
            let repo = PasswordRepository::new(db.connection());
            repo.delete(id)?;
            println!("removed password id={id}");
        }
        PasswordCmd::Import { path, source } => {
            let reader = std::io::BufReader::new(std::fs::File::open(&path)?);
            let count = PasswordRepository::new(db.connection()).import_lines(reader, &source)?;
            println!("imported {count} password(s) from {}", path.display());
        }
        PasswordCmd::Export { path } => {
            let repo = PasswordRepository::new(db.connection());
            let out_path = if let Some(path) = path {
                path
            } else {
                let paths = PlatformPaths::try_new()?;
                std::fs::create_dir_all(&paths.data_dir)?;
                paths.password_export_path()
            };
            let count = repo.export_lines(&out_path)?;
            println!("exported {count} password(s) to {}", out_path.display());
        }
        PasswordCmd::Cleanup {
            max_passwords,
            stale_days,
            apply,
        } => {
            let repo = PasswordRepository::new(db.connection());
            let all = repo.ranked_candidates(usize::MAX)?;
            let mut to_disable = Vec::new();

            for (idx, p) in all.iter().enumerate() {
                if idx >= max_passwords && !p.pinned {
                    to_disable.push(p.id);
                }
            }

            if let Some(days) = stale_days {
                let cutoff = chrono::Utc::now() - chrono::Duration::days(days as i64);
                let cutoff_str = cutoff.format("%Y-%m-%d %H:%M:%S").to_string();
                let already_disabled: std::collections::HashSet<i64> =
                    to_disable.iter().copied().collect();
                for p in all
                    .iter()
                    .filter(|p| !p.pinned && !already_disabled.contains(&p.id))
                {
                    let stale = match &p.last_success_at {
                        Some(ts) => ts < &cutoff_str,
                        None => true,
                    };
                    if stale {
                        to_disable.push(p.id);
                    }
                }
            }

            if apply {
                repo.disable_many(&to_disable)?;
                println!("cleanup applied: {} disabled", to_disable.len());
            } else {
                println!(
                    "cleanup preview: {} would be disabled. Use --apply to execute.",
                    to_disable.len()
                );
            }
        }
    }

    Ok(())
}

fn history(db: &SmartZipDb, cmd: HistoryCmd) -> Result<(), Box<dyn std::error::Error>> {
    use smartzip_db::file_extractions::FileExtractionRepository;
    use smartzip_db::task::TaskRepository;
    use smartzip_db::task_event::TaskEventRepository;

    match cmd {
        HistoryCmd::Recent {
            json,
            limit,
            offset,
            search,
            status,
            local,
            archives,
        } => {
            use smartzip_db::history::{HistoryFilter, HistoryRepository};
            let records = HistoryRepository::new(db.connection()).search(
                HistoryFilter {
                    text: &search,
                    status: &status,
                    local_only: local,
                    archives,
                },
                limit as usize,
                offset as usize,
            )?;
            let rows = records.into_iter().map(|r| r.entry).collect::<Vec<_>>();
            if json {
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                for row in rows {
                    println!(
                        "{}  {}  {}  {}  {:?} → {:?}",
                        row.finished_at,
                        if row.local { "local" } else { &row.device },
                        row.kind,
                        row.status,
                        row.input_path.as_deref().unwrap_or("-"),
                        row.output_path.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        HistoryCmd::Clear { archives } => {
            let count =
                smartzip_db::history::HistoryRepository::new(db.connection()).clear(archives)?;
            println!(
                "removed {count} {}",
                if archives {
                    "archive memories"
                } else {
                    "finished tasks"
                }
            );
        }
        HistoryCmd::Tasks { limit, json } => {
            let tasks = TaskRepository::new(db.connection()).recent(limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tasks)?);
            } else if tasks.is_empty() {
                println!("No task history recorded.");
            } else {
                for t in &tasks {
                    println!(
                        "{}  {:<8} {:<9} {}  {}",
                        t.id,
                        t.kind,
                        t.status,
                        t.started_at,
                        t.output_path.as_deref().unwrap_or("-"),
                    );
                }
            }
        }
        HistoryCmd::Files {
            limit,
            json,
            status,
            reason,
        } => {
            let repo = FileExtractionRepository::new(db.connection());
            let rows = match (status.as_deref(), reason.as_deref()) {
                (Some(s), Some(r)) => repo.list_by_status_and_reason(s, r, limit)?,
                (Some(s), None) => repo.list_by_status(s, limit)?,
                (None, Some(r)) => repo.list_by_reason(r, limit)?,
                (None, None) => repo.recent(limit)?,
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("No file extraction history recorded.");
            } else {
                for r in &rows {
                    let offset = r.offset.map(|o| format!("@0x{o:X}")).unwrap_or_default();
                    let detail = match (&r.status, &r.reason) {
                        (s, Some(reason)) => format!("{s} ({reason})"),
                        (s, None) => s.clone(),
                    };
                    println!(
                        "{:<10} {} {}  enc={}  damaged={}  -> {}",
                        detail,
                        r.input_path,
                        offset,
                        r.encoding.as_deref().unwrap_or("-"),
                        r.damaged_volumes_json.as_deref().unwrap_or("-"),
                        r.output_path.as_deref().unwrap_or("-"),
                    );
                    print_history_test_report(r.test_report_json.as_deref());
                }
            }
        }
        HistoryCmd::Show { task_id, json } => {
            let task = TaskRepository::new(db.connection()).find_by_id(&task_id)?;
            let Some(task) = task else {
                return Err(format!("no task with id {task_id}").into());
            };
            let events = TaskEventRepository::new(db.connection()).list_by_task(&task_id)?;
            let files = FileExtractionRepository::new(db.connection()).list_by_task(&task_id)?;
            if json {
                let output = serde_json::json!({
                    "task": task,
                    "events": events,
                    "files": files,
                });
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                println!("Task {}", task.id);
                println!("  kind:      {}", task.kind);
                println!("  status:    {}", task.status);
                if let Some(output) = &task.output_path {
                    println!("  output:    {output}");
                }
                println!("  started:   {}", task.started_at);
                if let Some(finished) = &task.finished_at {
                    println!("  finished:  {finished}");
                }
                println!("  files:");
                for f in &files {
                    let detail = match &f.reason {
                        Some(reason) => format!("{} ({reason})", f.status),
                        None => f.status.clone(),
                    };
                    println!(
                        "    {:<10} {} -> {}",
                        detail,
                        f.input_path,
                        f.output_path.as_deref().unwrap_or("-"),
                    );
                    print_history_test_report(f.test_report_json.as_deref());
                }
                println!("  events:");
                for event in &events {
                    println!(
                        "    {}  [{}] {}: {}",
                        event.created_at, event.level, event.event_type, event.message,
                    );
                }
            }
        }
    }

    Ok(())
}

// ── Interactive password prompt via stdin ────────────────────────────────

/// Serializes access to stdin so only one interactive prompt reads at a time.
/// Prevents interleaved display when output-collision and password prompts
/// are both active concurrently (e.g. engine continues processing while an
/// output-collision prompt is pending, then a password prompt is triggered).
#[derive(Clone)]
struct StdinLock {
    gate: Arc<Mutex<()>>,
    cancellation: tokio_util::sync::CancellationToken,
    interactive: bool,
    conflict: smartzip_config::Conflict,
    encoding: smartzip_config::SuspiciousEncoding,
}
impl StdinLock {
    fn configured(
        cancellation: tokio_util::sync::CancellationToken,
        policy: &smartzip_engine::CompiledRunPolicy,
        json: bool,
    ) -> Self {
        let lock = Self {
            gate: Arc::new(Mutex::new(())),
            cancellation,
            interactive: false,
            conflict: policy.values().extraction.output.on_conflict,
            encoding: policy.values().extraction.encoding.on_suspicious,
        };
        lock.for_policy(policy, json)
    }

    fn for_policy(&self, policy: &smartzip_engine::CompiledRunPolicy, json: bool) -> Self {
        use std::io::IsTerminal;
        let c = policy.values();
        Self {
            gate: self.gate.clone(),
            cancellation: self.cancellation.clone(),
            interactive: !json
                && c.interaction.mode != smartzip_config::InteractionMode::Never
                && std::io::stdin().is_terminal(),
            conflict: c.extraction.output.on_conflict,
            encoding: c.extraction.encoding.on_suspicious,
        }
    }
}

/// A blocking prompt with bounded waits. Ctrl+C wakes the token; no stdin
/// worker remains blocked when the async workflow is cancelled.
fn terminal_line(control: &StdinLock, hidden: bool) -> Option<String> {
    if !control.interactive || control.cancellation.is_cancelled() {
        return None;
    }
    stdin_line(&control.cancellation, hidden, false)
}

fn stdin_line(
    cancellation: &tokio_util::sync::CancellationToken,
    hidden: bool,
    allow_eof: bool,
) -> Option<String> {
    #[cfg(unix)]
    {
        struct EchoGuard(Option<libc::termios>);
        impl Drop for EchoGuard {
            fn drop(&mut self) {
                if let Some(old) = &self.0 {
                    // SAFETY: stdin descriptor and saved termios remain valid.
                    unsafe {
                        libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, old);
                    }
                }
            }
        }
        let mut guard = EchoGuard(None);
        if hidden {
            let mut old = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: tcgetattr writes into allocated storage on success.
            if unsafe { libc::tcgetattr(libc::STDIN_FILENO, old.as_mut_ptr()) } != 0 {
                return None;
            }
            let old = unsafe { old.assume_init() };
            let mut quiet = old;
            quiet.c_lflag &= !libc::ECHO;
            if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &quiet) } != 0 {
                return None;
            }
            guard.0 = Some(old);
        }
        let mut bytes = Vec::new();
        loop {
            if cancellation.is_cancelled() {
                return None;
            }
            let mut descriptor = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll sees one live pollfd; read writes at most one byte.
            let ready = unsafe { libc::poll(&mut descriptor, 1, 50) };
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            if ready == 0 {
                continue;
            }
            let mut byte = 0u8;
            let count = unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) };
            if count == 0 && allow_eof && !bytes.is_empty() {
                return String::from_utf8(bytes).ok();
            }
            if count <= 0 {
                return None;
            }
            if byte == b'\n' {
                if bytes.last() == Some(&b'\r') {
                    bytes.pop();
                }
                if hidden && !allow_eof {
                    eprintln!();
                }
                return String::from_utf8(bytes).ok();
            }
            if bytes.len() >= 64 * 1024 {
                return None;
            }
            bytes.push(byte);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = hidden;
        None
    }
}

struct StdinPrompter {
    lock: StdinLock,
}

#[async_trait]
impl InteractivePasswordPrompter for StdinPrompter {
    async fn prompt(&self, archive_path: &Path) -> Option<String> {
        let control = self.lock.clone();
        let path = archive_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let _guard = control.gate.lock().unwrap();
            prompt_password_stdin(&path, &control)
        })
        .await
        .unwrap_or(None)
    }
}

struct StdinOutputPrompter {
    lock: StdinLock,
}

#[async_trait]
impl InteractiveOutputPrompter for StdinOutputPrompter {
    async fn prompt(&self, archive_path: PathBuf, output_path: PathBuf) -> OutputCollisionStrategy {
        let control = self.lock.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = control.gate.lock().unwrap();
            prompt_output_collision_stdin(&archive_path, &output_path, &control)
        })
        .await
        .unwrap_or(OutputCollisionStrategy::Skip)
    }
}

struct StdinEmbeddedPrompter {
    lock: StdinLock,
}

#[async_trait]
impl InteractiveEmbeddedPrompter for StdinEmbeddedPrompter {
    async fn prompt(
        &self,
        archive_path: &Path,
        decision: &smartzip_core::DetectionDecision,
    ) -> EmbeddedSelectionChoice {
        let control = self.lock.clone();
        let path = archive_path.to_path_buf();
        let decision = decision.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = control.gate.lock().unwrap();
            prompt_embedded_stdin(&path, &decision, &control)
        })
        .await
        .unwrap_or(EmbeddedSelectionChoice::Skip)
    }
}

struct StdinEncodingPrompter {
    lock: StdinLock,
    force: bool,
}

#[async_trait]
impl InteractiveEncodingPrompter for StdinEncodingPrompter {
    fn force_preview(&self) -> bool {
        self.force
    }
    async fn prompt(
        &self,
        archive_path: &Path,
        context: &smartzip_engine::EncodingConfirmationContext,
    ) -> EncodingConfirmationChoice {
        let mut control = self.lock.clone();
        if self.force {
            control.encoding = smartzip_config::SuspiciousEncoding::Ask;
        }
        let path = archive_path.to_path_buf();
        let context = context.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = control.gate.lock().unwrap();
            prompt_encoding_stdin(&path, &context, &control)
        })
        .await
        .unwrap_or(EncodingConfirmationChoice::SkipArchive)
    }
}

fn prompt_password_stdin(path: &Path, control: &StdinLock) -> Option<String> {
    use std::io::{self, Write};

    if !control.interactive || control.cancellation.is_cancelled() {
        return None;
    }

    eprint!(
        "\n  No matching password for \"{}\".\n  Enter password (or press Enter to skip): ",
        path.display()
    );
    let _ = io::stderr().flush();

    let pw = terminal_line(control, true)?;

    if pw.is_empty() {
        eprintln!("  (skipped)");
        None
    } else {
        Some(pw)
    }
}

fn prompt_output_collision_stdin(
    archive_path: &Path,
    output_path: &Path,
    control: &StdinLock,
) -> OutputCollisionStrategy {
    use std::io::{self, Write};

    if control.cancellation.is_cancelled() {
        return OutputCollisionStrategy::Skip;
    }
    match control.conflict {
        smartzip_config::Conflict::Overwrite => return OutputCollisionStrategy::Overwrite,
        smartzip_config::Conflict::Rename => return OutputCollisionStrategy::Rename,
        smartzip_config::Conflict::Skip => return OutputCollisionStrategy::Skip,
        smartzip_config::Conflict::Ask => {}
    }
    if !control.interactive {
        return OutputCollisionStrategy::Skip;
    }

    loop {
        eprint!(
            "\n  Output already exists for \"{}\": {}\n  Choose [s]kip, [o]verwrite, [r]ename: ",
            archive_path.display(),
            output_path.display()
        );
        let _ = io::stderr().flush();

        let Some(choice) = terminal_line(control, false) else {
            return OutputCollisionStrategy::Skip;
        };

        match choice.trim().to_ascii_lowercase().as_str() {
            "s" | "skip" => {
                eprintln!("  (skipped)");
                return OutputCollisionStrategy::Skip;
            }
            "o" | "overwrite" => return OutputCollisionStrategy::Overwrite,
            "r" | "rename" => return OutputCollisionStrategy::Rename,
            _ => {
                eprintln!("  Please enter s, o, or r.");
            }
        }
    }
}

fn prompt_embedded_stdin(
    path: &Path,
    decision: &smartzip_core::DetectionDecision,
    control: &StdinLock,
) -> EmbeddedSelectionChoice {
    use std::io::{self, Write};

    if !control.interactive || control.cancellation.is_cancelled() {
        return EmbeddedSelectionChoice::Skip;
    }

    eprintln!(
        "\n  Embedded archives: {}",
        render::safe_text(&path.to_string_lossy())
    );
    for (index, item) in decision.findings_summary.iter().enumerate() {
        let size = item
            .size
            .map_or_else(|| "unknown size".into(), |s| format!("{s} bytes"));
        let suggested = if Some(index) == decision.selected_index {
            " [suggested]"
        } else {
            ""
        };
        eprintln!(
            "  {}. {} at offset {} · {size}{suggested}",
            index + 1,
            item.format,
            item.offset
        );
    }
    let count = decision.findings_summary.len();
    loop {
        eprint!("  Choose 1-{count}, [e]xtract suggested, [a]ll in this file, [s]kip: ");
        let _ = io::stderr().flush();
        let Some(choice) = terminal_line(control, false) else {
            return EmbeddedSelectionChoice::Skip;
        };
        match choice.trim().to_ascii_lowercase().as_str() {
            "e" | "extract" => return EmbeddedSelectionChoice::Extract,
            "s" | "skip" => return EmbeddedSelectionChoice::Skip,
            "a" | "all" => return EmbeddedSelectionChoice::ExtractAll,
            number => match number.parse::<usize>() {
                Ok(n) if (1..=count).contains(&n) => return EmbeddedSelectionChoice::Index(n - 1),
                _ => eprintln!("  Please enter a displayed number, e, a, or s."),
            },
        }
    }
}

fn prompt_encoding_stdin(
    path: &Path,
    context: &smartzip_engine::EncodingConfirmationContext,
    control: &StdinLock,
) -> EncodingConfirmationChoice {
    use std::io::{self, Write};

    if control.cancellation.is_cancelled() {
        return EncodingConfirmationChoice::SkipArchive;
    }
    match control.encoding {
        smartzip_config::SuspiciousEncoding::Accept => {
            return EncodingConfirmationChoice::AcceptDetected
        }
        smartzip_config::SuspiciousEncoding::Skip => {
            return EncodingConfirmationChoice::SkipArchive
        }
        smartzip_config::SuspiciousEncoding::Ask => {}
    }
    if !control.interactive {
        return EncodingConfirmationChoice::SkipArchive;
    }

    let detected = match &context.detected.selected {
        smartzip_core::EncodingMode::Auto => "auto".to_string(),
        smartzip_core::EncodingMode::Override(value) => value.clone(),
        smartzip_core::EncodingMode::PerMember(_) => "mixed".into(),
    };

    eprintln!("\n  ZIP names: {}", path.display());
    eprintln!("  [Enter] {detected}: {:?}", context.preview_names);
    if !context.suspicious_reasons.is_empty() {
        eprintln!("  reasons: {}", context.suspicious_reasons.join(", "));
    }
    for (i, (codec, names)) in context.alternatives.iter().enumerate() {
        eprintln!("  [{}] {codec}: {names:?}", i + 1);
    }
    loop {
        eprint!("  Choose number, codec, [Enter] accept, or [s]kip: ");
        let _ = io::stderr().flush();
        let Some(choice) = terminal_line(control, false) else {
            return EncodingConfirmationChoice::SkipArchive;
        };
        let value = choice.trim();
        if value.is_empty() || value.eq_ignore_ascii_case("auto") {
            return EncodingConfirmationChoice::AcceptDetected;
        }
        if value.eq_ignore_ascii_case("s") || value.eq_ignore_ascii_case("skip") {
            return EncodingConfirmationChoice::SkipArchive;
        }
        if let Some((label, _)) = value
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| context.alternatives.get(n))
        {
            return EncodingConfirmationChoice::Override(label.clone());
        }
        if smartzip_encoding::supported(value) {
            return EncodingConfirmationChoice::Override(value.to_owned());
        }
        eprintln!("  Unknown codec or choice.");
    }
}

#[cfg(test)]
mod tests {
    use super::{build_extract_json_output, Arc, Cli, Command, StdinLock};
    use clap::Parser;
    use serde_json::json;
    use smartzip_core::TaskId;
    use smartzip_engine::ExtractWorkflowResult;

    #[test]
    fn prompt_policy_respects_json_and_configured_behavior() {
        let initial = smartzip_engine::CompiledRunPolicy::compile(
            smartzip_config::ResolvedConfig::load(None).unwrap(),
        )
        .unwrap();
        let lock =
            StdinLock::configured(tokio_util::sync::CancellationToken::new(), &initial, false);
        let mut resolved = smartzip_config::ResolvedConfig::load(None).unwrap();
        resolved.values.extraction.output.on_conflict = smartzip_config::Conflict::Overwrite;
        resolved.values.extraction.encoding.on_suspicious =
            smartzip_config::SuspiciousEncoding::Accept;
        let policy = smartzip_engine::CompiledRunPolicy::compile(resolved).unwrap();
        let recovered = lock.for_policy(&policy, true);
        assert!(Arc::ptr_eq(&recovered.gate, &lock.gate));
        assert!(
            !recovered.interactive,
            "JSON mode must not ask for terminal input"
        );
        assert!(matches!(
            recovered.conflict,
            smartzip_config::Conflict::Overwrite
        ));
        assert!(matches!(
            recovered.encoding,
            smartzip_config::SuspiciousEncoding::Accept
        ));
        lock.cancellation.cancel();
        assert!(recovered.cancellation.is_cancelled());
    }

    #[test]
    fn test_alias_accepts_groups_and_validates_the_diagnostic_budget() {
        for name in ["test", "t"] {
            let cli =
                Cli::try_parse_from(["smartzip", name, "a.part2.rar", "b.zip", "--json"]).unwrap();
            assert!(matches!(cli.command, Command::Test(super::TestCommand {
                paths, diagnose: super::DiagnoseArg::Auto, diagnostic_timeout: None, json: true, ..
            }) if paths.len() == 2));
            assert!(
                Cli::try_parse_from(["smartzip", name, "a.zip", "--diagnostic-timeout", "0"])
                    .is_err()
            );
        }
        let cli = Cli::try_parse_from([
            "smartzip",
            "t",
            "a.zip",
            "--diagnose",
            "off",
            "--diagnostic-timeout",
            "5",
            "--no-history",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Test(super::TestCommand {
                diagnose: super::DiagnoseArg::Off,
                diagnostic_timeout: Some(5),
                no_history: true,
                ..
            })
        ));
    }

    #[test]
    fn exit_codes_use_errors_and_cancellation_not_benign_skips() {
        use smartzip_engine::history::TaskCompletionStatus as Status;
        for (success, errors, cancelled, code) in [
            (0, 0, false, 0),
            (2, 0, false, 0),
            (2, 1, false, 2),
            (0, 1, false, 1),
            (2, 1, true, 130),
        ] {
            assert_eq!(
                Status::from_counts(success, errors, cancelled).exit_code(),
                code
            );
        }
    }

    #[test]
    fn extract_json_preserves_partial_results_and_status() {
        let candidate = smartzip_engine::ExtractionCandidate {
            path: "good.zip".into(),
            relative_path: "good".into(),
            depth: 0,
            source: smartzip_engine::CandidateSource::RootInput,
            detected_format: Some(smartzip_core::ArchiveFormat::Zip),
            embedded_offset: None,
            embedded_size: None,
        };
        let failed = smartzip_engine::ExtractionCandidate {
            path: "bad.zip".into(),
            relative_path: "bad".into(),
            ..candidate.clone()
        };
        let result = ExtractWorkflowResult {
            usage: None,
            archive_results: vec![],
            duplicates: vec![],
            not_executed: vec![],
            status: smartzip_engine::history::TaskCompletionStatus::Partial,
            failed_count: 1,
            task_id: TaskId::new(),
            processed: vec![candidate],
            skipped: vec![failed],
            enqueued: Vec::new(),
            events: Vec::new(),
        };

        let output = build_extract_json_output(&result);
        assert_eq!(output["processed_count"], json!(1));
        assert_eq!(output["skipped_count"], json!(1));
        assert_eq!(output["processed"][0]["path"], "good.zip");
        assert_eq!(output["skipped"][0]["path"], "bad.zip");
        assert_eq!(output["failed_count"], 1);
        assert_eq!(output["status"], "partial");
        assert_eq!(output["exit_code"], 2);
        assert_eq!(output["task_id"], json!(result.task_id));
    }
}

struct StdinDuplicatePrompter {
    lock: StdinLock,
}

#[async_trait::async_trait]
impl smartzip_engine::InteractiveDuplicatePrompter for StdinDuplicatePrompter {
    async fn prompt(
        &self,
        duplicate: &smartzip_engine::DuplicateArchive,
    ) -> smartzip_engine::DuplicateChoice {
        let control = self.lock.clone();
        let device = duplicate.remote_device.as_deref().unwrap_or("this device");
        let message = format!("{}: extracted at {} on {device} to {} (sample hash and size). Extract again? [y/N, a=extract all, s=skip all]",
            duplicate.path.display(), duplicate.last_success_at,
            duplicate.output.as_deref().map_or_else(|| "-".into(), |p| p.display().to_string()));
        tokio::task::spawn_blocking(move || {
            let _guard = control.gate.lock().unwrap();
            eprintln!("{message}");
            use smartzip_engine::DuplicateChoice;
            match terminal_line(&control, false).as_deref().map(str::trim) {
                Some("a") => DuplicateChoice::ExtractAll,
                Some("s") => DuplicateChoice::SkipAll,
                Some("y" | "Y" | "yes") => DuplicateChoice::Extract,
                _ => DuplicateChoice::Skip,
            }
        })
        .await
        .unwrap_or(smartzip_engine::DuplicateChoice::Skip)
    }
}
