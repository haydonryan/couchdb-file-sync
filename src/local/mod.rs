use anyhow::Result;
use std::io::ErrorKind;
use std::path::Path;

pub mod db;
mod fs_io;
pub mod scanner;
pub mod watcher;

pub use db::{LocalDb, RemoteRebuildJournal, SyncIdentityCheck};
pub use fs_io::metadata_len;
pub use scanner::{Scanner, compute_bytes_hash, compute_file_hash, compute_file_hash_blocking};
pub use watcher::{AsyncFileWatcher, FileWatcher, WatcherEvent};

/// Read metadata for `path`, treating a missing file as absence.
///
/// # Errors
///
/// Returns an error for I/O failures other than `NotFound`, so a permission or
/// transient filesystem error is surfaced instead of silently treated as a
/// missing file.
pub fn metadata_if_present_blocking(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match fs_io::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Async counterpart of [`metadata_if_present_blocking`].
///
/// # Errors
///
/// Returns an error for I/O failures other than `NotFound`.
pub async fn metadata_if_present(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
