pub mod cli;
pub mod config;
pub mod couchdb;
pub mod local;
pub mod logging;
pub mod matrix;
pub mod models;
pub mod notify;
pub mod sync;
pub mod telegram;

#[doc(hidden)]
pub mod test_support;

// Re-export commonly used types
pub use config::AppConfig;
pub use couchdb::CouchDb;
pub use local::LocalDb;
pub use models::{Change, Conflict, FileDoc, FileState, ResolutionStrategy};
pub use sync::{SyncEngine, SyncReport};

/// Abort and join fake-server connection tasks so a panic inside a connection
/// handler surfaces instead of being dropped with its `JoinHandle`.
#[cfg(test)]
pub(crate) async fn drain_connection_tasks(mut tasks: tokio::task::JoinSet<()>) {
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
