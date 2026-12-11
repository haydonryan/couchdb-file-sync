use crate::models::{Change, IgnoreMatcher, SyncDirPath};
use anyhow::Result;
use notify_debouncer_full::{
    DebounceEventResult, DebouncedEvent, Debouncer, RecommendedCache, new_debouncer,
    notify::{EventKind, RecommendedWatcher, RecursiveMode},
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, error, info, trace, warn};

/// File system watcher with debouncing
#[derive(Debug)]
pub struct FileWatcher {
    root_dir: SyncDirPath,
    /// The debouncer is stored to keep the watcher alive; dropped on `FileWatcher::drop`.
    _debouncer: Option<Debouncer<RecommendedWatcher, RecommendedCache>>,
    event_rx: mpsc::Receiver<WatcherEvent>,
}

/// Events emitted by the file watcher
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherEvent {
    FileCreated(PathBuf),
    FileModified(PathBuf),
    FileDeleted(PathBuf),
    FileRenamed(PathBuf, PathBuf), // from, to
}

/// How often the "dropped file-watcher event" warning may fire while the
/// internal 100-capacity event channel stays full. Repeated drops during a
/// burst are pulled into a single rate-limited warning instead of spamming
/// the log per dropped event.
const DROP_WARN_INTERVAL: Duration = Duration::from_secs(1);

/// A minimal cooldown guard: once a warning fires, further warnings are
/// suppressed until `interval` has elapsed since the last emitted warning.
struct RateLimitedWarn {
    interval: Duration,
    last: Mutex<Option<Instant>>,
}

impl RateLimitedWarn {
    const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: Mutex::new(None),
        }
    }

    /// Returns `true` when a warning may be emitted now, claiming the cooldown
    /// so concurrent callers cannot all log at once.
    fn should_emit(&self) -> bool {
        // Recover the inner value if another thread panicked while holding the
        // lock (Mutex poisoning) instead of panicking on the live watcher hot path.
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if let Some(prev) = *last
            && now.duration_since(prev) < self.interval
        {
            return false;
        }
        *last = Some(now);
        true
    }
}

/// Couples the debounced-event channel with the rate-limited drop warning so
/// every `try_send` failure in `process_event` routes through a single,
/// rate-limited warning point instead of being silently discarded.
///
/// When the internal event channel is full (a burst larger than its capacity),
/// the event is dropped AND an overflow notice is signalled on `overflow_tx`.
/// The live sync loop consumes that notice and schedules a bounded
/// reconciliation rescan, so the dropped events are not lost to sync forever.
struct EventSender {
    tx: mpsc::Sender<WatcherEvent>,
    /// Capacity-1 overflow notice consumed by the live loop to trigger a
    /// reconciliation rescan after an event burst drops watcher events.
    overflow_tx: mpsc::Sender<()>,
    drop_warn: RateLimitedWarn,
}

impl EventSender {
    const fn new(
        tx: mpsc::Sender<WatcherEvent>,
        overflow_tx: mpsc::Sender<()>,
        warn_interval: Duration,
    ) -> Self {
        Self {
            tx,
            overflow_tx,
            drop_warn: RateLimitedWarn::new(warn_interval),
        }
    }

    /// Try to enqueue `event`; on failure log a rate-limited warning and signal
    /// an overflow notice rather than silently dropping the event (which would
    /// otherwise be lost to sync).
    fn send(&self, event: WatcherEvent) {
        if let Err(err) = self.tx.try_send(event) {
            if self.drop_warn.should_emit() {
                warn!(
                    error = %err,
                    "dropped file-watcher event: internal event channel is full; scheduling reconciliation to recover the lost change"
                );
            }
            // Signal overflow so the live loop schedules a bounded rescan that
            // recovers the dropped change(s). `try_send` on the capacity-1
            // notice coalesces a burst into a single pending reconciliation.
            let _ = self.overflow_tx.try_send(());
        }
    }
}

impl FileWatcher {
    /// Create a new file watcher.
    ///
    /// `shared_policy` is the live, reloadable ignore policy shared with the
    /// sync engine. `ignore_files` lists the root-relative paths (e.g.
    /// `.sync-ignore`) whose edits should trigger a live policy reload. When
    /// such a file changes, `reload` is invoked to rebuild the policy, the
    /// result is written back into `shared_policy`, and a reconciliation
    /// notice is signalled on `overflow_tx` so the live loop rescans with the
    /// new rules. A reload failure keeps the previous (last-good) policy and
    /// logs an error rather than silently exposing files.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying notify debouncer cannot be created.
    pub fn new(
        root_dir: SyncDirPath,
        shared_policy: Arc<RwLock<IgnoreMatcher>>,
        ignore_files: Vec<PathBuf>,
        reload: Arc<dyn Fn() -> anyhow::Result<IgnoreMatcher> + Send + Sync>,
        debounce_ms: u64,
        overflow_tx: mpsc::Sender<()>,
    ) -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel(100);
        let closure_policy = shared_policy;
        // Clone the overflow channel so the reload path can signal a
        // reconciliation rescan independently of the drop-warning sender.
        let reload_signal = overflow_tx.clone();
        let root = root_dir.clone();
        let sender = EventSender::new(event_tx, overflow_tx, DROP_WARN_INTERVAL);
        let mut debouncer = new_debouncer(
            Duration::from_millis(debounce_ms),
            None,
            move |result: DebounceEventResult| match result {
                Ok(events) => {
                    for event in events {
                        // An edit to a configured ignore file must reload the
                        // live policy and reconcile, not be synced as content.
                        if is_ignore_file_event(&event, &ignore_files, &root) {
                            match reload() {
                                Ok(new_policy) => {
                                    let Ok(mut guard) = closure_policy.write() else {
                                        error!(
                                            "Ignore policy lock poisoned; keeping previous policy"
                                        );
                                        continue;
                                    };
                                    *guard = new_policy;
                                    info!("Reloaded ignore policy after ignore-file change");
                                    let _ = reload_signal.try_send(());
                                }
                                Err(e) => {
                                    error!(
                                        "Ignore-file change failed to reload policy (keeping previous policy): {}",
                                        e
                                    );
                                }
                            }
                            continue;
                        }
                        let Ok(current) = closure_policy.read() else {
                            error!("Ignore policy lock poisoned; skipping event");
                            continue;
                        };
                        process_event(event, &sender, &current, &root);
                    }
                }
                Err(errors) => {
                    for error in errors {
                        error!("Watcher error: {:?}", error);
                    }
                }
            },
        )?;

        // Start watching
        debouncer.watch(root_dir.as_path(), RecursiveMode::Recursive)?;
        debug!(
            "Started watching directory: {}",
            root_dir.as_path().display()
        );

        // Stored in the struct so Drop cleans up the watcher thread.

        Ok(Self {
            root_dir,
            _debouncer: Some(debouncer),
            event_rx,
        })
    }

    /// Get the event receiver
    pub const fn events(&mut self) -> &mut mpsc::Receiver<WatcherEvent> {
        &mut self.event_rx
    }

    /// Convert watcher events to changes
    #[must_use]
    pub fn event_to_change(&self, event: WatcherEvent) -> Option<Change> {
        match event {
            WatcherEvent::FileCreated(path) => {
                let relative = self.relative_utf8(&path)?;
                Some(Change::local_created(relative, String::new(), 0))
            }
            WatcherEvent::FileModified(path) => {
                let relative = self.relative_utf8(&path)?;
                Some(Change::local_modified(relative, String::new(), 0))
            }
            WatcherEvent::FileDeleted(path) => {
                let relative = self.relative_utf8(&path)?;
                Some(Change::local_deleted(relative))
            }
            WatcherEvent::FileRenamed(_from, to) => {
                let to_relative = self.relative_utf8(&to)?;
                Some(Change::local_created(to_relative, String::new(), 0))
            }
        }
    }

    /// Get path relative to root
    fn relative_path(&self, path: &Path) -> Option<PathBuf> {
        path.strip_prefix(self.root_dir.as_path()).map_or_else(
            |_| {
                debug!(
                    "Watcher event path {:?} is outside the sync root {:?}; ignoring it",
                    path,
                    self.root_dir.as_path()
                );
                None
            },
            |relative| Some(relative.to_path_buf()),
        )
    }

    /// Return the root-relative path as a UTF-8 string, or `None` when it
    /// cannot be represented losslessly (invalid UTF-8). The event is dropped
    /// rather than lossily converted: `to_string_lossy` would alias the file
    /// with a distinct replacement-character name, and the scanner already
    /// rejects such files, so there is no valid syncable representation to
    /// emit.
    fn relative_utf8(&self, path: &Path) -> Option<String> {
        let relative = self.relative_path(path)?;
        relative.to_str().map_or_else(
            || {
                warn!(
                    "Ignoring watcher event for non-UTF-8 relative path {:?}: cannot represent it losslessly",
                    relative
                );
                None
            },
            |s| Some(s.to_owned()),
        )
    }
}

/// Returns true when any of `event`'s paths is one of the configured ignore
/// files (root-relative), meaning the edit should reload the live policy
/// rather than be treated as syncable content.
fn is_ignore_file_event(event: &DebouncedEvent, ignore_files: &[PathBuf], root: &Path) -> bool {
    ignore_files.iter().any(|ignore_file| {
        event.paths.iter().any(|path| {
            path.strip_prefix(root).map_or_else(
                |_| {
                    debug!(
                        "Watcher event path {:?} is outside the sync root {:?}; ignoring it",
                        path, root
                    );
                    false
                },
                |relative| relative == ignore_file.as_path(),
            )
        })
    })
}

/// Process a debounced event and send to channel.
///
/// Takes the event by value so each path can move into its owned
/// [`WatcherEvent`] instead of copying it.
fn process_event(
    event: DebouncedEvent,
    sender: &EventSender,
    matcher: &IgnoreMatcher,
    root: &Path,
) {
    let DebouncedEvent { event, .. } = event;
    match event.kind {
        EventKind::Create(_) => {
            for path in event.paths {
                if should_ignore(&path, matcher, root) {
                    continue;
                }
                sender.send(WatcherEvent::FileCreated(path));
            }
        }
        EventKind::Modify(modify_kind) => {
            use notify_debouncer_full::notify::event::ModifyKind;

            match modify_kind {
                ModifyKind::Name(rename_mode) => {
                    use notify_debouncer_full::notify::event::RenameMode;
                    match rename_mode {
                        RenameMode::From => {
                            // File was renamed FROM this path (treat as delete)
                            for path in event.paths {
                                if should_ignore(&path, matcher, root) {
                                    continue;
                                }
                                sender.send(WatcherEvent::FileDeleted(path));
                            }
                        }
                        RenameMode::To => {
                            // File was renamed TO this path (treat as create)
                            for path in event.paths {
                                if should_ignore(&path, matcher, root) {
                                    continue;
                                }
                                sender.send(WatcherEvent::FileCreated(path));
                            }
                        }
                        RenameMode::Both => {
                            // Both paths in one event - first is old, second is new.
                            let mut paths = event.paths.into_iter();
                            let Some(from) = paths.next() else {
                                return;
                            };
                            let Some(to) = paths.next() else {
                                return;
                            };
                            if !should_ignore(&from, matcher, root) {
                                sender.send(WatcherEvent::FileDeleted(from));
                            }
                            if !should_ignore(&to, matcher, root) {
                                sender.send(WatcherEvent::FileCreated(to));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {
                    // All other modifications (content changes, metadata, etc.)
                    for path in event.paths {
                        if should_ignore(&path, matcher, root) {
                            continue;
                        }
                        sender.send(WatcherEvent::FileModified(path));
                    }
                }
            }
        }
        EventKind::Remove(_) => {
            for path in event.paths {
                if should_ignore(&path, matcher, root) {
                    continue;
                }
                sender.send(WatcherEvent::FileDeleted(path));
            }
        }
        _ => {}
    }
}

/// Check if a path should be ignored
fn should_ignore(path: &Path, matcher: &IgnoreMatcher, root: &Path) -> bool {
    // Get relative path
    let Ok(relative) = path.strip_prefix(root) else {
        return true; // Ignore if not under root
    };

    // A root-directory event strips to an empty root-relative path. macOS
    // FSEvents emits such an event for the watched root itself; it is not a
    // syncable file, and forwarding it would emit an empty-path change.
    if relative.as_os_str().is_empty() {
        trace!("Ignoring root-directory watcher event: {}", path.display());
        return true;
    }

    // Check ignore patterns
    if matcher.should_ignore(relative) {
        trace!("Ignoring path: {}", path.display());
        return true;
    }

    false
}

/// Async file watcher that integrates with tokio
#[derive(Debug)]
pub struct AsyncFileWatcher {
    inner: FileWatcher,
}

impl AsyncFileWatcher {
    /// Create and start watching
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying [`FileWatcher`] cannot be created.
    pub fn start(
        root_dir: SyncDirPath,
        shared_policy: Arc<RwLock<IgnoreMatcher>>,
        ignore_files: Vec<PathBuf>,
        reload: Arc<dyn Fn() -> anyhow::Result<IgnoreMatcher> + Send + Sync>,
        debounce_ms: u64,
        overflow_tx: mpsc::Sender<()>,
    ) -> Result<Self> {
        let inner = FileWatcher::new(
            root_dir,
            shared_policy,
            ignore_files,
            reload,
            debounce_ms,
            overflow_tx,
        )?;
        Ok(Self { inner })
    }

    /// Get next event
    pub async fn next_event(&mut self) -> Option<WatcherEvent> {
        self.inner.events().recv().await
    }

    /// Convert watcher events to changes
    #[must_use]
    pub fn event_to_change(&self, event: WatcherEvent) -> Option<Change> {
        self.inner.event_to_change(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ChangeSource, ChangeType};
    use notify_debouncer_full::notify::event::{
        CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode,
    };
    use notify_debouncer_full::notify::{Event, EventKind};
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tracing::subscriber::with_default;
    use tracing_subscriber::fmt::writer::MakeWriter;

    // -----------------------------------------------------------------------
    // Helper: construct a minimal FileWatcher for testing
    // -----------------------------------------------------------------------
    fn test_watcher(root: &Path) -> FileWatcher {
        let (_tx, event_rx) = tokio::sync::mpsc::channel(100);
        FileWatcher {
            root_dir: SyncDirPath::new(root).expect("valid test root"),
            _debouncer: None,
            event_rx,
        }
    }

    fn debounced_event(kind: EventKind, paths: Vec<PathBuf>) -> DebouncedEvent {
        DebouncedEvent {
            event: Event {
                kind,
                paths,
                attrs: notify_debouncer_full::notify::event::EventAttributes::default(),
            },
            time: Instant::now(),
        }
    }

    // -----------------------------------------------------------------------
    // relative_path
    // -----------------------------------------------------------------------
    #[test]
    fn test_relative_path_basic() {
        let root = PathBuf::from("/home/user/sync");
        let w = test_watcher(&root);

        let path = Path::new("/home/user/sync/docs/file.txt");
        assert_eq!(w.relative_path(path), Some(PathBuf::from("docs/file.txt")));
    }

    #[test]
    fn test_relative_path_root_itself() {
        let root = PathBuf::from("/home/user/sync");
        let w = test_watcher(&root);

        // strip_prefix on the root itself gives an empty path
        assert_eq!(w.relative_path(&root), Some(PathBuf::from("")));
    }

    #[test]
    fn test_relative_path_not_under_root() {
        let root = PathBuf::from("/home/user/sync");
        let w = test_watcher(&root);

        let path = Path::new("/other/path.txt");
        assert_eq!(w.relative_path(path), None);
    }

    #[test]
    fn test_relative_path_deeply_nested() {
        let root = PathBuf::from("/a/b");
        let w = test_watcher(&root);

        let path = Path::new("/a/b/c/d/e/f.txt");
        assert_eq!(w.relative_path(path), Some(PathBuf::from("c/d/e/f.txt")));
    }

    // -----------------------------------------------------------------------
    // should_ignore (free function)
    // -----------------------------------------------------------------------
    #[test]
    fn test_should_ignore_path_under_root_not_matched() {
        let matcher = IgnoreMatcher::from_content("*.log");
        let root = Path::new("/root");
        let path = Path::new("/root/docs/readme.md");
        assert!(!should_ignore(path, &matcher, root));
    }

    #[test]
    fn test_should_ignore_path_matches_pattern() {
        let matcher = IgnoreMatcher::from_content("*.log");
        let root = Path::new("/root");
        let path = Path::new("/root/debug.log");
        assert!(should_ignore(path, &matcher, root));
    }

    #[test]
    fn test_should_ignore_path_outside_root() {
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        let path = Path::new("/other/file.txt");
        assert!(should_ignore(path, &matcher, root));
    }

    #[test]
    fn test_should_ignore_root_directory_event() {
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        // macOS FSEvents emits a root-directory event whose path is the root
        // itself. strip_prefix(root) yields the empty path, which must never
        // become a syncable change.
        assert!(should_ignore(root, &matcher, root));
    }

    #[test]
    fn test_should_ignore_dotfile() {
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        let path = Path::new("/root/.hidden");
        assert!(should_ignore(path, &matcher, root));
    }

    #[test]
    fn test_should_ignore_dotfile_nested() {
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        let path = Path::new("/root/folder/.hidden");
        assert!(should_ignore(path, &matcher, root));
    }

    #[test]
    fn test_should_ignore_sync_ignore_file() {
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        let path = Path::new("/root/.sync-ignore");
        // .sync-ignore is always ignored by the model's should_ignore
        assert!(should_ignore(path, &matcher, root));
    }

    #[test]
    fn test_should_ignore_couchfs_dir() {
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        let path = Path::new("/root/some/.couchfs/tmp");
        assert!(should_ignore(path, &matcher, root));
    }

    #[test]
    fn test_should_ignore_regular_file_visible() {
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        let path = Path::new("/root/work/file.txt");
        assert!(!should_ignore(path, &matcher, root));
    }

    // -----------------------------------------------------------------------
    // event_to_change
    // -----------------------------------------------------------------------
    #[test]
    fn test_event_to_change_created() {
        let root = PathBuf::from("/root");
        let w = test_watcher(&root);

        let event = WatcherEvent::FileCreated(PathBuf::from("/root/new.txt"));
        let change = w.event_to_change(event).unwrap();
        assert_eq!(change.path(), "new.txt");
        assert_eq!(change.change_type(), ChangeType::Created);
        assert_eq!(change.source(), ChangeSource::Local);
    }

    #[test]
    fn test_event_to_change_modified() {
        let root = PathBuf::from("/root");
        let w = test_watcher(&root);

        let event = WatcherEvent::FileModified(PathBuf::from("/root/existing.txt"));
        let change = w.event_to_change(event).unwrap();
        assert_eq!(change.path(), "existing.txt");
        assert_eq!(change.change_type(), ChangeType::Modified);
        assert_eq!(change.source(), ChangeSource::Local);
    }

    #[test]
    fn test_event_to_change_deleted() {
        let root = PathBuf::from("/root");
        let w = test_watcher(&root);

        let event = WatcherEvent::FileDeleted(PathBuf::from("/root/gone.txt"));
        let change = w.event_to_change(event).unwrap();
        assert_eq!(change.path(), "gone.txt");
        assert_eq!(change.change_type(), ChangeType::Deleted);
        assert_eq!(change.source(), ChangeSource::Local);
    }

    #[test]
    fn test_event_to_change_renamed() {
        let root = PathBuf::from("/root");
        let w = test_watcher(&root);

        let event = WatcherEvent::FileRenamed(
            PathBuf::from("/root/old.txt"),
            PathBuf::from("/root/new.txt"),
        );
        let change = w.event_to_change(event).unwrap();
        // Renamed produces a local_created for the destination
        assert_eq!(change.path(), "new.txt");
        assert_eq!(change.change_type(), ChangeType::Created);
        assert_eq!(change.source(), ChangeSource::Local);
    }

    #[test]
    fn test_event_to_change_path_outside_root_returns_none() {
        let root = PathBuf::from("/root");
        let w = test_watcher(&root);

        let event = WatcherEvent::FileCreated(PathBuf::from("/outside/file.txt"));
        assert!(w.event_to_change(event).is_none());
    }

    /// Watcher events for a non-UTF-8 relative path are dropped (rather than
    /// lossily converted to a replacement-character path that would alias a
    /// distinct file), while an ordinary Unicode path still round-trips.
    #[cfg(unix)]
    #[test]
    fn test_event_to_change_drops_non_utf8_path() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let root = PathBuf::from("/root");
        let w = test_watcher(&root);

        // A root-relative path containing an invalid UTF-8 byte (0xFF).
        let invalid_relative = OsString::from_vec(b"a\xFF.txt".to_vec());
        let invalid_path = root.join(&invalid_relative);
        assert!(
            w.event_to_change(WatcherEvent::FileCreated(invalid_path))
                .is_none(),
            "created event for a non-UTF-8 path must be dropped"
        );
        assert!(
            w.event_to_change(WatcherEvent::FileModified(root.join(&invalid_relative)))
                .is_none(),
            "modified event for a non-UTF-8 path must be dropped"
        );
        assert!(
            w.event_to_change(WatcherEvent::FileDeleted(root.join(&invalid_relative)))
                .is_none(),
            "deleted event for a non-UTF-8 path must be dropped"
        );
        assert!(
            w.event_to_change(WatcherEvent::FileRenamed(
                PathBuf::from("/root/old.txt"),
                root.join(&invalid_relative),
            ))
            .is_none(),
            "renamed event to a non-UTF-8 path must be dropped"
        );

        // A real replacement-character name (valid UTF-8) still round-trips.
        let ff_path = root.join("\u{FFFD}.txt");
        let change = w
            .event_to_change(WatcherEvent::FileCreated(ff_path))
            .expect("a valid replacement-character path must produce a change");
        assert_eq!(change.path(), "\u{FFFD}.txt");
    }

    // -----------------------------------------------------------------------
    // process_event – Create
    // -----------------------------------------------------------------------
    #[test]
    fn test_process_event_create_sends_file_created() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Create(CreateKind::Any),
            vec![PathBuf::from("/root/new.txt")],
        );

        process_event(event, &sender, &matcher, root);

        let received = rx.try_recv().unwrap();
        assert_eq!(
            received,
            WatcherEvent::FileCreated(PathBuf::from("/root/new.txt"))
        );
    }

    #[test]
    fn test_process_event_create_ignored_path_skipped() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::from_content("*.tmp");
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Create(CreateKind::Any),
            vec![PathBuf::from("/root/file.tmp")],
        );

        process_event(event, &sender, &matcher, root);

        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_process_event_create_path_outside_root_skipped() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Create(CreateKind::Any),
            vec![PathBuf::from("/outside/file.txt")],
        );

        process_event(event, &sender, &matcher, root);

        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_process_event_root_directory_events_emit_no_change() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        // macOS FSEvents reports the watched root as a directory event.
        // Filtering it prevents an empty root-relative path from being
        // forwarded as a change (the failure in
        // `run_local_watcher_emits_a_change_and_exits_when_consumer_closes`).
        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::Any),
        ] {
            process_event(
                debounced_event(kind, vec![PathBuf::from("/root")]),
                &sender,
                &matcher,
                root,
            );
        }

        assert!(
            rx.try_recv().is_err(),
            "root-directory events must not emit any watcher event"
        );
    }

    // -----------------------------------------------------------------------
    // process_event – Modify (content change → FileModified)
    // -----------------------------------------------------------------------
    #[test]
    fn test_process_event_modify_data_sends_file_modified() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            vec![PathBuf::from("/root/file.txt")],
        );

        process_event(event, &sender, &matcher, root);

        let received = rx.try_recv().unwrap();
        assert_eq!(
            received,
            WatcherEvent::FileModified(PathBuf::from("/root/file.txt"))
        );
    }

    #[test]
    fn test_process_event_modify_any_sends_file_modified() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Modify(ModifyKind::Any),
            vec![PathBuf::from("/root/file.txt")],
        );

        process_event(event, &sender, &matcher, root);

        let received = rx.try_recv().unwrap();
        assert_eq!(
            received,
            WatcherEvent::FileModified(PathBuf::from("/root/file.txt"))
        );
    }

    // -----------------------------------------------------------------------
    // process_event – Modify / Name (rename variants)
    // -----------------------------------------------------------------------
    #[test]
    fn test_process_event_rename_from_sends_file_deleted() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            vec![PathBuf::from("/root/old.txt")],
        );

        process_event(event, &sender, &matcher, root);

        let received = rx.try_recv().unwrap();
        assert_eq!(
            received,
            WatcherEvent::FileDeleted(PathBuf::from("/root/old.txt"))
        );
    }

    #[test]
    fn test_process_event_rename_to_sends_file_created() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            vec![PathBuf::from("/root/new.txt")],
        );

        process_event(event, &sender, &matcher, root);

        let received = rx.try_recv().unwrap();
        assert_eq!(
            received,
            WatcherEvent::FileCreated(PathBuf::from("/root/new.txt"))
        );
    }

    #[test]
    fn test_process_event_rename_both_sends_delete_and_create() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            vec![
                PathBuf::from("/root/old.txt"),
                PathBuf::from("/root/new.txt"),
            ],
        );

        process_event(event, &sender, &matcher, root);

        // Should emit FileDeleted for the first path and FileCreated for the second
        let mut deleted = false;
        let mut created = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                WatcherEvent::FileDeleted(p) => {
                    assert_eq!(p, PathBuf::from("/root/old.txt"));
                    deleted = true;
                }
                WatcherEvent::FileCreated(p) => {
                    assert_eq!(p, PathBuf::from("/root/new.txt"));
                    created = true;
                }
                other => assert!(
                    matches!(
                        other,
                        WatcherEvent::FileDeleted(_) | WatcherEvent::FileCreated(_)
                    ),
                    "Unexpected event: {other:?}"
                ),
            }
        }
        assert!(deleted, "Expected FileDeleted for old path");
        assert!(created, "Expected FileCreated for new path");
    }

    #[test]
    fn test_process_event_directory_rename_emits_dir_scoped_changes() {
        // Story #6350: a real AsyncFileWatcher rename probe of a populated
        // directory emits events only for the top-level directory path, with
        // no child paths. A directory move therefore produces LocalDeleted(old)
        // + LocalCreated(new) for the directory itself. These directory-scoped
        // changes must not be applied as single files (an upload would try to
        // read the directory and fail); the live loop routes them to a subtree
        // reconciliation rescan via `is_directory_scoped`.
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");
        let watcher = test_watcher(root);

        let event = debounced_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            vec![PathBuf::from("/root/olddir"), PathBuf::from("/root/newdir")],
        );

        process_event(event, &sender, &matcher, root);

        let mut changes = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Some(change) = watcher.event_to_change(ev) {
                changes.push(change);
            }
        }

        assert_eq!(changes.len(), 2, "directory rename must yield two changes");
        assert!(
            changes
                .iter()
                .any(|c| c.path() == "olddir" && c.change_type() == ChangeType::Deleted),
            "directory move-out must emit a LocalDeleted for the old path"
        );
        assert!(
            changes
                .iter()
                .any(|c| c.path() == "newdir" && c.change_type() == ChangeType::Created),
            "directory move-in must emit a LocalCreated for the new path"
        );
        assert!(
            changes
                .iter()
                .all(|c| c.path() != "olddir/x.txt" && c.path() != "newdir/x.txt"),
            "directory events must not carry child paths (the rescan expands the subtree)"
        );
    }

    #[test]
    fn test_process_event_rename_both_single_path_does_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        // RenameMode::Both with only one path – the code's match arm that
        // handles RenameMode::Both && paths.len() >= 2 is skipped.
        let event = debounced_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            vec![PathBuf::from("/root/only.txt")],
        );

        process_event(event, &sender, &matcher, root);

        assert!(rx.try_recv().is_err());
    }

    // -----------------------------------------------------------------------
    // process_event – Remove
    // -----------------------------------------------------------------------
    #[test]
    fn test_process_event_remove_sends_file_deleted() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::empty();
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Remove(RemoveKind::Any),
            vec![PathBuf::from("/root/gone.txt")],
        );

        process_event(event, &sender, &matcher, root);

        let received = rx.try_recv().unwrap();
        assert_eq!(
            received,
            WatcherEvent::FileDeleted(PathBuf::from("/root/gone.txt"))
        );
    }

    // -----------------------------------------------------------------------
    // process_event – ignored paths in rename variants
    // -----------------------------------------------------------------------
    #[test]
    fn test_process_event_rename_from_ignored_path_skipped() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::from_content("*.old");
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            vec![PathBuf::from("/root/file.old")],
        );

        process_event(event, &sender, &matcher, root);

        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_process_event_remove_ignored_path_skipped() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let sender = EventSender::new(tx, tokio::sync::mpsc::channel(1).0, Duration::from_secs(1));
        let matcher = IgnoreMatcher::from_content("*.swp");
        let root = Path::new("/root");

        let event = debounced_event(
            EventKind::Remove(RemoveKind::Any),
            vec![PathBuf::from("/root/file.swp")],
        );

        process_event(event, &sender, &matcher, root);

        assert!(rx.try_recv().is_err());
    }

    // -----------------------------------------------------------------------
    // Debouncer ownership (story #2663 regression guard)
    // -----------------------------------------------------------------------
    #[test]
    #[allow(
        clippy::used_underscore_binding,
        reason = "the test reads the underscore-prefixed debouncer field to prove ownership"
    )]
    fn file_watcher_owns_debouncer() {
        // FileWatcher must own the notify Debouncer (not Box::leak it) so the
        // watcher thread is cleaned up when FileWatcher is dropped. If the
        // debouncer were leaked again and the struct field removed, this test
        // would stop compiling; if a watcher were constructed without owning
        // the debouncer, this assertion would fail at runtime.
        let tmp = tempfile::tempdir().expect("temporary dir");
        let (_overflow_tx, _overflow_rx) = tokio::sync::mpsc::channel(1);
        let policy = Arc::new(RwLock::new(IgnoreMatcher::empty()));
        let reload: Arc<dyn Fn() -> anyhow::Result<IgnoreMatcher> + Send + Sync> =
            Arc::new(|| Ok(IgnoreMatcher::empty()));
        let watcher = FileWatcher::new(
            SyncDirPath::new(tmp.path()).expect("valid test root"),
            policy,
            Vec::new(),
            reload,
            100,
            _overflow_tx,
        )
        .expect("watcher starts");

        assert!(
            watcher._debouncer.is_some(),
            "FileWatcher must hold the notify debouncer so it is cleaned up on Drop"
        );
    }

    // -----------------------------------------------------------------------
    // Ignore-file change detection (live policy reload, story #6359)
    // -----------------------------------------------------------------------
    #[test]
    fn test_is_ignore_file_event_detects_configured_ignore_files() {
        let root = Path::new("/root");
        let event = debounced_event(
            EventKind::Modify(ModifyKind::Any),
            vec![PathBuf::from("/root/.sync-ignore")],
        );
        let ignore_files = vec![PathBuf::from(".sync-ignore")];
        assert!(is_ignore_file_event(&event, &ignore_files, root));
    }

    #[test]
    fn test_is_ignore_file_event_ignores_regular_files() {
        let root = Path::new("/root");
        let event = debounced_event(
            EventKind::Modify(ModifyKind::Any),
            vec![PathBuf::from("/root/notes.md")],
        );
        let ignore_files = vec![PathBuf::from(".sync-ignore")];
        assert!(!is_ignore_file_event(&event, &ignore_files, root));
    }

    #[test]
    fn test_is_ignore_file_event_nested_ignore_file() {
        // A nested ignore file (e.g. config/.gitignore) is detected as long as
        // it is listed as a configured ignore file.
        let root = Path::new("/root");
        let event = debounced_event(
            EventKind::Create(CreateKind::Any),
            vec![PathBuf::from("/root/sub/.gitignore")],
        );
        let ignore_files = vec![PathBuf::from("sub/.gitignore")];
        assert!(is_ignore_file_event(&event, &ignore_files, root));
    }

    // -----------------------------------------------------------------------
    // Dropped-event warning on a full channel (story #2894)
    // -----------------------------------------------------------------------
    /// A writer that records formatted tracing output into a shared buffer so
    /// tests can assert on the emitted warning text.
    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl MakeWriter<'_> for SharedBuf {
        type Writer = SharedBufSink;

        fn make_writer(&self) -> Self::Writer {
            SharedBufSink(self.0.clone())
        }
    }

    struct SharedBufSink(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBufSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("shared buffer lock poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_send_after_full_channel_logs_warning() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(SharedBuf(buffer.clone()))
            .with_max_level(tracing::Level::WARN)
            .finish();

        with_default(subscriber, || {
            let (tx, _rx) = tokio::sync::mpsc::channel(100);
            let (overflow_tx, _overflow_rx) = tokio::sync::mpsc::channel(1);
            let sender = EventSender::new(tx, overflow_tx, Duration::ZERO);
            let path = PathBuf::from("/root/dropped.txt");

            // Fill the 100-capacity channel so the next send is dropped.
            for _ in 0..100 {
                sender.send(WatcherEvent::FileCreated(path.clone()));
            }
            sender.send(WatcherEvent::FileCreated(path));
        });

        let output = String::from_utf8(
            buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("tracing output is utf-8");
        assert!(
            output.contains("dropped file-watcher event"),
            "expected a drop warning to be logged, got: {output}"
        );
    }

    #[test]
    fn test_drop_warning_is_rate_limited() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(SharedBuf(buffer.clone()))
            .with_max_level(tracing::Level::WARN)
            .finish();

        with_default(subscriber, || {
            let (tx, _rx) = tokio::sync::mpsc::channel(100);
            let (overflow_tx, _overflow_rx) = tokio::sync::mpsc::channel(1);
            let sender = EventSender::new(tx, overflow_tx, Duration::from_mins(1));
            let path = PathBuf::from("/root/burst.txt");

            for _ in 0..100 {
                sender.send(WatcherEvent::FileCreated(path.clone()));
            }
            // A burst of dropped events must produce exactly one warning
            // within the rate-limit window.
            for _ in 0..10 {
                sender.send(WatcherEvent::FileCreated(path.clone()));
            }
        });

        let output = String::from_utf8(
            buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("tracing output is utf-8");
        let warn_count = output.matches("dropped file-watcher event").count();
        assert_eq!(
            warn_count, 1,
            "expected a single rate-limited warning, got {warn_count} in: {output}"
        );
    }

    // -----------------------------------------------------------------------
    // Event overflow signals reconciliation (story #6347)
    // -----------------------------------------------------------------------
    #[test]
    fn test_send_after_full_channel_signals_overflow() {
        // When the internal 100-slot event channel fills, `EventSender` must
        // signal the overflow notice (coalesced into one) so the live loop can
        // schedule a reconciliation rescan instead of losing the change forever.
        let (tx, _rx) = tokio::sync::mpsc::channel(100);
        let (overflow_tx, mut overflow_rx) = tokio::sync::mpsc::channel(1);
        let sender = EventSender::new(tx, overflow_tx, Duration::ZERO);
        let path = PathBuf::from("/root/burst.txt");

        // Fill the 100-capacity channel, then overflow it.
        for _ in 0..100 {
            sender.send(WatcherEvent::FileCreated(path.clone()));
        }
        for _ in 0..10 {
            sender.send(WatcherEvent::FileCreated(path.clone()));
        }

        // The overflow notice must be delivered (coalesced: a burst yields one
        // pending notice because the channel has capacity 1).
        assert!(
            overflow_rx.try_recv().is_ok(),
            "overflow must signal a reconciliation notice after events are dropped"
        );
        assert!(
            overflow_rx.try_recv().is_err(),
            "a burst must coalesce into a single pending overflow notice"
        );
    }
    // -----------------------------------------------------------------------
    // Rate-limit warning survives a poisoned lock (story #2933)
    // -----------------------------------------------------------------------
    #[test]
    fn test_drop_warning_survives_poisoned_lock() {
        let warn = RateLimitedWarn::new(Duration::from_secs(1));

        // Poison the rate-limit mutex by panicking while holding its guard, as
        // would happen if another thread panicked mid-warning on the watcher
        // hot path. catch_unwind prevents the panic from failing this test.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = warn
                .last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Intentionally fail an assertion to poison the mutex while
            // catch_unwind contains the panic.
            assert!(std::thread::panicking(), "poison the rate-limit lock");
        }));

        // should_emit must not panic on the poisoned lock: the first call has
        // nothing to suppress and should claim the cooldown and emit.
        assert!(
            warn.should_emit(),
            "should_emit must return true (emit) after the lock is poisoned"
        );

        // A second call within the 1s cooldown window must still be suppressed,
        // proving the rate limiter keeps working after poisoning.
        assert!(
            !warn.should_emit(),
            "should_emit must suppress a second warning within the cooldown after poisoning"
        );
    }
}
