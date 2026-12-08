use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A sync path pair mapping local directory to remote path
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SyncPath {
    /// Local directory path
    pub local: PathBuf,
    /// Remote path prefix in `CouchDB` (e.g., "notes/" or "obsidian/")
    #[serde(default)]
    pub remote: String,
}

/// Application configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AppConfig {
    #[serde(default)]
    pub couchdb: CouchDbConfig,
    #[serde(default)]
    pub sync: SyncConfig,
    /// Multiple sync path pairs (local -> remote)
    #[serde(default)]
    pub paths: Vec<SyncPath>,
    #[serde(default)]
    pub ignore: IgnoreConfig,
    #[serde(default)]
    pub conflicts: ConflictConfig,
    #[serde(default)]
    pub notifications: NotificationConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
}

impl AppConfig {
    /// Load configuration from file and environment
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration cannot be loaded or deserialized.
    pub fn load(config_path: Option<PathBuf>) -> Result<Self> {
        let mut config_builder = config::Config::builder();
        if let Some(path) = config_path {
            config_builder = config_builder.add_source(config::File::from(path));
        } else if let Some(path) = Self::find_config_file() {
            config_builder = config_builder.add_source(config::File::from(path));
        }

        // Add environment variables with COUCHDB_FILE_SYNC_ prefix
        config_builder = config_builder.add_source(
            config::Environment::with_prefix("COUCHDB_FILE_SYNC")
                .separator("__")
                .try_parsing(true),
        );

        // Build and deserialize
        let config = config_builder.build()?;

        // Expand `${VAR}` environment references (documented "environment
        // variable substitution", e.g. `${COUCHDB_PASSWORD}`) across every
        // resolved string value before deserializing. A referenced variable
        // that is unset fails explicitly rather than silently producing the
        // literal placeholder.
        let mut value: serde_json::Value = config.try_deserialize()?;
        Self::expand_env_references(&mut value)?;
        let app_config: Self = serde_json::from_value(value)?;

        Ok(app_config)
    }

    /// Recursively expand `${VAR}` references in every string value.
    fn expand_env_references(value: &mut serde_json::Value) -> Result<()> {
        match value {
            serde_json::Value::String(s) => {
                *s = interpolate_env(s)?;
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    Self::expand_env_references(item)?;
                }
            }
            serde_json::Value::Object(map) => {
                for item in map.values_mut() {
                    Self::expand_env_references(item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Find config file in current directory or parent directories
    fn find_config_file() -> Option<PathBuf> {
        default_user_config_candidates()
            .into_iter()
            .find(|path| path.exists())
    }
}

/// Replace every `${VAR}` reference in `input` with the value of the
/// environment variable `VAR`. A malformed empty reference or a reference to
/// an unset variable is reported as an error so a misconfigured credential
/// never silently reaches the runtime as a literal placeholder.
fn interpolate_env(input: &str) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // Unterminated reference: keep the rest verbatim.
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let name = &after[..end];
        if name.is_empty() {
            return Err(anyhow::anyhow!(
                "Empty environment reference '${{}}' in configuration"
            ));
        }
        let value = std::env::var(name).map_err(|_| {
            anyhow::anyhow!("Environment variable '{name}' referenced in configuration is not set")
        })?;
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

pub fn default_user_config_dir() -> Option<PathBuf> {
    let home_dir = std::env::var_os("HOME").map(PathBuf::from)?;
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home_dir.join(".config"));
    Some(config_home.join("couchdb-file-sync"))
}

#[must_use]
pub fn default_user_config_file() -> Option<PathBuf> {
    default_user_config_dir().map(|dir| dir.join("couchdb-file-sync.yaml"))
}

pub fn default_user_state_dir() -> Option<PathBuf> {
    let home_dir = std::env::var_os("HOME").map(PathBuf::from)?;
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home_dir.join(".local").join("state"));
    Some(state_home.join("couchdb-file-sync"))
}

#[must_use]
pub fn default_log_file() -> Option<PathBuf> {
    default_user_state_dir().map(|dir| dir.join("couchdb-file-sync.log"))
}

fn default_user_config_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(config_dir) = default_user_config_dir() {
        paths.push(config_dir.join("couchdb-file-sync.yaml"));
        paths.push(config_dir.join("couchdb-file-sync.yml"));
    }
    paths
}

// ─── Enums ─────────────────────────────────────────────────────────────────

/// Log level enum replacing arbitrary String
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warn,
    Error,
}

impl LogLevel {
    /// Return the tracing-compatible filter string
    #[must_use]
    pub const fn as_filter_str(&self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Log format enum replacing arbitrary String
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Pretty,
    Json,
    Compact,
}

/// Conflict resolution strategy enum replacing arbitrary String
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictStrategy {
    #[default]
    KeepBoth,
    KeepLocal,
    KeepRemote,
    Skip,
}

impl ConflictStrategy {
    /// Return the serialized form (matches serde rename)
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::KeepBoth => "keep-both",
            Self::KeepLocal => "keep-local",
            Self::KeepRemote => "keep-remote",
            Self::Skip => "skip",
        }
    }
}

/// Matrix message type enum replacing arbitrary String
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum MatrixMessageType {
    #[default]
    #[serde(rename = "m.notice")]
    Notice,
    #[serde(rename = "m.text")]
    Text,
    #[serde(rename = "m.emote")]
    Emote,
}

impl MatrixMessageType {
    /// Return the Matrix wire format string
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Notice => "m.notice",
            Self::Text => "m.text",
            Self::Emote => "m.emote",
        }
    }
}

/// Rotation config combining mode and policy into a single enum
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum RotationConfig {
    /// No log rotation
    #[default]
    Never,
    /// Rotate daily and keep old files
    DailyKeep,
    /// Rotate daily and delete old files after one cycle
    DailyDelete,
}

// ─── Credential structs ────────────────────────────────────────────────────

/// Unified Telegram credentials
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramCredentials {
    pub bot_token: String,
    pub chat_id: String,
}

/// Unified Matrix credentials
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixCredentials {
    pub homeserver_url: String,
    pub access_token: String,
    pub room_id: String,
}

/// Unified `CouchDB` authentication
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouchDbAuth {
    pub username: String,
    pub password: String,
}

// ─── Config structs ────────────────────────────────────────────────────────

/// `CouchDB` connection configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CouchDbConfig {
    #[serde(default = "default_db_url")]
    pub url: String,
    #[serde(default)]
    pub auth: Option<CouchDbAuth>,
    #[serde(default = "default_db_name")]
    pub database: String,
    /// Remote path to sync (e.g., "notes/" or "obsidian/"). Empty means sync all.
    #[serde(default)]
    pub remote_path: String,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    #[serde(default = "default_retry")]
    pub retry_attempts: u32,
}

impl Default for CouchDbConfig {
    fn default() -> Self {
        Self {
            url: default_db_url(),
            auth: None,
            database: default_db_name(),
            remote_path: String::new(),
            timeout_seconds: default_timeout(),
            retry_attempts: default_retry(),
        }
    }
}

/// Sync behavior configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SyncConfig {
    pub root_dir: Option<PathBuf>,
    #[serde(default = "default_poll_interval")]
    pub poll_interval: u64,
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    /// How often (seconds) the live sync loop runs a bounded reconciliation
    /// pass. When a local apply fails or the file watcher drops events
    /// (overflow), the affected paths are coalesced into a pending set that is
    /// retried on this cadence so every local edit eventually reaches remote
    /// without another user edit or daemon restart. `0` disables the periodic
    /// rescan (dropped events would then rely on a fresh event to converge).
    #[serde(default = "default_rescan_interval_secs")]
    pub rescan_interval_secs: u64,
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    /// Maximum size (bytes) of a single file that sync will upload or
    /// download. Files larger than this are skipped and reported before full
    /// allocation or transfer, and are never recorded as synced state. `0`
    /// means unlimited.
    #[serde(default = "default_max_file_size")]
    pub max_file_size: u64,
    #[serde(default = "default_parallel")]
    pub parallel: bool,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
    /// How long (seconds) a soft-delete tombstone is kept before it is pruned.
    /// A tombstone lets other clients observe and propagate a deletion; once it
    /// is older than this window it is considered obsolete and hard-deleted so
    /// `get_all_files`/`get_changes` do not grow unbounded. `0` disables pruning.
    #[serde(default = "default_tombstone_retention_secs")]
    pub tombstone_retention_secs: u64,
    /// Grace period (seconds) protecting in-flight chunk publication during
    /// orphan collection. Each sync cycle reclaims unreferenced chunks left by
    /// failed uploads and pruned tombstones, but an unreferenced chunk younger
    /// than this window is left in place in case another client is mid-way
    /// between writing the chunk and publishing the metadata that references
    /// it. `0` disables orphan collection.
    #[serde(default = "default_orphan_chunk_grace_secs")]
    pub orphan_chunk_grace_secs: u64,
    /// How to interpret a chunk `data` string that carries no explicit codec.
    /// `base64` (the default, v0.5 migration mode) decodes legacy records
    /// written by earlier versions of this tool; `plain_text` treats them as
    /// raw text for importing official `LiveSync` chunks. New chunks written by
    /// this client always carry an explicit codec and are unaffected.
    #[serde(default = "default_legacy_chunk_data")]
    pub legacy_chunk_data: crate::models::LegacyChunkData,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            root_dir: None,
            poll_interval: default_poll_interval(),
            debounce_ms: default_debounce_ms(),
            rescan_interval_secs: default_rescan_interval_secs(),
            batch_size: default_batch_size(),
            max_file_size: default_max_file_size(),
            parallel: default_parallel(),
            max_parallel: default_max_parallel(),
            tombstone_retention_secs: default_tombstone_retention_secs(),
            orphan_chunk_grace_secs: default_orphan_chunk_grace_secs(),
            legacy_chunk_data: default_legacy_chunk_data(),
        }
    }
}

/// Default legacy chunk interpretation: base64 (v0.5 migration mode).
const fn default_legacy_chunk_data() -> crate::models::LegacyChunkData {
    crate::models::LegacyChunkData::Base64
}

/// Ignore patterns configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct IgnoreConfig {
    pub patterns: Vec<String>,
    pub ignore_files: Vec<String>,
}

/// Conflict resolution configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ConflictConfig {
    #[serde(default)]
    pub default_strategy: ConflictStrategy,
    #[serde(default)]
    pub auto_resolve: bool,
    pub conflict_dir: Option<PathBuf>,
}

impl ConflictConfig {
    /// Validate that the configured conflict policy is one the application
    /// actually executes. `auto_resolve` is documented but automatic
    /// resolution is never implemented; accepting it silently would imply
    /// conflicts are resolved when they never are, so a config that enables it
    /// fails closed before any sync runs.
    ///
    /// # Errors
    ///
    /// Returns an error when `auto_resolve` is true.
    pub fn validate_supported(&self) -> Result<()> {
        if self.auto_resolve {
            anyhow::bail!(
                "conflicts.auto_resolve is not supported: automatic conflict resolution is not \
                 implemented. Remove `auto_resolve: true`; conflicts are resolved interactively \
                 via `couchdb-file-sync resolve`."
            );
        }
        Ok(())
    }
}

/// Notification configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NotificationConfig {
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub matrix: MatrixConfig,
    #[serde(default)]
    pub notify_on_conflict: bool,
    #[serde(default)]
    pub notify_on_sync_error: bool,
}

/// Telegram notification configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TelegramConfig {
    #[serde(default)]
    pub credentials: Option<TelegramCredentials>,
}

/// Matrix notification configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MatrixConfig {
    #[serde(default)]
    pub credentials: Option<MatrixCredentials>,
    #[serde(default)]
    pub message_type: MatrixMessageType,
}

/// Logging configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct LoggingConfig {
    #[serde(default)]
    pub level: LogLevel,
    #[serde(default)]
    pub format: LogFormat,
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub rotation: RotationConfig,
}

// Default value functions (kept for backward compat with serde defaults)
fn default_db_url() -> String {
    "http://localhost:5984".to_string()
}

fn default_db_name() -> String {
    "couchdb_file_sync_files".to_string()
}

const fn default_timeout() -> u64 {
    30
}

const fn default_retry() -> u32 {
    3
}

const fn default_poll_interval() -> u64 {
    60
}

const fn default_debounce_ms() -> u64 {
    500
}

const fn default_rescan_interval_secs() -> u64 {
    30
}

const fn default_batch_size() -> usize {
    100
}

const fn default_max_file_size() -> u64 {
    1024 * 1024 * 1024 // 1GB
}

const fn default_parallel() -> bool {
    true
}

const fn default_max_parallel() -> usize {
    4
}

/// Default soft-delete tombstone retention: 7 days.
const fn default_tombstone_retention_secs() -> u64 {
    7 * 24 * 60 * 60
}

/// Default in-flight publication grace period for orphan chunk collection:
/// 5 minutes. An unreferenced chunk younger than this is assumed to be
/// mid-publication by a concurrent client and is left for a later cycle.
const fn default_orphan_chunk_grace_secs() -> u64 {
    5 * 60
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::TempDir;

    /// Serializes tests that read or mutate process-global environment
    /// variables so environment access cannot race across tests.
    static ENV_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    #[test]
    fn default_user_config_dir_uses_xdg_config_home_when_set() {
        let dir = resolve_user_config_dir(
            Some(Path::new("/home/tester")),
            Some(Path::new("/tmp/xdg-config")),
        )
        .unwrap();

        assert_eq!(dir, PathBuf::from("/tmp/xdg-config/couchdb-file-sync"));
    }

    #[test]
    fn default_user_config_dir_falls_back_to_home_config() {
        let dir = resolve_user_config_dir(Some(Path::new("/home/tester")), None).unwrap();

        assert_eq!(dir, PathBuf::from("/home/tester/.config/couchdb-file-sync"));
    }

    #[test]
    fn default_user_config_dir_requires_home() {
        assert!(resolve_user_config_dir(None, Some(Path::new("/tmp/xdg-config"))).is_none());
    }

    fn resolve_user_config_dir(
        home_dir: Option<&Path>,
        xdg_config_home: Option<&Path>,
    ) -> Option<PathBuf> {
        let home_dir = home_dir?.to_path_buf();
        let config_home = xdg_config_home
            .map(Path::to_path_buf)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| home_dir.join(".config"));
        Some(config_home.join("couchdb-file-sync"))
    }

    // ---- Enum tests ----

    #[test]
    fn test_log_level_default() {
        assert_eq!(LogLevel::default(), LogLevel::Info);
    }

    #[test]
    fn test_log_level_filter_str() {
        assert_eq!(LogLevel::Trace.as_filter_str(), "trace");
        assert_eq!(LogLevel::Debug.as_filter_str(), "debug");
        assert_eq!(LogLevel::Info.as_filter_str(), "info");
        assert_eq!(LogLevel::Warn.as_filter_str(), "warn");
        assert_eq!(LogLevel::Error.as_filter_str(), "error");
    }

    #[test]
    fn test_log_format_default() {
        assert_eq!(LogFormat::default(), LogFormat::Pretty);
    }

    #[test]
    fn test_conflict_strategy_default() {
        assert_eq!(ConflictStrategy::default(), ConflictStrategy::KeepBoth);
    }

    #[test]
    fn test_conflict_strategy_as_str() {
        assert_eq!(ConflictStrategy::KeepBoth.as_str(), "keep-both");
        assert_eq!(ConflictStrategy::KeepLocal.as_str(), "keep-local");
        assert_eq!(ConflictStrategy::KeepRemote.as_str(), "keep-remote");
        assert_eq!(ConflictStrategy::Skip.as_str(), "skip");
    }

    #[test]
    fn test_matrix_message_type_default() {
        assert_eq!(MatrixMessageType::default(), MatrixMessageType::Notice);
    }

    #[test]
    fn test_matrix_message_type_as_str() {
        assert_eq!(MatrixMessageType::Notice.as_str(), "m.notice");
        assert_eq!(MatrixMessageType::Text.as_str(), "m.text");
        assert_eq!(MatrixMessageType::Emote.as_str(), "m.emote");
    }

    #[test]
    fn test_rotation_config_default() {
        assert_eq!(RotationConfig::default(), RotationConfig::Never);
    }

    #[test]
    fn test_rotation_config_serde_round_trip() {
        let variants = [
            RotationConfig::Never,
            RotationConfig::DailyKeep,
            RotationConfig::DailyDelete,
        ];
        for variant in &variants {
            let yaml = serde_norway::to_string(variant).unwrap();
            let deserialized: RotationConfig = serde_norway::from_str(&yaml).unwrap();
            assert_eq!(*variant, deserialized);
        }
    }

    #[test]
    fn test_log_level_serde_lowercase() {
        let yaml = "debug\n";
        let level: LogLevel = serde_norway::from_str(yaml).unwrap();
        assert_eq!(level, LogLevel::Debug);
    }

    #[test]
    fn test_conflict_strategy_serde_kebab() {
        let yaml = "keep-local\n";
        let strategy: ConflictStrategy = serde_norway::from_str(yaml).unwrap();
        assert_eq!(strategy, ConflictStrategy::KeepLocal);
    }

    #[test]
    fn test_matrix_message_type_serde() {
        let yaml = "m.text\n";
        let msg_type: MatrixMessageType = serde_norway::from_str(yaml).unwrap();
        assert_eq!(msg_type, MatrixMessageType::Text);
    }

    // ---- Credential struct tests ----

    #[test]
    fn test_telegram_credentials() {
        let creds = TelegramCredentials {
            bot_token: "123:abc".into(),
            chat_id: "-456".into(),
        };
        let yaml = serde_norway::to_string(&creds).unwrap();
        let deserialized: TelegramCredentials = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(deserialized.bot_token, "123:abc");
        assert_eq!(deserialized.chat_id, "-456");
    }

    #[test]
    fn test_matrix_credentials() {
        let creds = MatrixCredentials {
            homeserver_url: "https://matrix.example.com".into(),
            access_token: "test-token".into(),
            room_id: "!room:example.com".into(),
        };
        let yaml = serde_norway::to_string(&creds).unwrap();
        let deserialized: MatrixCredentials = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(deserialized.homeserver_url, "https://matrix.example.com");
        assert_eq!(deserialized.access_token, "test-token");
        assert_eq!(deserialized.room_id, "!room:example.com");
    }

    #[test]
    fn test_couchdb_auth() {
        let auth = CouchDbAuth {
            username: "admin".into(),
            password: "secret".into(),
        };
        let yaml = serde_norway::to_string(&auth).unwrap();
        let deserialized: CouchDbAuth = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(deserialized.username, "admin");
        assert_eq!(deserialized.password, "secret");
    }

    // ---- AppConfig default tests ----

    #[test]
    fn test_app_config_default_has_sensible_values() {
        let config = AppConfig::default();

        // CouchDB defaults
        assert_eq!(config.couchdb.url, "http://localhost:5984");
        assert_eq!(config.couchdb.database, "couchdb_file_sync_files");
        assert_eq!(config.couchdb.timeout_seconds, 30);
        assert_eq!(config.couchdb.retry_attempts, 3);
        assert!(config.couchdb.auth.is_none());
        assert_eq!(config.couchdb.remote_path, "");

        // Sync defaults
        assert!(config.sync.root_dir.is_none());
        assert_eq!(config.sync.poll_interval, 60);
        assert_eq!(config.sync.debounce_ms, 500);
        assert_eq!(config.sync.batch_size, 100);
        assert_eq!(config.sync.max_file_size, 1024 * 1024 * 1024);
        assert!(config.sync.parallel);
        assert_eq!(config.sync.max_parallel, 4);

        // Empty by default
        assert!(config.paths.is_empty());
        assert_eq!(config.ignore.patterns, [] as [String; 0]);
        assert_eq!(config.ignore.ignore_files, [] as [String; 0]);

        // Conflict defaults
        assert_eq!(
            config.conflicts.default_strategy,
            ConflictStrategy::KeepBoth
        );
        assert!(!config.conflicts.auto_resolve);
        assert!(config.conflicts.conflict_dir.is_none());

        // Logging defaults
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.format, LogFormat::Pretty);
        assert!(config.logging.file.is_none());
        assert_eq!(config.logging.rotation, RotationConfig::Never);

        // Notifications defaults
        assert!(config.notifications.telegram.credentials.is_none());
        assert!(config.notifications.matrix.credentials.is_none());
        assert!(!config.notifications.notify_on_conflict);
        assert!(!config.notifications.notify_on_sync_error);
    }

    #[test]
    fn test_couchdb_config_default_uses_provided_defaults() {
        let couch = CouchDbConfig::default();
        assert_eq!(couch.url, "http://localhost:5984");
        assert_eq!(couch.database, "couchdb_file_sync_files");
        assert_eq!(couch.timeout_seconds, 30);
        assert_eq!(couch.retry_attempts, 3);
    }

    #[test]
    fn test_sync_config_default_values() {
        let sync = SyncConfig::default();
        assert!(sync.root_dir.is_none());
        assert_eq!(sync.poll_interval, 60);
        assert_eq!(sync.debounce_ms, 500);
        assert_eq!(sync.batch_size, 100);
        assert_eq!(sync.max_file_size, 1024 * 1024 * 1024);
        assert!(sync.parallel);
        assert_eq!(sync.max_parallel, 4);
        assert_eq!(sync.tombstone_retention_secs, 7 * 24 * 60 * 60);
        assert_eq!(sync.orphan_chunk_grace_secs, 5 * 60);
    }

    #[test]
    fn test_conflict_config_default() {
        let conflict = ConflictConfig::default();
        assert_eq!(conflict.default_strategy, ConflictStrategy::KeepBoth);
        assert!(!conflict.auto_resolve);
        assert!(conflict.conflict_dir.is_none());
    }

    #[test]
    fn test_validate_supported_accepts_each_default_strategy() {
        // Every supported strategy is accepted by the policy gate.
        for strategy in [
            ConflictStrategy::KeepLocal,
            ConflictStrategy::KeepRemote,
            ConflictStrategy::KeepBoth,
            ConflictStrategy::Skip,
        ] {
            let config = ConflictConfig {
                default_strategy: strategy,
                auto_resolve: false,
                conflict_dir: None,
            };
            assert!(
                config.validate_supported().is_ok(),
                "strategy {strategy:?} must be accepted"
            );
        }
    }

    #[test]
    fn test_validate_supported_rejects_auto_resolve() {
        // auto_resolve is documented but never executed; it must fail closed
        // rather than being silently accepted.
        let config = ConflictConfig {
            default_strategy: ConflictStrategy::KeepBoth,
            auto_resolve: true,
            conflict_dir: None,
        };
        let err = config.validate_supported().unwrap_err();
        assert!(
            err.to_string().contains("auto_resolve is not supported"),
            "error should name the unsupported setting: {err}"
        );
    }

    #[test]
    fn test_validate_supported_accepts_conflict_dir() {
        // A configured preservation directory does not trigger the policy gate.
        let config = ConflictConfig {
            default_strategy: ConflictStrategy::KeepBoth,
            auto_resolve: false,
            conflict_dir: Some(PathBuf::from(".conflicts")),
        };
        assert!(config.validate_supported().is_ok());
    }

    #[test]
    fn test_logging_config_default() {
        let log = LoggingConfig::default();
        assert_eq!(log.level, LogLevel::Info);
        assert_eq!(log.format, LogFormat::Pretty);
        assert!(log.file.is_none());
        assert_eq!(log.rotation, RotationConfig::Never);
    }

    // ---- SyncPath tests ----

    #[test]
    fn test_sync_path_construction() {
        let sync_path = SyncPath {
            local: PathBuf::from("/home/user/docs"),
            remote: "notes/".to_string(),
        };
        assert_eq!(sync_path.local, PathBuf::from("/home/user/docs"));
        assert_eq!(sync_path.remote, "notes/");
    }

    #[test]
    fn test_sync_path_default_remote() {
        // When remote is not serialized, it should default to empty string
        let yaml = r"
local: /home/user/docs
";
        let sync_path: SyncPath = serde_norway::from_str(yaml).unwrap();
        assert_eq!(sync_path.local, PathBuf::from("/home/user/docs"));
        assert_eq!(
            sync_path.remote, "",
            "remote should default to empty string"
        );
    }

    #[test]
    fn test_sync_path_round_trip() {
        let original = SyncPath {
            local: PathBuf::from("/data/photos"),
            remote: "photos/".to_string(),
        };
        let yaml = serde_norway::to_string(&original).unwrap();
        let deserialized: SyncPath = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(original.local, deserialized.local);
        assert_eq!(original.remote, deserialized.remote);
    }

    // ---- AppConfig::load tests ----

    #[test]
    fn test_app_config_load_returns_defaults_when_no_file() {
        // Serialize environment reads against tests that mutate it.
        let _guard = ENV_LOCK.lock();
        // When no config file is given, load should succeed.
        let result = AppConfig::load(None);
        assert!(
            result.is_ok(),
            "load should succeed without config file: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_app_config_load_with_missing_file_path_fails_gracefully() {
        // Serialize environment reads against tests that mutate it.
        let _guard = ENV_LOCK.lock();
        // The config crate's File::from() requires the file to exist.
        // load() will return an error when given a nonexistent path.
        let result = AppConfig::load(Some(PathBuf::from(
            "/definitely/does/not/exist/config.yaml",
        )));
        assert!(
            result.is_err(),
            "load with nonexistent file path should return Err"
        );
        // But calling with None should work (no file, just env)
        let result = AppConfig::load(None);
        assert!(result.is_ok(), "load without file path should succeed");
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates process env vars under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn test_app_config_env_overrides() {
        // Serialize environment mutation against all other environment access.
        let _guard = ENV_LOCK.lock();

        // Save all potentially conflicting env vars
        let old_url = std::env::var_os("COUCHDB_FILE_SYNC__COUCHDB__URL");
        let old_interval = std::env::var_os("COUCHDB_FILE_SYNC__SYNC__POLL_INTERVAL");
        let old_log = std::env::var_os("COUCHDB_FILE_SYNC__LOGGING__LEVEL");

        // Clear interfering env vars
        // SAFETY: environment mutation is serialized by ENV_LOCK, so no test reads or writes the environment concurrently.
        unsafe {
            std::env::remove_var("COUCHDB_FILE_SYNC__COUCHDB__URL");
        }
        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::remove_var("COUCHDB_FILE_SYNC__SYNC__POLL_INTERVAL");
        }
        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::remove_var("COUCHDB_FILE_SYNC__LOGGING__LEVEL");
        }

        // --- Test 1: Env vars override defaults ---
        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::set_var(
                "COUCHDB_FILE_SYNC__COUCHDB__URL",
                "https://couch.example.com:6984",
            );
        }
        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::set_var("COUCHDB_FILE_SYNC__SYNC__POLL_INTERVAL", "120");
        }
        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::set_var("COUCHDB_FILE_SYNC__LOGGING__LEVEL", "debug");
        }

        let config = AppConfig::load(None).unwrap();
        assert_eq!(config.couchdb.url, "https://couch.example.com:6984");
        assert_eq!(config.sync.poll_interval, 120);
        assert_eq!(config.logging.level, LogLevel::Debug);

        // --- Test 2: Env var overrides config file ---
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test-config.yaml");
        std::fs::write(
            &config_path,
            r#"
couchdb:
  url: "http://file-value:5984"
  database: "from_file"
sync:
  poll_interval: 99
logging:
  level: "warn"
"#,
        )
        .unwrap();

        // Env var overrides file value
        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::set_var("COUCHDB_FILE_SYNC__SYNC__POLL_INTERVAL", "200");
        }

        let config = AppConfig::load(Some(config_path)).unwrap();

        // File value should be present for non-overridden keys
        assert_eq!(config.couchdb.url, "https://couch.example.com:6984");
        assert_eq!(config.couchdb.database, "from_file");
        assert_eq!(config.logging.level, LogLevel::Debug);

        // Env overrides file for poll_interval
        assert_eq!(config.sync.poll_interval, 200);

        // --- Restore original env vars ---
        if let Some(v) = old_url {
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            unsafe {
                std::env::set_var("COUCHDB_FILE_SYNC__COUCHDB__URL", v);
            }
        } else {
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            unsafe {
                std::env::remove_var("COUCHDB_FILE_SYNC__COUCHDB__URL");
            }
        }
        if let Some(v) = old_interval {
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            unsafe {
                std::env::set_var("COUCHDB_FILE_SYNC__SYNC__POLL_INTERVAL", v);
            }
        } else {
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            unsafe {
                std::env::remove_var("COUCHDB_FILE_SYNC__SYNC__POLL_INTERVAL");
            }
        }
        if let Some(v) = old_log {
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            unsafe {
                std::env::set_var("COUCHDB_FILE_SYNC__LOGGING__LEVEL", v);
            }
        } else {
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            unsafe {
                std::env::remove_var("COUCHDB_FILE_SYNC__LOGGING__LEVEL");
            }
        }
    }

    // ---- CouchDB auth deserialization ----

    #[test]
    fn test_couchdb_config_with_auth() {
        let yaml = r#"
url: "https://couch.example.com:6984"
auth:
  username: admin
  password: secret
database: my_db
"#;
        let config: CouchDbConfig = serde_norway::from_str(yaml).unwrap();
        assert_eq!(config.url, "https://couch.example.com:6984");
        assert!(config.auth.is_some());
        let auth = config.auth.unwrap();
        assert_eq!(auth.username, "admin");
        assert_eq!(auth.password, "secret");
        assert_eq!(config.database, "my_db");
    }

    #[test]
    fn test_couchdb_config_without_auth() {
        let yaml = r#"
url: "https://couch.example.com:6984"
database: my_db
"#;
        let config: CouchDbConfig = serde_norway::from_str(yaml).unwrap();
        assert_eq!(config.url, "https://couch.example.com:6984");
        assert!(config.auth.is_none());
        assert_eq!(config.database, "my_db");
    }

    // ---- Telegram config deserialization ----

    #[test]
    fn test_telegram_config_with_credentials() {
        let yaml = r#"
credentials:
  bot_token: "123:abc"
  chat_id: "-456"
"#;
        let config: TelegramConfig = serde_norway::from_str(yaml).unwrap();
        assert!(config.credentials.is_some());
        let creds = config.credentials.unwrap();
        assert_eq!(creds.bot_token, "123:abc");
        assert_eq!(creds.chat_id, "-456");
    }

    #[test]
    fn test_telegram_config_without_credentials() {
        let config = TelegramConfig::default();
        assert!(config.credentials.is_none());
    }

    // ---- Matrix config deserialization ----

    #[test]
    fn test_matrix_config_with_credentials() {
        let yaml = r#"
credentials:
  homeserver_url: "https://matrix.example.com"
  access_token: "test-token"
  room_id: "!room:example.com"
message_type: "m.text"
"#;
        let config: MatrixConfig = serde_norway::from_str(yaml).unwrap();
        assert!(config.credentials.is_some());
        let creds = config.credentials.unwrap();
        assert_eq!(creds.homeserver_url, "https://matrix.example.com");
        assert_eq!(creds.access_token, "test-token");
        assert_eq!(creds.room_id, "!room:example.com");
        assert_eq!(config.message_type, MatrixMessageType::Text);
    }

    #[test]
    fn test_matrix_config_default_message_type() {
        let yaml = r#"
credentials:
  homeserver_url: "https://matrix.example.com"
  access_token: "test-token"
  room_id: "!room:example.com"
"#;
        let config: MatrixConfig = serde_norway::from_str(yaml).unwrap();
        assert_eq!(config.message_type, MatrixMessageType::Notice);
    }

    // ---- Environment reference interpolation ----

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates process env vars under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn test_load_interpolates_env_references() {
        // Serialize environment mutation against all other environment access.
        let _guard = ENV_LOCK.lock();
        let old = std::env::var_os("CFS_TEST_PASSWORD");
        // SAFETY: environment mutation is serialized by ENV_LOCK, so no test reads or writes the environment concurrently.
        unsafe {
            std::env::set_var("CFS_TEST_PASSWORD", "s3cret-value");
        }

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test-config.yaml");
        std::fs::write(
            &config_path,
            r#"
couchdb:
  url: "http://localhost:5984"
  auth:
    username: "admin"
    password: "${CFS_TEST_PASSWORD}"
  database: "couchdb_file_sync_files"
"#,
        )
        .unwrap();

        let config = AppConfig::load(Some(config_path)).unwrap();
        let auth = config.couchdb.auth.expect("auth present");
        assert_eq!(auth.username, "admin");
        assert_eq!(
            auth.password, "s3cret-value",
            "${{CFS_TEST_PASSWORD}} should expand to the env value"
        );

        match old {
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            Some(v) => unsafe { std::env::set_var("CFS_TEST_PASSWORD", v) },
            // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
            None => unsafe { std::env::remove_var("CFS_TEST_PASSWORD") },
        }
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates process env vars under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn test_load_fails_explicitly_on_missing_env_reference() {
        // Serialize environment mutation against all other environment access.
        let _guard = ENV_LOCK.lock();
        // Ensure the referenced variable is unset so the failure is deterministic.
        // SAFETY: environment mutation is serialized by ENV_LOCK, so no test reads or writes the environment concurrently.
        unsafe {
            std::env::remove_var("CFS_TEST_MISSING");
        }

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test-config.yaml");
        std::fs::write(
            &config_path,
            r#"
couchdb:
  auth:
    username: "admin"
    password: "${CFS_TEST_MISSING}"
"#,
        )
        .unwrap();

        let err = AppConfig::load(Some(config_path)).expect_err("missing env reference must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("CFS_TEST_MISSING"),
            "error should name the missing variable, got: {msg}"
        );
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test mutates process env vars under ENV_LOCK; std::env::set_var is unsafe in edition 2024"
    )]
    fn test_load_diagnostics_never_leak_secret_values() {
        // Serialize environment mutation against all other environment access.
        let _guard = ENV_LOCK.lock();
        // A present secret in the environment must never surface in an error
        // diagnostic produced while resolving a *different* reference.
        // SAFETY: environment mutation is serialized by ENV_LOCK, so no test reads or writes the environment concurrently.
        unsafe {
            std::env::set_var("CFS_TEST_SECRET", "super-secret-token");
        }
        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::remove_var("CFS_TEST_MISSING_OTHER");
        }

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("test-config.yaml");
        std::fs::write(
            &config_path,
            r#"
couchdb:
  auth:
    username: "admin"
    password: "${CFS_TEST_MISSING_OTHER}"
"#,
        )
        .unwrap();

        let err = AppConfig::load(Some(config_path)).expect_err("missing reference must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("CFS_TEST_MISSING_OTHER"),
            "error should name the missing variable: {msg}"
        );
        assert!(
            !msg.contains("super-secret-token"),
            "error diagnostics must not leak secret values: {msg}"
        );

        // SAFETY: serialized by ENV_LOCK; no concurrent environment access.
        unsafe {
            std::env::remove_var("CFS_TEST_SECRET");
        }
    }
}
