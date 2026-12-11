use anyhow::Result;
use argy::FromArgs;
use std::path::{Path, PathBuf};
use tracing::info;

use couchdb_file_sync::cli::{self, LiveMode, OutputFormat, SyncMode};
use couchdb_file_sync::config::{
    AppConfig, LogFormat, LogLevel, SyncPath, default_log_file, default_user_config_file,
};
use couchdb_file_sync::logging::AppLogWriter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileLogging {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnsiMode {
    Enabled,
    Disabled,
}

#[derive(FromArgs, Debug)]
/// filesystem-to-CouchDB sync engine
struct Cli {
    /// path to configuration file
    #[argy(option, short = 'c', global)]
    config: Option<PathBuf>,

    /// enable verbose logging
    #[argy(switch, short = 'v', global)]
    verbose: u8,

    /// `CouchDB` URL
    #[argy(option, global, env = "COUCHDB_FILE_SYNC_DB_URL")]
    db_url: Option<String>,

    /// `CouchDB` username
    #[argy(option, global, env = "COUCHDB_FILE_SYNC_DB_USERNAME")]
    db_user: Option<String>,

    /// `CouchDB` password
    #[argy(option, global, env = "COUCHDB_FILE_SYNC_DB_PASSWORD")]
    db_pass: Option<String>,

    /// `CouchDB` database name
    #[argy(option, global, env = "COUCHDB_FILE_SYNC_DB_NAME")]
    db_name: Option<String>,

    #[argy(subcommand)]
    command: Commands,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand)]
enum Commands {
    Init(InitCommand),
    Sync(SyncCommand),
    RebuildRemote(RebuildRemoteCommand),
    RebuildLocal(RebuildLocalCommand),
    Daemon(DaemonCommand),
    Conflicts(ConflictsCommand),
    Resolve(ResolveCommand),
    Status(StatusCommand),
    Install(InstallCommand),
    Uninstall(UninstallCommand),
    NotifyTest(NotifyTestCommand),
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "init")]
/// initialize a new sync directory
struct InitCommand {
    /// directory to initialize (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,

    /// `CouchDB` URL
    #[argy(option)]
    db_url: Option<String>,

    /// `CouchDB` database name
    #[argy(option)]
    db_name: Option<String>,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "sync")]
/// run a one-time sync
struct SyncCommand {
    /// directory to sync (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,

    /// dry run (don't make changes)
    #[argy(switch)]
    dry_run: bool,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "rebuild-remote")]
/// rebuild the remote scope from the local filesystem
struct RebuildRemoteCommand {
    /// directory to sync (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "rebuild-local")]
/// rebuild the local filesystem from the remote scope
struct RebuildLocalCommand {
    /// directory to sync (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "daemon")]
/// run continuous sync daemon
struct DaemonCommand {
    /// directory to sync (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,

    /// poll interval in seconds (defaults to `sync.poll_interval` in the config)
    #[argy(option, short = 'i')]
    interval: Option<u64>,

    /// use live sync (filesystem watcher + `CouchDB` changes feed)
    #[argy(switch)]
    live: bool,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "conflicts")]
/// list conflicts
struct ConflictsCommand {
    /// directory to check (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,

    /// output as JSON
    #[argy(switch)]
    json: bool,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "resolve")]
/// resolve conflicts interactively
struct ResolveCommand {
    /// working directory (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "status")]
/// show sync status
struct StatusCommand {
    /// directory to check (uses paths from config if not specified)
    #[argy(positional)]
    path: Option<PathBuf>,

    /// output as JSON
    #[argy(switch)]
    json: bool,
}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "install")]
/// install the binary and set up a user-level systemd service
struct InstallCommand {}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "uninstall")]
/// remove the user-level systemd service and installed binary
struct UninstallCommand {}

#[derive(FromArgs, Debug)]
#[argy(subcommand, name = "notify-test")]
/// send a labelled Matrix test notification to the configured room
struct NotifyTestCommand {
    /// output as JSON
    #[argy(switch)]
    json: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    run().await
}

/// Whether the CLI verbosity flag enables diagnostic config-path output.
const fn verbose_enabled(verbose: u8) -> bool {
    verbose > 0
}

async fn run() -> Result<()> {
    let mut cli: Cli = argy::from_env();

    if verbose_enabled(cli.verbose) {
        match resolved_config_path(cli.config.as_deref()) {
            Some((path, source)) => {
                eprintln!("Using config file ({source}): {}", path.display());
            }
            None => eprintln!("No config file found; using defaults and environment overrides"),
        }
    }

    let config = load_config(&mut cli)?;

    // Dry-run sync must never create a log file: it is a no-write contract, so
    // its logging is routed to stdout only.
    let sync_mode = if matches!(&cli.command, Commands::Sync(cmd) if cmd.dry_run) {
        SyncMode::DryRun
    } else {
        SyncMode::Apply
    };
    let enable_file_logging = should_enable_file_logging(&cli.command, sync_mode);
    let file_logging = if enable_file_logging {
        FileLogging::Enabled
    } else {
        FileLogging::Disabled
    };

    // Initialize logging. The returned guard owns the non-blocking file writer
    // and flushes it when dropped at the end of `run`, so normal shutdown does
    // not lose buffered diagnostics.
    let _logging_guard = init_logging(cli.verbose, &config, file_logging);

    // Execute command
    dispatch_command(cli.command, config).await
}

/// Load configuration, failing closed when an explicit or found default config
/// file is missing, unreadable, or malformed.
fn load_config(cli: &mut Cli) -> Result<AppConfig> {
    // Load configuration. `AppConfig::load` returns defaults (no error) when no
    // explicit path is given and no default config file exists, so an absent
    // optional default config still permits documented defaults.
    let mut config = AppConfig::load(cli.config.take())?;

    // Override config with CLI arguments
    apply_cli_overrides(&mut config, cli);

    Ok(config)
}

fn apply_cli_overrides(config: &mut AppConfig, cli: &mut Cli) {
    if let Some(url) = cli.db_url.take() {
        config.couchdb.url = url;
    }
    match (cli.db_user.take(), cli.db_pass.take()) {
        (Some(username), Some(password)) => {
            config.couchdb.auth =
                Some(couchdb_file_sync::config::CouchDbAuth { username, password });
        }
        (Some(user), None) => {
            // Username-only override: preserve the configured password by
            // moving it out of the previous auth record instead of copying it.
            let password = config
                .couchdb
                .auth
                .take()
                .map_or(String::new(), |a| a.password);
            config.couchdb.auth = Some(couchdb_file_sync::config::CouchDbAuth {
                username: user,
                password,
            });
        }
        (None, Some(pass)) => {
            // Password-only override: preserve the configured username by
            // moving it out of the previous auth record instead of copying it.
            let username = config
                .couchdb
                .auth
                .take()
                .map_or(String::new(), |a| a.username);
            config.couchdb.auth = Some(couchdb_file_sync::config::CouchDbAuth {
                username,
                password: pass,
            });
        }
        (None, None) => {}
    }
    if let Some(name) = cli.db_name.take() {
        config.couchdb.database = name;
    }
}

async fn dispatch_command(command: Commands, config: AppConfig) -> Result<()> {
    match command {
        Commands::Init(cmd) => {
            run_init(cmd.path, cmd.db_url.as_ref(), cmd.db_name.as_ref(), &config).await?;
        }
        Commands::Sync(cmd) => {
            let mode = if cmd.dry_run {
                SyncMode::DryRun
            } else {
                SyncMode::Apply
            };
            run_sync(cmd.path, mode, &config).await?;
        }
        Commands::RebuildRemote(cmd) => run_rebuild_remote(cmd.path, &config).await?,
        Commands::RebuildLocal(cmd) => run_rebuild_local(cmd.path, &config).await?,
        Commands::Daemon(cmd) => {
            let live_mode = if cmd.live {
                LiveMode::Live
            } else {
                LiveMode::Poll
            };
            run_daemon(cmd.path, cmd.interval, live_mode, config).await?;
        }
        Commands::Conflicts(cmd) => {
            let format = if cmd.json {
                OutputFormat::Json
            } else {
                OutputFormat::Human
            };
            run_conflicts(cmd.path, format, &config).await?;
        }
        Commands::Resolve(cmd) => run_resolve(cmd.path, &config).await?,
        Commands::Status(cmd) => {
            let format = if cmd.json {
                OutputFormat::Json
            } else {
                OutputFormat::Human
            };
            run_status(cmd.path, format, &config).await?;
        }
        Commands::Install(_) => {
            cli::install_user_service()?;
        }
        Commands::Uninstall(_) => {
            cli::uninstall_user_service()?;
        }
        Commands::NotifyTest(cmd) => {
            let format = if cmd.json {
                OutputFormat::Json
            } else {
                OutputFormat::Human
            };
            cli::notify_test(&config, format).await?;
        }
    }
    Ok(())
}

async fn resolve_paths_or_bail(path: Option<PathBuf>, config: &AppConfig) -> Result<Vec<SyncPath>> {
    let paths = resolve_paths(path, config).await;
    if paths.is_empty() {
        anyhow::bail!(
            "No sync paths configured. Specify a path or add paths to couchdb-file-sync.yaml"
        );
    }
    Ok(paths)
}

/// Whether the CLI path is already listed in the configured sync paths.
fn cli_path_is_configured(config: &AppConfig, local: &Path) -> bool {
    config.paths.iter().any(|p| p.local == local)
}

/// Whether an unconfigured CLI path should produce the user-facing warning.
const fn should_warn_unconfigured(path_configured: cli::PathConfigured) -> bool {
    matches!(path_configured, cli::PathConfigured::Unconfigured)
}

async fn run_init(
    path: Option<PathBuf>,
    db_url: Option<&String>,
    db_name: Option<&String>,
    config: &AppConfig,
) -> Result<()> {
    let cli_path_explicit = path.is_some();
    let paths = resolve_paths(path, config).await;
    for sync_path in paths {
        let path_configured = if cli_path_explicit {
            if cli_path_is_configured(config, &sync_path.local) {
                cli::PathConfigured::Configured
            } else {
                cli::PathConfigured::Unconfigured
            }
        } else {
            cli::PathConfigured::Configured
        };
        if should_warn_unconfigured(path_configured) {
            println!(
                "Warning: {} is not listed in your config paths.",
                sync_path.local.display()
            );
        }
        cli::init(
            &sync_path.local,
            db_url.cloned(),
            db_name.cloned(),
            path_configured,
        )
        .await?;
    }
    Ok(())
}

async fn run_sync(path: Option<PathBuf>, mode: SyncMode, config: &AppConfig) -> Result<()> {
    let paths = resolve_paths_or_bail(path, config).await?;
    cli::validate_unique_mappings(&paths)?;
    // Every root is processed and reported before the aggregate outcome is
    // decided, so a failure on one path never short-circuits the remaining
    // roots. After all roots report, a partial failure yields a nonzero exit
    // with a clear summary (the per-path report above already lists each error).
    let mut failed = false;
    for sync_path in paths {
        let remote_path = sync_path.remote;
        info!("Syncing: {} -> {}", sync_path.local.display(), remote_path);
        let report = cli::sync(sync_path.local, config, &remote_path, mode).await?;
        if mode == SyncMode::Apply && !report.errors.is_empty() {
            failed = true;
        }
    }
    if failed {
        anyhow::bail!(
            "Sync finished with errors on one or more paths; see the per-path reports above"
        );
    }
    Ok(())
}

async fn run_rebuild_remote(path: Option<PathBuf>, config: &AppConfig) -> Result<()> {
    let paths = resolve_paths_or_bail(path, config).await?;
    for sync_path in paths {
        let remote_path = sync_path.remote;
        info!(
            "Rebuilding remote: {} -> {}",
            sync_path.local.display(),
            remote_path
        );
        cli::rebuild_remote(sync_path.local, config, &remote_path).await?;
    }
    Ok(())
}

async fn run_rebuild_local(path: Option<PathBuf>, config: &AppConfig) -> Result<()> {
    let paths = resolve_paths_or_bail(path, config).await?;
    for sync_path in paths {
        let remote_path = sync_path.remote;
        info!(
            "Rebuilding local: {} <- {}",
            sync_path.local.display(),
            remote_path
        );
        cli::rebuild_local(sync_path.local, config, &remote_path).await?;
    }
    Ok(())
}

async fn run_daemon(
    path: Option<PathBuf>,
    interval: Option<u64>,
    live_mode: LiveMode,
    config: AppConfig,
) -> Result<()> {
    // Resolve the effective polling interval once: an explicit CLI value wins,
    // otherwise fall back to the configured sync.poll_interval.
    let interval = resolve_daemon_interval(interval, &config);
    // Reject a zero/invalid polling interval before any worker or timer starts
    // in polling mode; `tokio::time::interval` panics on a zero duration, so
    // fail closed here instead. Live mode does not use the polling interval.
    if live_mode == LiveMode::Poll {
        validate_daemon_interval(interval)?;
    }
    let paths = resolve_paths_or_bail(path, &config).await?;
    cli::daemon(paths, config, interval, live_mode).await
}

/// Resolve the effective daemon polling interval. An explicit CLI value takes
/// precedence; otherwise the configured `sync.poll_interval` is used.
fn resolve_daemon_interval(cli_interval: Option<u64>, config: &AppConfig) -> u64 {
    cli_interval.unwrap_or(config.sync.poll_interval)
}

/// Reject a non-positive polling interval before the daemon starts workers.
fn validate_daemon_interval(interval: u64) -> Result<()> {
    if interval == 0 {
        anyhow::bail!(
            "daemon poll interval must be greater than 0 (got {interval}); \
             set sync.poll_interval in the config or pass --interval"
        );
    }
    Ok(())
}

/// Whether multiple sync roots are configured (used for aggregate/banner
/// output decisions shared by conflicts, status, and resolve).
const fn is_multi_root(paths: &[SyncPath]) -> bool {
    paths.len() > 1
}

async fn run_conflicts(
    path: Option<PathBuf>,
    format: OutputFormat,
    config: &AppConfig,
) -> Result<()> {
    let paths = resolve_paths_or_bail(path, config).await?;
    if format == OutputFormat::Json && paths.len() > 1 {
        // Multi-root JSON: emit one aggregate document carrying per-root results
        // or errors so stdout stays a single parseable JSON value even when a
        // root's state DB cannot be read.
        let mut roots = Vec::with_capacity(paths.len());
        for sync_path in &paths {
            let entry = match cli::conflicts_for(&sync_path.local) {
                Ok(conflicts) => serde_json::json!({
                    "path": sync_path.local,
                    "conflicts": conflicts,
                }),
                Err(e) => serde_json::json!({
                    "path": sync_path.local,
                    "error": format!("{e:#}"),
                }),
            };
            roots.push(entry);
        }
        let aggregate = serde_json::json!({ "roots": roots });
        println!("{}", serde_json::to_string_pretty(&aggregate)?);
        return Ok(());
    }
    let multi = is_multi_root(&paths);
    for sync_path in &paths {
        if multi {
            // Per-root banners are diagnostics, not machine output; keep stdout
            // clean even in human-readable mode.
            eprintln!("\n=== {} ===", sync_path.local.display());
        }
        cli::conflicts(&sync_path.local, format)?;
    }
    Ok(())
}

async fn run_resolve(path: Option<PathBuf>, config: &AppConfig) -> Result<()> {
    let paths = resolve_paths_or_bail(path, config).await?;
    let multi = is_multi_root(&paths);
    for sync_path in paths {
        let remote_path = sync_path.remote;
        if multi {
            println!("\n=== {} ===", sync_path.local.display());
        }
        cli::resolve(sync_path.local, config, &remote_path).await?;
    }
    Ok(())
}

async fn run_status(path: Option<PathBuf>, format: OutputFormat, config: &AppConfig) -> Result<()> {
    let paths = resolve_paths_or_bail(path, config).await?;
    if format == OutputFormat::Json && paths.len() > 1 {
        // Multi-root JSON: emit one aggregate document carrying per-root results
        // or errors so stdout stays a single parseable JSON value even when a
        // root's state DB cannot be read.
        let mut roots = Vec::with_capacity(paths.len());
        for sync_path in &paths {
            let entry = match cli::status_summary(&sync_path.local) {
                Ok(summary) => serde_json::json!({
                    "path": sync_path.local,
                    "status": summary.to_json(),
                }),
                Err(e) => serde_json::json!({
                    "path": sync_path.local,
                    "error": format!("{e:#}"),
                }),
            };
            roots.push(entry);
        }
        let aggregate = serde_json::json!({ "roots": roots });
        println!("{}", serde_json::to_string_pretty(&aggregate)?);
        return Ok(());
    }
    let multi = is_multi_root(&paths);
    for sync_path in &paths {
        if multi {
            // Per-root banners are diagnostics, not machine output; keep stdout
            // clean even in human-readable mode.
            eprintln!("\n=== {} ===", sync_path.local.display());
        }
        cli::status(&sync_path.local, format, config)?;
    }
    Ok(())
}

fn resolved_config_path(explicit_path: Option<&Path>) -> Option<(PathBuf, &'static str)> {
    if let Some(path) = explicit_path {
        return Some((path.to_path_buf(), "--config"));
    }

    default_user_config_file_if_exists().map(|path| (path, "user config"))
}

fn default_user_config_file_if_exists() -> Option<PathBuf> {
    let yaml = default_user_config_file()?;
    if yaml.exists() {
        return Some(yaml);
    }

    let alternate = yaml.with_extension("yml");
    if alternate.exists() {
        return Some(alternate);
    }

    None
}

/// Resolve sync paths from CLI argument or config
async fn resolve_paths(cli_path: Option<PathBuf>, config: &AppConfig) -> Vec<SyncPath> {
    match cli_path {
        Some(path) => {
            // CLI path specified - prefer the matching configured path mapping.
            for sync_path in &config.paths {
                if paths_match(&sync_path.local, &path).await {
                    return vec![sync_path.clone()];
                }
            }

            // No configured mapping matched - fall back to the global remote_path.
            vec![SyncPath {
                local: path,
                remote: config.couchdb.remote_path.clone(),
            }]
        }
        None => {
            // No CLI path - use paths from config
            if config.paths.is_empty() {
                // Fall back to the configured sync.root_dir when present; when
                // no root is configured, fall back to the current directory.
                let local = config
                    .sync
                    .root_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("."));
                vec![SyncPath {
                    local,
                    remote: config.couchdb.remote_path.clone(),
                }]
            } else {
                config.paths.clone()
            }
        }
    }
}

async fn paths_match(left: &std::path::Path, right: &std::path::Path) -> bool {
    if left == right {
        return true;
    }

    match (
        tokio::fs::canonicalize(left).await,
        tokio::fs::canonicalize(right).await,
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Whether the command writes a detailed log file at all.
const fn command_enables_file_logging(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Sync(_)
            | Commands::RebuildRemote(_)
            | Commands::RebuildLocal(_)
            | Commands::Daemon(_)
    )
}

/// Whether file logging should be enabled for the given command invocation.
///
/// A dry-run sync never writes a log file: it is a no-write contract, so its
/// logging is routed to stdout only.
const fn should_enable_file_logging(command: &Commands, mode: SyncMode) -> bool {
    matches!(mode, SyncMode::Apply) && command_enables_file_logging(command)
}

/// Effective log level for the given CLI verbosity and configured level.
const fn log_level_for(verbose: u8, configured: LogLevel) -> LogLevel {
    if verbose >= 2 {
        LogLevel::Trace
    } else if verbose >= 1 {
        LogLevel::Debug
    } else {
        configured
    }
}

/// Whether file logging is enabled for this invocation.
fn file_logging_enabled(file_logging: FileLogging) -> bool {
    file_logging == FileLogging::Enabled
}

/// Whether ANSI color is enabled for a logging layer.
fn ansi_is_enabled(ansi: AnsiMode) -> bool {
    ansi == AnsiMode::Enabled
}

/// Initialize logging based on verbosity or `RUST_LOG` env var.
///
/// The returned [`WorkerGuard`] keeps the non-blocking file writer alive; it
/// must be held for the lifetime of the program and is flushed when dropped,
/// so normal shutdown does not silently lose buffered diagnostics. It is
/// `None` when file logging is disabled.
fn init_logging(
    verbose: u8,
    config: &AppConfig,
    file_logging: FileLogging,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    // Prefer RUST_LOG if set, otherwise use verbosity flag
    let filter = if std::env::var("RUST_LOG").is_ok() {
        EnvFilter::from_default_env()
    } else {
        let level = log_level_for(verbose, config.logging.level);
        EnvFilter::new(format!("couchdb_file_sync={}", level.as_filter_str()))
    };

    let stderr_layer = fmt_layer(
        config.logging.format,
        std::io::stderr,
        AnsiMode::Enabled,
        filter,
    );

    if file_logging_enabled(file_logging) {
        let log_path = config
            .logging
            .file
            .clone()
            .or_else(default_log_file)
            .unwrap_or_else(|| std::path::PathBuf::from("couchdb-file-sync.log"));
        // Honor the configured rotation policy instead of forcing a daemon
        // default: never/daily-keep/daily-delete behave as configured.
        let log_writer = AppLogWriter::new(&log_path, config.logging.rotation);
        let (non_blocking, guard) = match log_writer {
            Ok(writer) => tracing_appender::non_blocking(writer),
            Err(err) => {
                eprintln!("Failed to open log file {}: {}", log_path.display(), err);
                tracing_subscriber::registry().with(stderr_layer).init();
                return None;
            }
        };

        let file_filter = EnvFilter::new("couchdb_file_sync=trace");
        let file_layer = fmt_layer(
            config.logging.format,
            non_blocking,
            AnsiMode::Disabled,
            file_filter,
        );

        tracing_subscriber::registry()
            .with(stderr_layer)
            .with(file_layer)
            .init();
        Some(guard)
    } else {
        tracing_subscriber::registry().with(stderr_layer).init();
        None
    }
}

/// Build a fmt layer honoring the configured [`LogFormat`] and filter.
///
/// [`Pretty`](LogFormat::Pretty) is the default full format; `json` and
/// `compact` select the corresponding tracing-subscriber renderers. The
/// concrete layer type differs per format (each renderer changes the layer's
/// field/event type parameters), so the layer is boxed to a uniform
/// [`Layer`] so a single value can be returned from the match.
fn fmt_layer<S, W>(
    format: LogFormat,
    writer: W,
    ansi: AnsiMode,
    filter: tracing_subscriber::EnvFilter,
) -> Box<dyn tracing_subscriber::Layer<S> + Send + Sync>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    use tracing_subscriber::Layer;
    let ansi_enabled = ansi_is_enabled(ansi);
    match format {
        LogFormat::Pretty => Box::new(
            tracing_subscriber::fmt::Layer::new()
                .with_writer(writer)
                .with_ansi(ansi_enabled)
                .with_filter(filter),
        ),
        LogFormat::Json => Box::new(
            tracing_subscriber::fmt::Layer::new()
                .with_writer(writer)
                .with_ansi(ansi_enabled)
                .json()
                .with_filter(filter),
        ),
        LogFormat::Compact => Box::new(
            tracing_subscriber::fmt::Layer::new()
                .with_writer(writer)
                .with_ansi(ansi_enabled)
                .compact()
                .with_filter(filter),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Cli, Commands, ConflictsCommand, DaemonCommand, FileLogging, RebuildLocalCommand,
        RebuildRemoteCommand, StatusCommand, SyncCommand, SyncMode, init_logging,
        should_enable_file_logging,
    };
    use super::{
        NotifyTestCommand, apply_cli_overrides, command_enables_file_logging,
        default_user_config_file_if_exists, dispatch_command, load_config, paths_match,
        resolve_daemon_interval, resolve_paths, resolve_paths_or_bail, resolved_config_path,
        run_conflicts, run_daemon, run_init, run_rebuild_local, run_rebuild_remote, run_resolve,
        run_status, run_sync, validate_daemon_interval,
    };
    use argy::FromArgs;
    use couchdb_file_sync::config::{AppConfig, SyncConfig, SyncPath};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tempfile::TempDir;

    /// Global mutex to serialize tests that modify environment variables.
    /// Rust test runner runs tests in parallel within the same binary,
    /// so env-var-dependent tests must be serialized.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Abort and join fake-server connection tasks so a panic inside a
    /// connection handler surfaces instead of being dropped with its
    /// `JoinHandle`.
    async fn drain_connection_tasks(mut tasks: tokio::task::JoinSet<()>) {
        tasks.abort_all();
        while let Some(joined) = tasks.join_next().await {
            if let Err(error) = joined {
                assert!(
                    error.is_cancelled(),
                    "fake server connection task failed: {error}"
                );
            }
        }
    }

    /// Helper to run an env-dependent test with a saved HOME.
    #[allow(
        unsafe_code,
        reason = "test helper mutates HOME/XDG_CONFIG_HOME under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn with_saved_home<F>(f: F)
    where
        F: FnOnce(),
    {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        // Avoid letting a previous test's XDG_CONFIG_HOME leak through
        // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        f();
        // Restore
        if let Some(h) = &old_home {
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::set_var("HOME", h);
            }
        } else {
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::remove_var("HOME");
            }
        }
        if let Some(x) = &old_xdg {
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::set_var("XDG_CONFIG_HOME", x);
            }
        } else {
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::remove_var("XDG_CONFIG_HOME");
            }
        }
        // guard dropped here, releasing the lock
    }

    // ============================================================
    // resolve_paths tests
    // ============================================================

    #[tokio::test]
    async fn cli_path_uses_matching_configured_remote_prefix() {
        let mut config = AppConfig::default();
        config.couchdb.remote_path = "global/".to_string();
        config.paths = vec![SyncPath {
            local: PathBuf::from("/tmp/agents"),
            remote: "Agents".to_string(),
        }];

        let resolved = resolve_paths(Some(PathBuf::from("/tmp/agents")), &config).await;

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].local, PathBuf::from("/tmp/agents"));
        assert_eq!(resolved[0].remote, "Agents");
    }

    #[tokio::test]
    async fn cli_path_falls_back_to_global_remote_when_unconfigured() {
        let mut config = AppConfig::default();
        config.couchdb.remote_path = "global/".to_string();

        let resolved = resolve_paths(Some(PathBuf::from("/tmp/other")), &config).await;

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].local, PathBuf::from("/tmp/other"));
        assert_eq!(resolved[0].remote, "global/");
    }

    #[tokio::test]
    async fn resolve_paths_empty_config_no_cli_path_returns_current_dir() {
        let config = AppConfig::default();
        let resolved = resolve_paths(None, &config).await;
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].local, PathBuf::from("."));
        assert_eq!(resolved[0].remote, "");
    }

    #[tokio::test]
    async fn resolve_paths_empty_config_no_cli_path_uses_root_dir() {
        let config = AppConfig {
            sync: SyncConfig {
                root_dir: Some(PathBuf::from("/srv/notes")),
                ..Default::default()
            },
            ..Default::default()
        };
        let resolved = resolve_paths(None, &config).await;
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].local, PathBuf::from("/srv/notes"));
        assert_eq!(resolved[0].remote, "");
    }

    #[tokio::test]
    async fn resolve_paths_configured_paths_beat_root_dir_when_no_cli_path() {
        let config = AppConfig {
            paths: vec![SyncPath {
                local: PathBuf::from("/home/user/docs"),
                remote: "docs/".to_string(),
            }],
            sync: SyncConfig {
                root_dir: Some(PathBuf::from("/srv/notes")),
                ..Default::default()
            },
            ..Default::default()
        };
        let resolved = resolve_paths(None, &config).await;
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].local, PathBuf::from("/home/user/docs"));
    }

    #[tokio::test]
    async fn resolve_paths_empty_config_with_cli_path_uses_cli_path() {
        let config = AppConfig::default();
        let resolved = resolve_paths(Some(PathBuf::from("/custom/path")), &config).await;
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].local, PathBuf::from("/custom/path"));
    }

    #[tokio::test]
    async fn resolve_paths_uses_configured_paths_when_no_cli_path() {
        let config = AppConfig {
            paths: vec![
                SyncPath {
                    local: PathBuf::from("/home/user/docs"),
                    remote: "docs/".to_string(),
                },
                SyncPath {
                    local: PathBuf::from("/home/user/photos"),
                    remote: "photos/".to_string(),
                },
            ],
            ..Default::default()
        };
        let resolved = resolve_paths(None, &config).await;
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].remote, "docs/");
        assert_eq!(resolved[1].remote, "photos/");
    }

    // ============================================================
    // paths_match tests
    // ============================================================

    #[tokio::test]
    async fn paths_match_identical_paths() {
        assert!(
            paths_match(
                PathBuf::from("/tmp/test-path").as_path(),
                PathBuf::from("/tmp/test-path").as_path(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn paths_match_different_paths_returns_false() {
        assert!(
            !paths_match(
                PathBuf::from("/tmp/path-a").as_path(),
                PathBuf::from("/tmp/path-b").as_path(),
            )
            .await
        );
    }

    #[tokio::test]
    async fn paths_match_canonicalized_paths() {
        let tmp = TempDir::new().unwrap();
        let dir_a = tmp.path().join("dir_a");
        let dir_b = tmp.path().join("dir_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        // Same path should match
        assert!(paths_match(&dir_a, &dir_a).await);
        // Different paths should not match
        assert!(!paths_match(&dir_a, &dir_b).await);
    }

    // ============================================================
    // default_user_config_file_if_exists tests
    // ============================================================

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates HOME/XDG_CONFIG_HOME under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn default_user_config_file_if_exists_returns_none_for_missing() {
        with_saved_home(|| {
            let tmp = TempDir::new().unwrap();
            let fake_home = tmp.path().join("home");
            std::fs::create_dir_all(&fake_home).unwrap();
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::set_var("HOME", &fake_home);
            }
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::remove_var("XDG_CONFIG_HOME");
            }

            let result = default_user_config_file_if_exists();
            assert!(
                result.is_none(),
                "expected None for missing config, got {result:?}"
            );
        });
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates HOME/XDG_CONFIG_HOME under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn default_user_config_file_if_exists_finds_yaml() {
        with_saved_home(|| {
            let tmp = TempDir::new().unwrap();
            let config_dir = tmp.path().join(".config").join("couchdb-file-sync");
            std::fs::create_dir_all(&config_dir).unwrap();
            let yaml_path = config_dir.join("couchdb-file-sync.yaml");
            std::fs::write(&yaml_path, "").unwrap();

            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::set_var("HOME", tmp.path());
            }
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::remove_var("XDG_CONFIG_HOME");
            }

            let result = default_user_config_file_if_exists();
            assert!(
                result.is_some(),
                "expected Some for existing yaml, got None"
            );
            assert_eq!(result.unwrap(), yaml_path);
        });
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates HOME/XDG_CONFIG_HOME under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn default_user_config_file_if_exists_finds_yml_fallback() {
        with_saved_home(|| {
            let tmp = TempDir::new().unwrap();
            let config_dir = tmp.path().join(".config").join("couchdb-file-sync");
            std::fs::create_dir_all(&config_dir).unwrap();
            let yml_path = config_dir.join("couchdb-file-sync.yml");
            std::fs::write(&yml_path, "").unwrap();

            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::set_var("HOME", tmp.path());
            }
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::remove_var("XDG_CONFIG_HOME");
            }

            let result = default_user_config_file_if_exists();
            assert!(result.is_some(), "expected Some for existing yml, got None");
            assert_eq!(result.unwrap(), yml_path);
        });
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates HOME/XDG_CONFIG_HOME under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn default_user_config_file_if_exists_prefers_yaml_over_yml() {
        with_saved_home(|| {
            let tmp = TempDir::new().unwrap();
            let config_dir = tmp.path().join(".config").join("couchdb-file-sync");
            std::fs::create_dir_all(&config_dir).unwrap();
            let yaml_path = config_dir.join("couchdb-file-sync.yaml");
            let yml_path = config_dir.join("couchdb-file-sync.yml");
            std::fs::write(&yaml_path, "yaml").unwrap();
            std::fs::write(&yml_path, "yml").unwrap();

            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::set_var("HOME", tmp.path());
            }
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::remove_var("XDG_CONFIG_HOME");
            }

            let result = default_user_config_file_if_exists();
            assert!(result.is_some());
            // Should prefer .yaml over .yml
            assert_eq!(result.unwrap(), yaml_path);
        });
    }

    // ============================================================
    // resolved_config_path tests
    // ============================================================

    #[test]
    fn resolved_config_path_returns_explicit_path() {
        let explicit = PathBuf::from("/custom/config.yaml");
        let result = resolved_config_path(Some(explicit.as_path()));
        assert!(result.is_some());
        assert_eq!(result.unwrap().0, explicit);
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates HOME/XDG_CONFIG_HOME under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn resolved_config_path_returns_none_when_no_file_and_no_explicit() {
        with_saved_home(|| {
            let tmp = TempDir::new().unwrap();
            let fake_home = tmp.path().join("home");
            std::fs::create_dir_all(&fake_home).unwrap();
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::set_var("HOME", &fake_home);
            }
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            unsafe {
                std::env::remove_var("XDG_CONFIG_HOME");
            }

            let result = resolved_config_path(None);
            assert!(result.is_none());
        });
    }

    // ============================================================
    // init_logging tests
    // ============================================================

    /// Smoke test: `init_logging` with default settings should not panic.
    /// Note: Only one `init_logging` test is included because `tracing_subscriber::init()`
    /// can only be called once per process. Running multiple `init_logging` tests would
    /// require separate test binaries or using `try_init()` instead of `init()`.
    #[test]
    fn init_logging_smoke_test_default_verbose() {
        let config = AppConfig::default();
        init_logging(0, &config, FileLogging::Disabled);
    }

    // ============================================================
    // should_enable_file_logging tests (dry-run never writes a log file)
    // ============================================================

    #[test]
    fn file_logging_enabled_for_sync_non_dry_run() {
        let cmd = Commands::Sync(SyncCommand {
            path: None,
            dry_run: false,
        });
        assert!(should_enable_file_logging(&cmd, SyncMode::Apply));
    }

    #[test]
    fn file_logging_disabled_for_dry_run_sync() {
        let cmd = Commands::Sync(SyncCommand {
            path: None,
            dry_run: true,
        });
        assert!(
            !should_enable_file_logging(&cmd, SyncMode::DryRun),
            "dry-run sync must never write a log file"
        );
    }

    #[test]
    fn file_logging_enabled_for_rebuild_and_daemon() {
        assert!(should_enable_file_logging(
            &Commands::Daemon(DaemonCommand {
                path: None,
                interval: None,
                live: false,
            }),
            SyncMode::Apply,
        ));
        assert!(should_enable_file_logging(
            &Commands::RebuildRemote(RebuildRemoteCommand { path: None }),
            SyncMode::Apply,
        ));
        assert!(should_enable_file_logging(
            &Commands::RebuildLocal(RebuildLocalCommand { path: None }),
            SyncMode::Apply,
        ));
    }

    #[test]
    fn file_logging_disabled_for_read_only_commands() {
        assert!(!should_enable_file_logging(
            &Commands::Status(StatusCommand {
                path: None,
                json: false,
            }),
            SyncMode::Apply,
        ));
        assert!(!should_enable_file_logging(
            &Commands::Conflicts(ConflictsCommand {
                path: None,
                json: false,
            }),
            SyncMode::Apply,
        ));
    }

    // ============================================================

    #[test]
    fn cli_parses_rebuild_remote_subcommand() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["rebuild-remote", "/tmp/docs"]).unwrap();

        assert!(matches!(cli.command, Commands::RebuildRemote(ref cmd)
            if cmd.path == Some(PathBuf::from("/tmp/docs"))));
    }

    #[test]
    fn cli_parses_rebuild_local_subcommand() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["rebuild-local", "/tmp/docs"]).unwrap();

        assert!(matches!(cli.command, Commands::RebuildLocal(ref cmd)
            if cmd.path == Some(PathBuf::from("/tmp/docs"))));
    }

    // --- Init subcommand ---

    #[test]
    fn cli_parses_init_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["init"]).unwrap();
        assert!(matches!(cli.command, Commands::Init(ref cmd) if cmd.path.is_none()));
    }

    #[test]
    fn cli_parses_init_with_path() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["init", "/my/path"]).unwrap();
        assert!(matches!(cli.command, Commands::Init(ref cmd)
            if cmd.path == Some(PathBuf::from("/my/path"))));
    }
    #[test]
    fn cli_parses_init_with_path_db_url_db_name() {
        // `--db-url`/`--db-name` after `init` are top-level global options,
        // so argy routes them to the Cli rather than the InitCommand.
        let cli = Cli::from_args(
            &["couchdb-file-sync"],
            &[
                "init",
                "/my/path",
                "--db-url",
                "https://couch.example.com:6984",
                "--db-name",
                "my_database",
            ],
        )
        .unwrap();
        assert!(matches!(cli.command, Commands::Init(ref cmd)
            if cmd.path == Some(PathBuf::from("/my/path"))));
        assert_eq!(
            cli.db_url.as_deref(),
            Some("https://couch.example.com:6984")
        );
        assert_eq!(cli.db_name.as_deref(), Some("my_database"));
    }

    #[test]
    fn cli_parses_init_with_only_db_url() {
        // `--db-url` after `init` is a top-level global option, so argy
        // routes it to the Cli rather than the InitCommand.
        let cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["init", "--db-url", "https://couch.example.com:6984"],
        )
        .unwrap();
        assert!(matches!(cli.command, Commands::Init(ref cmd) if cmd.path.is_none()));
        assert_eq!(
            cli.db_url.as_deref(),
            Some("https://couch.example.com:6984")
        );
    }

    // --- Sync subcommand ---

    #[test]
    fn cli_parses_sync_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["sync"]).unwrap();
        assert!(matches!(cli.command, Commands::Sync(ref cmd)
            if cmd.path.is_none() && !cmd.dry_run));
    }

    #[test]
    fn cli_parses_sync_with_path() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["sync", "/data/docs"]).unwrap();
        assert!(matches!(cli.command, Commands::Sync(ref cmd)
            if cmd.path == Some(PathBuf::from("/data/docs"))));
    }

    #[test]
    fn cli_parses_sync_with_dry_run() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["sync", "--dry-run"]).unwrap();
        assert!(matches!(cli.command, Commands::Sync(ref cmd) if cmd.dry_run));
    }

    #[test]
    fn cli_parses_sync_with_path_and_dry_run() {
        let cli =
            Cli::from_args(&["couchdb-file-sync"], &["sync", "/data/docs", "--dry-run"]).unwrap();
        assert!(matches!(cli.command, Commands::Sync(ref cmd)
            if cmd.path == Some(PathBuf::from("/data/docs")) && cmd.dry_run));
    }

    // --- Daemon subcommand ---

    #[test]
    fn cli_parses_daemon_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["daemon"]).unwrap();
        assert!(matches!(cli.command, Commands::Daemon(ref cmd)
            if cmd.path.is_none() && cmd.interval.is_none() && !cmd.live));
    }

    #[test]
    fn cli_parses_daemon_with_interval() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["daemon", "--interval", "30"]).unwrap();
        assert!(matches!(cli.command, Commands::Daemon(ref cmd) if cmd.interval == Some(30)));
    }

    #[test]
    fn cli_parses_daemon_with_live_flag() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["daemon", "--live"]).unwrap();
        assert!(matches!(cli.command, Commands::Daemon(ref cmd) if cmd.live));
    }

    #[test]
    fn cli_parses_daemon_with_path_interval_live() {
        let cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["daemon", "/my/path", "--interval", "120", "--live"],
        )
        .unwrap();
        assert!(matches!(cli.command, Commands::Daemon(ref cmd)
            if cmd.path == Some(PathBuf::from("/my/path"))
                && cmd.interval == Some(120)
                && cmd.live));
    }

    #[test]
    fn cli_parses_daemon_with_short_interval() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["daemon", "-i", "15"]).unwrap();
        assert!(matches!(cli.command, Commands::Daemon(ref cmd) if cmd.interval == Some(15)));
    }

    // --- Daemon interval resolution ---

    #[test]
    fn resolve_daemon_interval_uses_config_when_cli_absent() {
        let config = AppConfig {
            sync: SyncConfig {
                poll_interval: 120,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(resolve_daemon_interval(None, &config), 120);
    }

    #[test]
    fn resolve_daemon_interval_cli_wins() {
        let config = AppConfig {
            sync: SyncConfig {
                poll_interval: 120,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(resolve_daemon_interval(Some(30), &config), 30);
    }

    #[test]
    fn resolve_daemon_interval_defaults_when_neither_set() {
        let config = AppConfig::default();
        // `sync.poll_interval` defaults to 60 seconds.
        assert_eq!(resolve_daemon_interval(None, &config), 60);
    }

    #[test]
    fn validate_daemon_interval_rejects_zero() {
        assert!(validate_daemon_interval(0).is_err());
    }

    #[test]
    fn validate_daemon_interval_accepts_positive() {
        assert!(validate_daemon_interval(1).is_ok());
        assert!(validate_daemon_interval(60).is_ok());
    }

    // --- Conflicts subcommand ---

    #[test]
    fn cli_parses_conflicts_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["conflicts"]).unwrap();
        assert!(matches!(cli.command, Commands::Conflicts(ref cmd)
            if cmd.path.is_none() && !cmd.json));
    }

    #[test]
    fn cli_parses_conflicts_with_json() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["conflicts", "--json"]).unwrap();
        assert!(matches!(cli.command, Commands::Conflicts(ref cmd) if cmd.json));
    }

    #[test]
    fn cli_parses_conflicts_with_path() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["conflicts", "/data"]).unwrap();
        assert!(matches!(cli.command, Commands::Conflicts(ref cmd)
            if cmd.path == Some(PathBuf::from("/data"))));
    }

    #[test]
    fn cli_parses_conflicts_with_path_and_json() {
        let cli =
            Cli::from_args(&["couchdb-file-sync"], &["conflicts", "/data", "--json"]).unwrap();
        assert!(matches!(cli.command, Commands::Conflicts(ref cmd)
            if cmd.path == Some(PathBuf::from("/data")) && cmd.json));
    }

    // --- Resolve subcommand ---

    #[test]
    fn cli_parses_resolve_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["resolve"]).unwrap();
        assert!(matches!(cli.command, Commands::Resolve(ref cmd) if cmd.path.is_none()));
    }

    #[test]
    fn cli_parses_resolve_with_path() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["resolve", "/data"]).unwrap();
        assert!(matches!(cli.command, Commands::Resolve(ref cmd)
            if cmd.path == Some(PathBuf::from("/data"))));
    }

    // --- Status subcommand ---

    #[test]
    fn cli_parses_status_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["status"]).unwrap();
        assert!(matches!(cli.command, Commands::Status(ref cmd)
            if cmd.path.is_none() && !cmd.json));
    }

    #[test]
    fn cli_parses_status_with_json() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["status", "--json"]).unwrap();
        assert!(matches!(cli.command, Commands::Status(ref cmd) if cmd.json));
    }

    #[test]
    fn cli_parses_status_with_path() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["status", "/data"]).unwrap();
        assert!(matches!(cli.command, Commands::Status(ref cmd)
            if cmd.path == Some(PathBuf::from("/data"))));
    }

    #[test]
    fn cli_parses_status_with_path_and_json() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["status", "/data", "--json"]).unwrap();
        assert!(matches!(cli.command, Commands::Status(ref cmd)
            if cmd.path == Some(PathBuf::from("/data")) && cmd.json));
    }

    // --- RebuildRemote subcommand ---

    #[test]
    fn cli_parses_rebuild_remote_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["rebuild-remote"]).unwrap();
        assert!(matches!(cli.command, Commands::RebuildRemote(ref cmd) if cmd.path.is_none()));
    }

    // --- RebuildLocal subcommand ---

    #[test]
    fn cli_parses_rebuild_local_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["rebuild-local"]).unwrap();
        assert!(matches!(cli.command, Commands::RebuildLocal(ref cmd) if cmd.path.is_none()));
    }

    // --- Install subcommand ---

    #[test]
    fn cli_parses_install() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["install"]).unwrap();
        assert!(matches!(cli.command, Commands::Install(_)));
    }

    // --- Uninstall subcommand ---

    #[test]
    fn cli_parses_uninstall() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["uninstall"]).unwrap();
        assert!(matches!(cli.command, Commands::Uninstall(_)));
    }

    // --- NotifyTest subcommand ---

    #[test]
    fn cli_parses_notify_test_no_args() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["notify-test"]).unwrap();
        assert!(matches!(&cli.command, Commands::NotifyTest(cmd) if !cmd.json));
    }

    #[test]
    fn cli_parses_notify_test_with_json() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["notify-test", "--json"]).unwrap();
        assert!(matches!(&cli.command, Commands::NotifyTest(cmd) if cmd.json));
    }

    // --- Global args ---

    #[test]
    fn cli_parses_global_verbose_count() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["-v", "status"]).unwrap();
        assert_eq!(cli.verbose, 1);

        let cli = Cli::from_args(&["couchdb-file-sync"], &["-vv", "status"]).unwrap();
        assert_eq!(cli.verbose, 2);

        let cli = Cli::from_args(&["couchdb-file-sync"], &["-vvv", "status"]).unwrap();
        assert_eq!(cli.verbose, 3);
    }

    #[test]
    fn cli_parses_global_db_url() {
        let cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["--db-url", "https://example.com:5984", "status"],
        )
        .unwrap();
        assert_eq!(cli.db_url.as_deref(), Some("https://example.com:5984"));
    }

    #[test]
    fn cli_parses_global_db_user_and_db_pass() {
        let cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["--db-user", "admin", "--db-pass", "secret", "status"],
        )
        .unwrap();
        assert_eq!(cli.db_user.as_deref(), Some("admin"));
        assert_eq!(cli.db_pass.as_deref(), Some("secret"));
    }

    #[test]
    fn cli_parses_global_db_name() {
        let cli =
            Cli::from_args(&["couchdb-file-sync"], &["--db-name", "my_db", "status"]).unwrap();
        assert_eq!(cli.db_name.as_deref(), Some("my_db"));
    }

    #[test]
    fn cli_parses_global_config_path() {
        let cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["--config", "/path/to/config.yaml", "status"],
        )
        .unwrap();
        assert_eq!(
            cli.config.as_deref(),
            Some(PathBuf::from("/path/to/config.yaml").as_path())
        );
    }

    #[test]
    fn cli_parses_global_verbose_with_subcommand() {
        let cli = Cli::from_args(&["couchdb-file-sync"], &["-vv", "sync", "--dry-run"]).unwrap();
        assert_eq!(cli.verbose, 2);
        assert!(matches!(cli.command, Commands::Sync(ref cmd) if cmd.dry_run));
    }
    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates DB env vars under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn cli_reads_db_env_vars_when_not_provided_on_cli() {
        // argy sources `env`-declared options from the environment when the
        // CLI value is absent.
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
        unsafe {
            std::env::set_var("COUCHDB_FILE_SYNC_DB_URL", "https://env.example.com:5984");
            std::env::set_var("COUCHDB_FILE_SYNC_DB_NAME", "envdb");
        }
        let cli = Cli::from_args(&["couchdb-file-sync"], &["status"]).unwrap();
        // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
        unsafe {
            std::env::remove_var("COUCHDB_FILE_SYNC_DB_URL");
            std::env::remove_var("COUCHDB_FILE_SYNC_DB_NAME");
        }
        assert_eq!(cli.db_url.as_deref(), Some("https://env.example.com:5984"));
        assert_eq!(cli.db_name.as_deref(), Some("envdb"));
    }

    #[test]
    fn cli_rejects_invalid_subcommand() {
        let result = Cli::from_args(&["couchdb-file-sync"], &["invalid-cmd"]);
        assert!(result.is_err());
    }

    #[test]
    fn cli_rejects_unknown_flag() {
        let result = Cli::from_args(&["couchdb-file-sync"], &["status", "--unknown-flag"]);
        assert!(result.is_err());
    }

    #[test]
    fn apply_cli_overrides_sets_url_db_name_and_auth() {
        let mut cli = Cli::from_args(
            &["couchdb-file-sync"],
            &[
                "--db-url",
                "http://localhost:5984/",
                "--db-user",
                "alice",
                "--db-pass",
                "secret",
                "--db-name",
                "mydb",
                "status",
            ],
        )
        .unwrap();

        let mut config = AppConfig::default();
        apply_cli_overrides(&mut config, &mut cli);

        assert_eq!(config.couchdb.url, "http://localhost:5984/");
        assert_eq!(config.couchdb.database, "mydb");
        let auth = config.couchdb.auth.as_ref().expect("auth overridden");
        assert_eq!(auth.username, "alice");
        assert_eq!(auth.password, "secret");
    }

    #[test]
    fn apply_cli_overrides_leaves_config_untouched_when_no_flags() {
        let mut cli = Cli::from_args(&["couchdb-file-sync"], &["status"]).unwrap();
        let mut config = AppConfig::default();
        config.couchdb.url = "original".to_string();

        apply_cli_overrides(&mut config, &mut cli);

        assert_eq!(config.couchdb.url, "original");
        assert!(config.couchdb.auth.is_none());
    }

    #[test]
    fn apply_cli_overrides_username_only_preserves_configured_password() {
        let mut cli =
            Cli::from_args(&["couchdb-file-sync"], &["--db-user", "alice", "status"]).unwrap();

        let mut config = AppConfig::default();
        config.couchdb.auth = Some(couchdb_file_sync::config::CouchDbAuth {
            username: "admin".to_string(),
            password: "cfg-secret".to_string(),
        });

        apply_cli_overrides(&mut config, &mut cli);

        let auth = config.couchdb.auth.as_ref().expect("auth present");
        assert_eq!(auth.username, "alice");
        assert_eq!(
            auth.password, "cfg-secret",
            "username-only override must preserve the configured password"
        );
    }

    #[test]
    fn apply_cli_overrides_password_only_preserves_configured_username() {
        let mut cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["--db-pass", "cli-secret", "status"],
        )
        .unwrap();

        let mut config = AppConfig::default();
        config.couchdb.auth = Some(couchdb_file_sync::config::CouchDbAuth {
            username: "admin".to_string(),
            password: "cfg-secret".to_string(),
        });

        apply_cli_overrides(&mut config, &mut cli);

        let auth = config.couchdb.auth.as_ref().expect("auth present");
        assert_eq!(auth.username, "admin");
        assert_eq!(
            auth.password, "cli-secret",
            "password-only override must replace the password and keep the username"
        );
    }

    #[test]
    fn apply_cli_overrides_username_only_with_no_existing_auth_creates_empty_password() {
        let mut cli =
            Cli::from_args(&["couchdb-file-sync"], &["--db-user", "alice", "status"]).unwrap();

        let mut config = AppConfig::default();

        apply_cli_overrides(&mut config, &mut cli);

        let auth = config.couchdb.auth.as_ref().expect("auth created");
        assert_eq!(auth.username, "alice");
        assert_eq!(auth.password, "");
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates config env vars under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn load_config_cli_wins_over_env_precedence() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old_url = std::env::var_os("COUCHDB_FILE_SYNC__COUCHDB__URL");
        let old_user = std::env::var_os("COUCHDB_FILE_SYNC__COUCHDB__AUTH__USERNAME");
        let old_pass = std::env::var_os("COUCHDB_FILE_SYNC__COUCHDB__AUTH__PASSWORD");

        // Env supplies credentials; CLI supplies the URL. CLI must win for the
        // overlapping key, env fills the ones CLI leaves untouched.
        // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
        unsafe {
            std::env::set_var("COUCHDB_FILE_SYNC__COUCHDB__URL", "http://env:5984");
            std::env::set_var("COUCHDB_FILE_SYNC__COUCHDB__AUTH__USERNAME", "env-user");
            std::env::set_var("COUCHDB_FILE_SYNC__COUCHDB__AUTH__PASSWORD", "env-pass");
        }

        let mut cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["--db-url", "http://cli:5984", "status"],
        )
        .unwrap();

        let config = load_config(&mut cli).unwrap();
        assert_eq!(config.couchdb.url, "http://cli:5984");
        let auth = config.couchdb.auth.as_ref().expect("env auth merged");
        assert_eq!(auth.username, "env-user");
        assert_eq!(auth.password, "env-pass");

        let restore = |old: Option<std::ffi::OsString>, name: &str| match old {
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            Some(v) => unsafe { std::env::set_var(name, v) },
            // SAFETY: ENV_LOCK serializes env mutation; no concurrent test reads or writes env vars.
            None => unsafe { std::env::remove_var(name) },
        };
        restore(old_url, "COUCHDB_FILE_SYNC__COUCHDB__URL");
        restore(old_user, "COUCHDB_FILE_SYNC__COUCHDB__AUTH__USERNAME");
        restore(old_pass, "COUCHDB_FILE_SYNC__COUCHDB__AUTH__PASSWORD");
    }

    #[test]
    fn apply_cli_overrides_both_flags_replace_auth() {
        let mut cli = Cli::from_args(
            &["couchdb-file-sync"],
            &["--db-user", "bob", "--db-pass", "new-secret", "status"],
        )
        .unwrap();

        let mut config = AppConfig::default();
        config.couchdb.auth = Some(couchdb_file_sync::config::CouchDbAuth {
            username: "admin".to_string(),
            password: "old-secret".to_string(),
        });

        apply_cli_overrides(&mut config, &mut cli);

        let auth = config.couchdb.auth.as_ref().expect("auth replaced");
        assert_eq!(auth.username, "bob");
        assert_eq!(auth.password, "new-secret");
    }

    // ── Command dispatch helpers ──────────────────────────────────────────

    fn existing_root(dir: &TempDir, name: &str) -> PathBuf {
        let root = dir.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn config_with_paths(paths: Vec<SyncPath>) -> AppConfig {
        AppConfig {
            paths,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn resolve_paths_or_bail_returns_resolved_path_and_never_empty() {
        let config = AppConfig::default();
        let resolved = resolve_paths_or_bail(None, &config)
            .await
            .expect("default config resolves");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].local, PathBuf::from("."));
        assert_eq!(resolved[0].remote, "");
    }

    #[tokio::test]
    async fn run_conflicts_single_root_json_missing_state_db_errors() {
        let dir = TempDir::new().unwrap();
        let root = existing_root(&dir, "root");
        let config = AppConfig::default();
        let result = run_conflicts(Some(root), super::OutputFormat::Json, &config).await;
        assert!(
            result.is_err(),
            "a single-root JSON conflicts read must surface a missing state DB error"
        );
    }

    #[tokio::test]
    async fn run_conflicts_multi_root_json_aggregates_per_root_errors() {
        let dir = TempDir::new().unwrap();
        let root_a = existing_root(&dir, "a");
        let root_b = existing_root(&dir, "b");
        let config = config_with_paths(vec![
            SyncPath {
                local: root_a,
                remote: "a/".into(),
            },
            SyncPath {
                local: root_b,
                remote: "b/".into(),
            },
        ]);
        let result = run_conflicts(None, super::OutputFormat::Json, &config).await;
        assert!(
            result.is_ok(),
            "multi-root JSON must emit one aggregate document even when roots fail"
        );
    }

    #[tokio::test]
    async fn run_status_single_root_json_missing_state_db_errors() {
        let dir = TempDir::new().unwrap();
        let root = existing_root(&dir, "root");
        let config = AppConfig::default();
        let result = run_status(Some(root), super::OutputFormat::Json, &config).await;
        assert!(
            result.is_err(),
            "a single-root JSON status read must surface a missing state DB error"
        );
    }

    #[tokio::test]
    async fn run_status_multi_root_json_aggregates_per_root_errors() {
        let dir = TempDir::new().unwrap();
        let root_a = existing_root(&dir, "a");
        let root_b = existing_root(&dir, "b");
        let config = config_with_paths(vec![
            SyncPath {
                local: root_a,
                remote: "a/".into(),
            },
            SyncPath {
                local: root_b,
                remote: "b/".into(),
            },
        ]);
        let result = run_status(None, super::OutputFormat::Json, &config).await;
        assert!(
            result.is_ok(),
            "multi-root JSON status must emit one aggregate document even when roots fail"
        );
    }

    #[tokio::test]
    async fn run_init_creates_state_db_for_cli_path() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("new-root");
        let config = AppConfig::default();
        run_init(Some(root.clone()), None, None, &config)
            .await
            .expect("init must run");
        assert!(
            root.join(".couchdb-file-sync").join("state.db").exists(),
            "run_init must initialize the CLI path"
        );
    }

    #[tokio::test]
    async fn run_daemon_rejects_zero_poll_interval() {
        let dir = TempDir::new().unwrap();
        let root = existing_root(&dir, "root");
        let config = AppConfig::default();
        let err = run_daemon(Some(root), Some(0), super::LiveMode::Poll, config)
            .await
            .expect_err("zero poll interval must fail before starting workers");
        assert!(err.to_string().contains("greater than 0"), "got: {err}");
    }

    #[tokio::test]
    async fn run_resolve_rejects_unusable_root_path() {
        let dir = TempDir::new().unwrap();
        let file_root = dir.path().join("not-a-directory");
        std::fs::write(&file_root, "file").unwrap();
        let config = AppConfig::default();
        let result = run_resolve(Some(file_root), &config).await;
        assert!(
            result.is_err(),
            "resolve must fail closed when the root cannot hold a state directory"
        );
    }

    #[tokio::test]
    async fn run_sync_surfaces_connection_failure() {
        let dir = TempDir::new().unwrap();
        let root = existing_root(&dir, "root");
        let mut config = AppConfig::default();
        config.couchdb.url = "http://127.0.0.1:1".to_string();
        let result = run_sync(Some(root), SyncMode::Apply, &config).await;
        assert!(result.is_err(), "unreachable CouchDB must surface an error");
    }

    #[tokio::test]
    async fn run_rebuild_remote_and_local_surface_connection_failure() {
        let dir = TempDir::new().unwrap();
        let root_a = existing_root(&dir, "a");
        let root_b = existing_root(&dir, "b");
        let mut config = AppConfig::default();
        config.couchdb.url = "http://127.0.0.1:1".to_string();

        let remote = run_rebuild_remote(Some(root_a), &config).await;
        let local = run_rebuild_local(Some(root_b), &config).await;
        assert!(
            remote.is_err(),
            "unreachable CouchDB must fail remote rebuild"
        );
        assert!(
            local.is_err(),
            "unreachable CouchDB must fail local rebuild"
        );
    }

    #[tokio::test]
    async fn dispatch_command_status_missing_state_db_errors() {
        let dir = TempDir::new().unwrap();
        let root = existing_root(&dir, "root");
        let config = AppConfig::default();
        let command = Commands::Status(StatusCommand {
            path: Some(root),
            json: false,
        });
        assert!(
            dispatch_command(command, config).await.is_err(),
            "status dispatch must propagate a missing state DB error"
        );
    }

    #[tokio::test]
    async fn dispatch_command_init_runs_init() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("new-root");
        let config = AppConfig::default();
        let command = Commands::Init(super::InitCommand {
            path: Some(root.clone()),
            db_url: None,
            db_name: None,
        });
        dispatch_command(command, config)
            .await
            .expect("init dispatch must succeed");
        assert!(root.join(".couchdb-file-sync").join("state.db").exists());
    }

    #[test]
    fn command_enables_file_logging_only_for_mutating_commands() {
        assert!(command_enables_file_logging(&Commands::Sync(SyncCommand {
            path: None,
            dry_run: false,
        })));
        assert!(command_enables_file_logging(&Commands::RebuildRemote(
            RebuildRemoteCommand { path: None }
        )));
        assert!(command_enables_file_logging(&Commands::RebuildLocal(
            RebuildLocalCommand { path: None }
        )));
        assert!(command_enables_file_logging(&Commands::Daemon(
            DaemonCommand {
                path: None,
                interval: None,
                live: false,
            }
        )));
        assert!(!command_enables_file_logging(&Commands::Status(
            StatusCommand {
                path: None,
                json: false,
            }
        )));
        assert!(!command_enables_file_logging(&Commands::Conflicts(
            ConflictsCommand {
                path: None,
                json: false,
            }
        )));
        assert!(!command_enables_file_logging(&Commands::Resolve(
            super::ResolveCommand { path: None }
        )));
        assert!(!command_enables_file_logging(&Commands::Install(
            super::InstallCommand {}
        )));
        assert!(!command_enables_file_logging(&Commands::Uninstall(
            super::UninstallCommand {}
        )));
        assert!(!command_enables_file_logging(&Commands::NotifyTest(
            NotifyTestCommand { json: false }
        )));
    }

    #[tokio::test]
    async fn paths_match_canonicalizes_different_spellings_of_the_same_directory() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir_all(&dir).unwrap();
        // `dir/../dir` is a different lexical spelling that canonicalizes back
        // to `dir`; the canonicalize arm must treat them as the same path.
        let alias = dir.join("..").join("dir");
        assert!(paths_match(&dir, &alias).await);
        assert!(paths_match(&alias, &dir).await);
    }

    // ── run_sync aggregate failure handling ──────────────────────────────

    #[allow(
        clippy::fn_params_excessive_bools,
        reason = "test helper toggles a fake server failure mode"
    )]
    fn spawn_sync_couch(
        fail_save: bool,
    ) -> (
        String,
        std::thread::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind sync couch");
        let addr = listener.local_addr().expect("sync couch addr");
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_thread = shutdown.clone();
        let handle = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sync couch runtime");
            runtime.block_on(async move {
                listener
                    .set_nonblocking(true)
                    .expect("set sync couch nonblocking");
                let listener =
                    tokio::net::TcpListener::from_std(listener).expect("sync couch listener");
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    if shutdown_thread.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    match tokio::time::timeout(
                        std::time::Duration::from_millis(10),
                        listener.accept(),
                    )
                    .await
                    {
                        Ok(Ok((stream, _))) => {
                            let service = hyper::service::service_fn(move |req| {
                                handle_sync_couch_req(req, fail_save)
                            });
                            connections.spawn(async move {
                                let io = hyper_util::rt::TokioIo::new(stream);
                                let _ = hyper::server::conn::http1::Builder::new()
                                    .serve_connection(io, service)
                                    .await;
                            });
                        }
                        Ok(Err(_)) => break,
                        Err(_elapsed) => {}
                    }
                }
                drain_connection_tasks(connections).await;
            });
        });
        (format!("http://{addr}"), handle, shutdown)
    }

    #[allow(
        clippy::unused_async,
        reason = "fake HTTP handlers must be async to satisfy hyper's `service_fn`"
    )]
    #[allow(
        clippy::fn_params_excessive_bools,
        reason = "test helper toggles a fake server failure mode"
    )]
    async fn handle_sync_couch_req(
        req: hyper::Request<hyper::body::Incoming>,
        fail_save: bool,
    ) -> Result<hyper::Response<http_body_util::Full<hyper::body::Bytes>>, hyper::Error> {
        let mut response =
            hyper::Response::new(http_body_util::Full::new(hyper::body::Bytes::new()));
        let path = req.uri().path().to_string();
        match req.method().clone() {
            hyper::Method::POST if path.ends_with("_all_docs") => {
                *response.body_mut() = http_body_util::Full::new(hyper::body::Bytes::from_static(
                    br#"{"total_rows":0,"offset":0,"rows":[]}"#,
                ));
            }
            hyper::Method::GET if path.ends_with("_changes") => {
                *response.body_mut() = http_body_util::Full::new(hyper::body::Bytes::from_static(
                    br#"{"results":[],"last_seq":"0"}"#,
                ));
            }
            hyper::Method::GET => {
                *response.body_mut() =
                    http_body_util::Full::new(hyper::body::Bytes::from_static(
                        br#"{"uuid":"uuid-123","cluster":{"q":1,"n":1,"w":1,"r":1},"compact_running":false,"db_name":"test_db","disk_format_version":8,"doc_count":0,"doc_del_count":0,"instance_start_time":"0","purge_seq":"0","sizes":{"file":0,"external":0,"active":0},"update_seq":"0","props":{}}"#,
                    ));
            }
            hyper::Method::PUT if fail_save && path.contains("prefix") => {
                *response.status_mut() = hyper::StatusCode::INTERNAL_SERVER_ERROR;
                *response.body_mut() = http_body_util::Full::new(hyper::body::Bytes::from_static(
                    br#"{"error":"simulated"}"#,
                ));
            }
            hyper::Method::PUT => {
                *response.status_mut() = hyper::StatusCode::CREATED;
                *response.body_mut() = http_body_util::Full::new(hyper::body::Bytes::from_static(
                    br#"{"ok":true,"id":"prefix/a.txt","rev":"1-abc"}"#,
                ));
            }
            _ => {
                *response.status_mut() = hyper::StatusCode::NOT_FOUND;
            }
        }
        Ok(response)
    }

    fn sync_config(base: String) -> AppConfig {
        let mut config = AppConfig::default();
        config.couchdb.url = base;
        config.couchdb.database = "test_db".to_string();
        config.couchdb.remote_path = "prefix/".to_string();
        config
    }

    #[tokio::test]
    async fn run_sync_clean_apply_returns_ok() {
        let (base, server, shutdown) = spawn_sync_couch(false);
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let config = sync_config(base);

        let result = run_sync(Some(root), SyncMode::Apply, &config).await;
        shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
        server.join().expect("sync couch join");
        assert!(
            result.is_ok(),
            "a clean apply sync must succeed, got: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn run_sync_partial_failure_bails_with_summary() {
        let (base, server, shutdown) = spawn_sync_couch(true);
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "data").unwrap();
        let config = sync_config(base);

        let err = run_sync(Some(root), SyncMode::Apply, &config)
            .await
            .expect_err("a failed upload must make the aggregate run fail");
        shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
        server.join().expect("sync couch join");
        assert!(
            err.to_string().contains("Sync finished with errors"),
            "got: {err}"
        );
    }

    // ── Output/branch helper predicates ──────────────────────────────────

    #[test]
    fn verbose_enabled_is_true_only_for_positive_verbosity() {
        assert!(!super::verbose_enabled(0));
        assert!(super::verbose_enabled(1));
        assert!(super::verbose_enabled(2));
        assert!(super::verbose_enabled(255));
    }

    #[test]
    fn log_level_for_maps_verbosity_to_exact_levels() {
        let configured = couchdb_file_sync::config::LogLevel::Info;
        assert_eq!(super::log_level_for(0, configured), configured);
        assert_eq!(
            super::log_level_for(1, configured),
            couchdb_file_sync::config::LogLevel::Debug
        );
        assert_eq!(
            super::log_level_for(2, configured),
            couchdb_file_sync::config::LogLevel::Trace
        );
        assert_eq!(
            super::log_level_for(9, configured),
            couchdb_file_sync::config::LogLevel::Trace
        );
    }

    #[test]
    fn file_logging_enabled_matches_only_enabled() {
        assert!(super::file_logging_enabled(super::FileLogging::Enabled));
        assert!(!super::file_logging_enabled(super::FileLogging::Disabled));
    }

    #[test]
    fn ansi_is_enabled_matches_only_enabled() {
        assert!(super::ansi_is_enabled(super::AnsiMode::Enabled));
        assert!(!super::ansi_is_enabled(super::AnsiMode::Disabled));
    }

    #[test]
    fn is_multi_root_is_true_only_for_two_or_more_paths() {
        assert!(!super::is_multi_root(&[]));
        assert!(!super::is_multi_root(&[SyncPath {
            local: PathBuf::from("/a"),
            remote: "a/".into(),
        }]));
        assert!(super::is_multi_root(&[
            SyncPath {
                local: PathBuf::from("/a"),
                remote: "a/".into(),
            },
            SyncPath {
                local: PathBuf::from("/b"),
                remote: "b/".into(),
            },
        ]));
    }

    #[test]
    fn cli_path_is_configured_compares_exact_local_path() {
        let config = config_with_paths(vec![SyncPath {
            local: PathBuf::from("/configured"),
            remote: "c/".into(),
        }]);
        assert!(super::cli_path_is_configured(
            &config,
            PathBuf::from("/configured").as_path()
        ));
        assert!(!super::cli_path_is_configured(
            &config,
            PathBuf::from("/other").as_path()
        ));
        assert!(!super::cli_path_is_configured(
            &AppConfig::default(),
            PathBuf::from("/configured").as_path()
        ));
    }

    #[test]
    fn should_warn_unconfigured_only_for_unconfigured_paths() {
        assert!(super::should_warn_unconfigured(
            super::cli::PathConfigured::Unconfigured
        ));
        assert!(!super::should_warn_unconfigured(
            super::cli::PathConfigured::Configured
        ));
    }
}
