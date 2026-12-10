//! Blocking filesystem primitives for scanner work executed on tokio's
//! blocking thread pool.
//!
//! This module intentionally contains no async functions: the scanner's
//! blocking walk and hash helpers call these primitives only from
//! `spawn_blocking` closures, so the async executor never runs them directly.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

/// Read file metadata synchronously.
pub fn metadata(path: &Path) -> io::Result<Metadata> {
    std::fs::metadata(path)
}

/// Open a file synchronously for streaming reads.
pub fn open_file(path: &Path) -> io::Result<File> {
    std::fs::File::open(path)
}

/// Length in bytes of a metadata snapshot.
#[must_use]
pub fn metadata_len(metadata: &Metadata) -> u64 {
    metadata.len()
}
