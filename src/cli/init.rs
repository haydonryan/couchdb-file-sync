use crate::local::LocalDb;
use anyhow::Result;
use std::path::Path;
use tracing::info;

use super::commands::PathConfigured;

/// Initialize a new sync directory.
///
/// # Errors
///
/// Returns an error if the embedded config template cannot be read or the
/// initial ignore file cannot be written.
pub async fn init(
    path: &Path,
    _db_url: Option<String>,
    _db_name: Option<String>,
    path_configured: PathConfigured,
) -> Result<()> {
    info!(
        "Initializing CouchDB File Sync directory: {}",
        path.display()
    );

    let new_db_path = path.join(".couchdb-file-sync").join("state.db");
    let old_db_path = path.join(".couchfs").join("state.db");
    if tokio::fs::try_exists(&new_db_path).await? || tokio::fs::try_exists(&old_db_path).await? {
        println!(
            "✓ Already initialized (state database exists) in {}",
            path.display()
        );
        return Ok(());
    }

    // Create directory if it doesn't exist
    if !tokio::fs::try_exists(path).await? {
        tokio::fs::create_dir_all(path).await?;
    }

    // Create .couchdb-file-sync subdirectory for state
    let state_dir = path.join(".couchdb-file-sync");
    tokio::fs::create_dir_all(&state_dir).await?;

    // Create .sync-ignore if it doesn't exist
    let sync_ignore = path.join(".sync-ignore");
    if !tokio::fs::try_exists(&sync_ignore).await? {
        let default_ignore = r"# CouchDB File Sync ignore patterns
# Add files/directories to ignore (gitignore-style syntax)

# CouchDB File Sync internal files
.couchdb-file-sync/
.couchfs/
couchdb-file-sync.yaml
couchfs.yaml

# Common build artifacts
*.log
*.tmp
*.swp
*~
.DS_Store
Thumbs.db

# Version control
.git/
.svn/
.hg/

# IDE
.idea/
.vscode/
*.iml

# Dependencies
node_modules/
target/
";
        tokio::fs::write(&sync_ignore, default_ignore).await?;
    }

    // Create initial database. `LocalDb::open` performs blocking SQLite I/O,
    // so run it on tokio's blocking thread pool instead of stalling the async
    // executor.
    let db_path = state_dir.join("state.db");
    let db_path_for_open = db_path.clone();
    tokio::task::spawn_blocking(move || LocalDb::open(&db_path_for_open)).await??;

    println!("✓ Initialized CouchDB File Sync in {}", path.display());
    println!("  State database: {}", db_path.display());
    println!("  Ignore file: {}", sync_ignore.display());
    println!();
    println!("Next steps:");
    if path_configured == PathConfigured::Configured {
        println!("  1. Run: couchdb-file-sync sync {}", path.display());
    } else {
        println!("  1. Add this path to your config file (couchdb-file-sync.yaml) under `paths`");
        println!("  2. Run: couchdb-file-sync sync {}", path.display());
    }

    Ok(())
}
