use crate::models::{Change, ChangeType, ExpectedRemote, FileState};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use tracing::{debug, warn};

/// Whether the on-disk content hash matches the stored hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentMatch {
    /// The on-disk content equals the stored hash.
    Matches,
    /// The on-disk content differs from the stored hash.
    Differs,
}

/// Whether the local file exists on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalPresence {
    /// The local file exists.
    Present,
    /// The local file is absent.
    Absent,
}

/// Outcome of triaging a change pair
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriageOutcome {
    /// Upload the local change to remote
    Upload,
    /// Download the remote change to local
    Download,
    /// Local and remote both changed; content must be compared to detect conflict
    NeedsComparison,
    /// No action needed
    Skip,
}

/// A single triage decision for a change path
#[derive(Debug, Clone)]
pub struct TriageDecision {
    /// The file path (local path)
    pub path: String,
    /// What action is needed
    pub outcome: TriageOutcome,
    /// The local change, if any
    pub local_change: Option<Change>,
    /// The remote change, if any
    pub remote_change: Option<Change>,
}

/// Result of triaging a full set of local and remote changes
#[derive(Debug, Clone, Default)]
pub struct TriageResult {
    /// Local changes that should be uploaded (remote unchanged or new)
    pub uploads: Vec<Change>,
    /// Remote changes that should be downloaded (local unchanged or new)
    pub downloads: Vec<Change>,
    /// Pairs where both local and remote changed; caller must compare
    /// actual content hashes to decide between conflict and silent sync
    pub needs_comparison: Vec<TriageDecision>,
    /// Remote deletions that should be applied locally
    pub remote_deletes: Vec<Change>,
    /// Skipped changes (already in sync, stale, etc.)
    pub skipped: Vec<TriageDecision>,
}

/// Convert a remote path to a local path by stripping the remote prefix.
#[must_use]
pub fn remote_path_to_local_path(remote_path: &str, remote_prefix: &str) -> String {
    if remote_prefix.is_empty() {
        remote_path.to_string()
    } else {
        remote_path
            .strip_prefix(remote_prefix)
            .unwrap_or(remote_path)
            .to_string()
    }
}

/// Check whether a stored state path *starts with* the remote prefix.
///
/// This is a pure lexical candidate test for historical remote-prefix
/// pollution (the local DB accidentally storing a full remote path). It is
/// deliberately NOT a deletion decision: a legitimate local subtree whose name
/// happens to coincide with the remote prefix (e.g. a local `notes/a.txt`
/// under a remote `notes/` scope) is lexically identical to a polluted entry,
/// so the two cannot be told apart by the string alone. Repair must use the
/// evidence-based [`polluted_state_repairs`] planner, never this predicate.
#[must_use]
pub fn is_polluted_state_path(path: &str, remote_prefix: &str) -> bool {
    let remote_prefix = remote_prefix.trim_end_matches('/');
    !remote_prefix.is_empty()
        && (path == remote_prefix
            || path
                .strip_prefix(remote_prefix)
                .is_some_and(|r| r.starts_with('/')))
}

/// Plan which stored state entries are genuinely polluted by the remote
/// prefix, using explicit filesystem evidence rather than lexical guessing.
///
/// A stored path that merely *starts with* the remote prefix is ambiguous: it
/// may be a legitimate local subtree whose name coincides with the prefix, or a
/// historical entry where the full remote path was accidentally stored. These
/// are lexically identical, so a migration must never delete on prefix alone —
/// that is the destructive bug this replaces. An entry is only repaired when
/// there is concrete evidence it is a phantom: its on-disk prefixed path does
/// NOT exist while the prefix-stripped local path DOES exist (the real file
/// lives at the stripped path). Entries whose prefixed path exists on disk are
/// valid baselines and are always kept; entries with no evidence either way are
/// kept too (conservative — never delete a baseline without proof).
///
/// `prefixed_exists` / `stripped_exists` report whether a file exists at the
/// given local path.
///
/// Returns the list of stored state paths to remove (the phantom prefixed
/// entries). The real files at their stripped paths are re-scanned normally.
#[must_use]
pub fn polluted_state_repairs(
    states: &[FileState],
    remote_prefix: &str,
    prefixed_exists: impl Fn(&str) -> bool,
    stripped_exists: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut repairs = Vec::new();
    for state in states {
        if !is_polluted_state_path(&state.path, remote_prefix) {
            continue;
        }
        let stripped = remote_path_to_local_path(&state.path, remote_prefix);
        if stripped == state.path {
            // A bare entry equal to the prefix has no distinct stripped twin;
            // never guess about it.
            continue;
        }
        if !prefixed_exists(&state.path) && stripped_exists(&stripped) {
            repairs.push(state.path.clone());
        }
    }
    repairs
}

/// Parse the generation number from a `CouchDB` revision (`N-hash`).
#[must_use]
pub fn rev_generation(rev: &str) -> Option<u64> {
    let generation = rev.split('-').next()?;
    generation.parse().map_or_else(
        |_| {
            debug!("Revision '{rev}' has no parseable generation");
            None
        },
        Some,
    )
}

/// Whether a remote deletion is newer than our last sync.
///
/// Ordered first by the monotonic `CouchDB` revision (immune to cross-host
/// clock skew), falling back to the tombstone's wall-clock delete time only
/// when no revision is available (legacy/external tombstones or hard deletes
/// without a parseable rev).
#[must_use]
pub fn remote_delete_is_new(
    remote_rev: Option<&str>,
    remote_delete_time: Option<DateTime<Utc>>,
    stored_state: Option<&FileState>,
) -> bool {
    let Some(state) = stored_state else {
        return false;
    };
    // Revision evidence is authoritative and clock-skew-free when both sides
    // carry a parseable generation: a tombstone rev newer than the rev we last
    // stored means the deletion happened after our last sync, regardless of
    // wall clocks. This keeps a genuinely-new deletion from being discarded
    // merely because the deleting host's clock lags ours.
    if let (Some(remote_rev), Some(stored_rev)) = (remote_rev, state.couch_rev.as_deref())
        && let (Some(remote_gen), Some(stored_gen)) =
            (rev_generation(remote_rev), rev_generation(stored_rev))
    {
        return remote_gen > stored_gen;
    }
    // Fall back to wall-clock delete time vs last sync.
    remote_delete_time.is_none_or(|t| t > state.last_sync_at)
}

/// Verdict for arbitrating a remote deletion against the local file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDeleteVerdict {
    /// Propagate the remote deletion locally.
    Apply,
    /// The deletion races a local change (edit or untracked file); surface a
    /// conflict so the local change is not silently destroyed.
    Conflict,
    /// Stale deletion or nothing to do.
    Skip,
}

/// Arbitrate a remote deletion against the local file as a versioned
/// three-way change. Used identically by the periodic, live, and resolution
/// paths so deletion ordering is consistent everywhere.
///
/// * `stored_state` — last tracked local state, if any.
/// * `remote_rev` — the deletion's `CouchDB` revision, when available.
/// * `remote_delete_time` — the tombstone's authoritative deletion time.
/// * `local_mtime` — the current on-disk local mtime, when the file exists.
/// * `local_content_match` — whether the on-disk content hash equals the
///   stored hash (protects same-mtime/preserved-mtime content edits).
#[must_use]
pub fn arbitrate_remote_delete(
    stored_state: Option<&FileState>,
    remote_rev: Option<&str>,
    remote_delete_time: Option<DateTime<Utc>>,
    local_mtime: Option<DateTime<Utc>>,
    local_content_match: ContentMatch,
) -> RemoteDeleteVerdict {
    let Some(state) = stored_state else {
        // Untracked local file: no base state to prove it unchanged, so a
        // remote tombstone must never delete it silently. A file on disk is a
        // delete/untracked conflict; nothing on disk is a no-op.
        return if local_mtime.is_some() {
            RemoteDeleteVerdict::Conflict
        } else {
            RemoteDeleteVerdict::Skip
        };
    };
    // A locally-edited file (mtime changed OR a same-mtime content edit) is
    // protected: the deletion races the local edit → conflict.
    if local_mtime.is_some_and(|m| m != state.modified_at)
        || local_content_match == ContentMatch::Differs
    {
        return RemoteDeleteVerdict::Conflict;
    }
    // Local file unchanged since last sync: apply the delete only when it is
    // newer than our last sync.
    if remote_delete_is_new(remote_rev, remote_delete_time, Some(state)) {
        RemoteDeleteVerdict::Apply
    } else {
        RemoteDeleteVerdict::Skip
    }
}

/// Check whether the remote has changed compared to a stored local state.
/// Returns `true` if the remote is newer than the last sync.
#[must_use]
pub fn remote_is_newer(
    remote_mtime: Option<DateTime<Utc>>,
    stored_state: Option<&FileState>,
) -> bool {
    match (remote_mtime, stored_state) {
        (Some(remote_mtime), Some(state)) => remote_mtime > state.last_sync_at,
        // no remote mtime — assume changed; no stored state — first sync
        (None, _) | (_, None) => true,
    }
}

/// Check whether the remote revision differs from the stored revision.
#[must_use]
pub fn remote_revision_changed(remote_rev: Option<&str>, stored_rev: Option<&str>) -> bool {
    match (remote_rev, stored_rev) {
        (Some(remote_rev), Some(stored_rev)) => remote_rev != stored_rev,
        (Some(_), None) => true, // no stored rev — new file
        // no remote rev or no revs at all — skip
        (None, Some(_) | None) => false,
    }
}

/// Decide, in live mode, whether an incoming remote change should be applied
/// to the local filesystem (`true`) or the local change should be uploaded
/// instead (`false`) to arbitrate a concurrent edit.
///
/// The remote side is authoritative: the `CouchDB` revision, not the remote
/// mtime, tells whether the remote changed since our last sync. A
/// stale/preserved remote mtime (`cp -p`, `rsync -t`, `touch -t`) can no
/// longer mask a genuine remote edit as "older than local". The local side
/// compares the on-disk mtime against the stored sync-time mtime — a
/// same-machine comparison immune to cross-host clock skew.
///
/// * `remote_rev` — revision of the incoming remote change
/// * `stored_state` — last tracked local state (its `couch_rev` and
///   `modified_at` record the last sync)
/// * `local_presence` — whether the local file exists on disk
/// * `local_mtime` — the current on-disk local mtime
///
/// Returns `true` (download the remote change) when there is nothing local to
/// preserve or the local file is unchanged since the last sync. Returns
/// `false` (upload the local change) when the local file changed since the
/// last sync and must be arbitrated against the remote edit.
#[must_use]
pub fn live_should_apply_remote(
    remote_rev: Option<&str>,
    stored_state: Option<&FileState>,
    local_presence: LocalPresence,
    local_mtime: DateTime<Utc>,
) -> bool {
    if local_presence == LocalPresence::Absent {
        // Nothing local to preserve — the remote change is authoritative.
        return true;
    }
    let Some(state) = stored_state else {
        // An existing local file with no sync record cannot be proven
        // unchanged; preserve it by uploading rather than overwriting.
        return false;
    };
    if !remote_revision_changed(remote_rev, state.couch_rev.as_deref()) {
        // Remote revision still matches what we last stored — our own echo
        // (or an unchanged remote). Nothing new to download.
        return false;
    }
    // Remote changed since our last sync. If the local file is unchanged since
    // that sync, the remote edit is the only change → download. If the local
    // file also changed → both sides changed → upload to arbitrate (surfacing
    // the conflict on the remote).
    local_mtime == state.modified_at
}

/// Triage a local-delete change as a versioned three-way change.
///
/// The deletion uploads (propagates) only when the remote side is absent, also
/// deleted, or unchanged since our last sync. A local delete racing a remote
/// edit is an edit/delete conflict and must not blindly upload (which would
/// destroy the remote edit); it is surfaced for comparison instead.
fn triage_local_delete<S: std::hash::BuildHasher>(
    lc: Change,
    remote_path: &str,
    remote_map: &HashMap<&str, &Change>,
    stored_states: &HashMap<String, FileState, S>,
    result: &mut TriageResult,
) {
    let stored_state = stored_states.get(lc.path());
    let remote_side_changed = match remote_map.get(remote_path) {
        // Both sides deleted → nothing to do, skip the upload.
        Some(rc) if rc.change_type() == ChangeType::Deleted => false,
        Some(rc) => rc.rev().map_or_else(
            || remote_is_newer(rc.mtime().copied(), stored_state),
            |remote_rev| {
                remote_revision_changed(
                    Some(remote_rev),
                    stored_state.and_then(|s| s.couch_rev.as_deref()),
                )
            },
        ),
        None => false,
    };
    if remote_side_changed && stored_state.is_some() {
        // Local delete racing a remote edit, with a tracked local base:
        // record an edit/delete conflict instead of uploading the delete.
        result.needs_comparison.push(TriageDecision {
            path: lc.path().to_string(),
            outcome: TriageOutcome::NeedsComparison,
            local_change: Some(lc),
            remote_change: remote_map.get(remote_path).copied().cloned(),
        });
    } else {
        result.uploads.push(lc);
    }
}

/// Triage a remote-delete change as a versioned three-way change.
///
/// The existence/mtime check resolves against the sync root, not the process
/// CWD (which differs whenever the daemon is launched from elsewhere),
/// otherwise the wrong tree is inspected. Content is not available here (pure
/// function), so same-mtime edits are re-verified by the engine with a hash
/// comparison.
fn triage_remote_delete(
    rc: Change,
    local_path: String,
    root_dir: &std::path::Path,
    stored_state: Option<&FileState>,
    result: &mut TriageResult,
) {
    let relative_path = local_path.trim_start_matches('/');
    let file_path = root_dir.join(relative_path);
    let local_mtime = match crate::local::metadata_if_present_blocking(&file_path) {
        Ok(Some(metadata)) => match metadata.modified() {
            Ok(mtime) => Some(mtime.into()),
            Err(error) => {
                warn!("Failed to read mtime for {}: {error}", file_path.display());
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            warn!("Failed to inspect {}: {error}", file_path.display());
            None
        }
    };
    match arbitrate_remote_delete(
        stored_state,
        rc.rev(),
        rc.mtime().copied(),
        local_mtime,
        ContentMatch::Matches,
    ) {
        RemoteDeleteVerdict::Apply => result.remote_deletes.push(rc),
        RemoteDeleteVerdict::Conflict => {
            // Remote-delete racing a locally-edited or untracked file: surface
            // it for the engine to record as a conflict.
            result.needs_comparison.push(TriageDecision {
                path: local_path,
                outcome: TriageOutcome::NeedsComparison,
                local_change: None,
                remote_change: Some(rc),
            });
        }
        RemoteDeleteVerdict::Skip => {
            result.skipped.push(TriageDecision {
                path: local_path,
                outcome: TriageOutcome::Skip,
                local_change: None,
                remote_change: Some(rc),
            });
        }
    }
}

/// Triage local and remote changes to determine what actions are needed.
///
/// This is a pure function with no I/O or `CouchDB` dependencies. The caller is
/// responsible for:
/// - Computing content hashes for `needs_comparison` pairs to decide between
///   conflict and silent state update.
/// - Executing the actual uploads, downloads, and deletions.
///
/// # Arguments
///
/// * `local_changes` - Changes detected on the local filesystem
/// * `remote_changes` - Changes fetched from the remote (`CouchDB`)
/// * `stored_states` - Map from local path to last-known file state
/// * `remote_prefix` - Prefix used to convert between local and remote paths
///
/// # Returns
///
/// A `TriageResult` categorising every change into uploads, downloads,
/// comparison-needed pairs, remote deletes, and skips.
#[must_use]
pub fn triage_changes<S: std::hash::BuildHasher>(
    local_changes: Vec<Change>,
    remote_changes: Vec<Change>,
    stored_states: &HashMap<String, FileState, S>,
    remote_prefix: &str,
    root_dir: &std::path::Path,
) -> TriageResult {
    // Owned local paths keep the remote-side skip check available after the
    // local changes are moved into the result.
    let local_paths: HashSet<String> = local_changes.iter().map(|c| c.path().to_string()).collect();

    let mut result = TriageResult::default();

    // ── Process local changes ──────────────────────────────────────────
    {
        // The remote lookup borrows the remote changes only while the local
        // loop moves each local change into its decision.
        let remote_map: HashMap<&str, &Change> =
            remote_changes.iter().map(|c| (c.path(), c)).collect();
        for lc in local_changes {
            let remote_path = if remote_prefix.is_empty() {
                lc.path().to_string()
            } else {
                format!("{}{}", remote_prefix, lc.path())
            };

            if lc.change_type() == ChangeType::Deleted {
                triage_local_delete(lc, &remote_path, &remote_map, stored_states, &mut result);
                continue;
            }

            let stored_state = stored_states.get(lc.path());

            // Check if the remote side also changed for this path, performing a
            // single remote_map lookup and reusing the borrow for needs_comparison.
            match remote_map.get(remote_path.as_str()) {
                Some(rc) => {
                    // Both sides changed for this path. Decide whether the remote
                    // actually differs from what we last stored using the
                    // authoritative CouchDB revision, so a stale/preserved remote
                    // mtime can no longer mask a real remote edit as "unchanged".
                    // Fall back to the mtime heuristic only when no remote
                    // revision is available.
                    let remote_side_changed = rc.rev().map_or_else(
                        || remote_is_newer(rc.mtime().copied(), stored_state),
                        |remote_rev| {
                            remote_revision_changed(
                                Some(remote_rev),
                                stored_state.and_then(|s| s.couch_rev.as_deref()),
                            )
                        },
                    );
                    if remote_side_changed {
                        // Both sides changed — the caller must compare content hashes
                        result.needs_comparison.push(TriageDecision {
                            path: lc.path().to_string(),
                            outcome: TriageOutcome::NeedsComparison,
                            local_change: Some(lc),
                            remote_change: Some((*rc).clone()),
                        });
                    } else {
                        // Remote unchanged → upload local change. Carry the
                        // observed remote revision as the publication baseline so a
                        // concurrent writer that lands between this decision and
                        // the metadata save is rejected instead of overwritten. If
                        // the remote change carries no revision (older/external
                        // client), we cannot condition on one and fall back to an
                        // unconditional overwrite.
                        let expected = rc
                            .rev()
                            .map_or(ExpectedRemote::Force, |r| ExpectedRemote::At(r.to_string()));
                        result.uploads.push(lc.with_expected_rev(expected));
                    }
                }
                // Remote absent → upload local change (create). The remote is
                // expected to stay absent; a doc appearing between this decision
                // and the metadata save is a concurrent-creation race.
                None => result
                    .uploads
                    .push(lc.with_expected_rev(ExpectedRemote::Absent)),
            }
        }
    }

    // ── Process remote changes not in local changes ────────────────────
    for rc in remote_changes {
        let local_path = remote_path_to_local_path(rc.path(), remote_prefix);

        // Skip if also in local changes (handled above)
        if local_paths.contains(local_path.as_str()) {
            continue;
        }

        let stored_state = stored_states.get(&local_path);

        if rc.change_type() == ChangeType::Deleted {
            triage_remote_delete(rc, local_path, root_dir, stored_state, &mut result);
            continue;
        }

        // Remote change not in local changes — check if it should be downloaded
        let should_download = stored_state.map_or_else(
            || {
                // No local state — check if a real file exists on disk
                // (resolved against the sync root, not the process CWD). Only
                // an actual file counts as "untracked local content to
                // preserve"; an existing directory is a leftover/transition
                // that must converge to the remote file (directory-to-file
                // transition), so it is downloaded rather than skipped.
                let relative_path = local_path.trim_start_matches('/');
                let file_path = root_dir.join(relative_path);
                if file_path.is_file() {
                    // Real untracked local file exists — preserve it, skip
                    false
                } else {
                    // No local file (or a directory that must transition) — download
                    true
                }
            },
            |state| {
                let remote_rev = rc.rev();
                let stored_rev = state.couch_rev.as_deref();
                remote_revision_changed(remote_rev, stored_rev)
            },
        );

        if should_download {
            result.downloads.push(rc);
        } else {
            result.skipped.push(TriageDecision {
                path: local_path,
                outcome: TriageOutcome::Skip,
                local_change: None,
                remote_change: Some(rc),
            });
        }
    }

    result
}

/// Plan a remote-rebuild operation: upload all local files and delete remote
/// files that have no corresponding local file.
#[must_use]
pub fn plan_remote_rebuild(
    local_states: Vec<FileState>,
    remote_docs: Vec<crate::models::FileDoc>,
    remote_prefix: &str,
) -> (Vec<String>, Vec<String>) {
    let remote_deletes = {
        let local_paths: HashSet<&str> = local_states
            .iter()
            .map(|state| state.path.as_str())
            .collect();
        remote_docs
            .into_iter()
            .filter(|doc| !doc.deleted)
            .filter_map(|doc| {
                let local_path = remote_path_to_local_path(&doc.id, remote_prefix);
                (!local_paths.contains(local_path.as_str())).then_some(doc.id)
            })
            .collect::<Vec<_>>()
    };
    let uploads = local_states
        .into_iter()
        .map(|state| state.path)
        .collect::<Vec<_>>();

    (uploads, remote_deletes)
}

/// Plan a local-rebuild operation: delete all local files and download all
/// live remote files.
#[must_use]
pub fn plan_local_rebuild(
    local_states: Vec<FileState>,
    remote_docs: Vec<crate::models::FileDoc>,
) -> (Vec<String>, Vec<String>) {
    let local_deletes = local_states
        .into_iter()
        .map(|state| state.path)
        .collect::<Vec<_>>();
    let remote_downloads = remote_docs
        .into_iter()
        .filter(|doc| !doc.deleted)
        .map(|doc| doc.id)
        .collect::<Vec<_>>();

    (local_deletes, remote_downloads)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::file::CouchRev;
    use crate::test_support::Must;

    use chrono::{Duration, NaiveDateTime, Utc};
    use tempfile::TempDir;

    // ── Helper helpers ──────────────────────────────────────────────

    fn make_state(path: &str, last_sync_at: DateTime<Utc>) -> FileState {
        FileState {
            path: path.to_string(),
            hash: "abc".to_string(),
            size: 1,
            modified_at: last_sync_at,
            couch_rev: Some(CouchRev::new("1-abc").must()),
            last_sync_at,
            change_fingerprint: None,
        }
    }

    fn local_change(path: &str, change_type: ChangeType) -> Change {
        match change_type {
            ChangeType::Created => {
                Change::local_created(path.to_string(), "hash-local".to_string(), 100)
            }
            ChangeType::Modified => {
                Change::local_modified(path.to_string(), "hash-local".to_string(), 100)
            }
            ChangeType::Deleted => Change::local_deleted(path.to_string()),
        }
    }

    fn remote_change(
        path: &str,
        change_type: ChangeType,
        mtime: Option<DateTime<Utc>>,
        rev: Option<&str>,
    ) -> Change {
        match change_type {
            ChangeType::Created => Change::remote_created(
                path.to_string(),
                "hash-remote".to_string(),
                200,
                mtime.unwrap_or_else(Utc::now),
                rev.unwrap_or("").to_string(),
            ),
            ChangeType::Modified => Change::remote_modified(
                path.to_string(),
                "hash-remote".to_string(),
                200,
                mtime.unwrap_or_else(Utc::now),
                rev.unwrap_or("").to_string(),
            ),
            ChangeType::Deleted => Change::remote_deleted(path.to_string(), mtime, None),
        }
    }

    fn utc(ymd: &str) -> DateTime<Utc> {
        NaiveDateTime::parse_from_str(ymd, "%Y-%m-%d %H:%M:%S")
            .map(|d| d.and_utc())
            .must()
    }

    // ── is_polluted_state_path ──────────────────────────────────────

    #[test]
    fn detects_state_entries_polluted_with_remote_prefix() {
        assert!(is_polluted_state_path(
            "Agents/ross-coulthart/AGENT.md",
            "Agents/"
        ));
        assert!(is_polluted_state_path("Agents", "Agents/"));
        assert!(!is_polluted_state_path(
            "ross-coulthart/AGENT.md",
            "Agents/"
        ));
        assert!(!is_polluted_state_path("Agentsmith/profile.md", "Agents/"));
    }

    #[test]
    fn repairs_only_entries_with_explicit_filesystem_evidence() {
        let prefix = "notes/";
        let states = ["notes/a.txt", "notes/b.txt", "notes/c.txt", "plain.txt"]
            .into_iter()
            .map(|p| FileState::new(p.to_string(), "h".to_string(), 1, Utc::now()))
            .collect::<Vec<_>>();

        // notes/a.txt: prefixed path missing, stripped path present → phantom,
        // safely repaired.
        let prefixed = ["notes/b.txt"];
        let stripped = ["a.txt", "b.txt"];
        let repairs = polluted_state_repairs(
            &states,
            prefix,
            |p| prefixed.contains(&p),
            |p| stripped.contains(&p),
        );
        assert_eq!(repairs, vec!["notes/a.txt"]);

        // notes/b.txt: the prefixed file itself exists on disk → valid baseline,
        // never repaired even though the stripped twin also exists.
        let prefixed = ["notes/b.txt"];
        let stripped = ["b.txt"];
        let repairs = polluted_state_repairs(
            &states,
            prefix,
            |p| prefixed.contains(&p),
            |p| stripped.contains(&p),
        );
        assert!(
            !repairs.iter().any(|p| p == "notes/b.txt"),
            "an entry whose prefixed path exists is a valid baseline and must be kept"
        );

        // notes/c.txt: neither prefixed nor stripped path exists → ambiguous,
        // conservatively kept.
        let prefixed: [&str; 0] = [];
        let stripped: [&str; 0] = [];
        let repairs = polluted_state_repairs(
            &states,
            prefix,
            |p| prefixed.contains(&p),
            |p| stripped.contains(&p),
        );
        assert!(
            !repairs.iter().any(|p| p == "notes/c.txt"),
            "an entry with no filesystem evidence either way must be kept"
        );

        // Non-prefix paths are never candidates.
        let repairs = polluted_state_repairs(
            &states,
            prefix,
            |p| prefixed.contains(&p),
            |p| stripped.contains(&p),
        );
        assert!(
            !repairs.iter().any(|p| p == "plain.txt"),
            "non-prefix entries are never repaired"
        );
    }

    #[test]
    fn repairs_prefix_entries_when_the_real_file_lives_at_the_stripped_path() {
        // A genuine historical pollution: the DB stored the full remote path
        // notes/deep/file.md but the real local file is deep/file.md.
        let prefix = "notes/";
        let states = [FileState::new(
            "notes/deep/file.md".to_string(),
            "h".to_string(),
            1,
            Utc::now(),
        )];
        let repairs = polluted_state_repairs(
            &states,
            prefix,
            |p| p == "notes/something-else.md", // prefixed path absent
            |p| p == "deep/file.md",            // stripped path present
        );
        assert_eq!(repairs, vec!["notes/deep/file.md"]);
    }

    // ── remote_delete_is_new ────────────────────────────────────────

    #[test]
    fn delete_time_predating_last_sync_is_not_new() {
        // The tombstone's authoritative delete time predates our last sync, so
        // we already synced after the deletion and must not remove the file.
        let last_sync = utc("2026-03-23 17:12:33");
        let remote_delete = last_sync - Duration::days(6);
        let state = make_state("f", last_sync);

        assert!(!remote_delete_is_new(
            None,
            Some(remote_delete),
            Some(&state)
        ));
    }

    #[test]
    fn delete_newer_than_last_sync_is_new() {
        let last_sync = utc("2026-03-23 17:12:33");
        let remote_delete = last_sync + Duration::seconds(1);
        let state = make_state("f", last_sync);

        assert!(remote_delete_is_new(
            None,
            Some(remote_delete),
            Some(&state)
        ));
    }

    #[test]
    fn rev_evidence_overrides_clock_skew() {
        // A genuinely-new deletion on a remote host whose clock LAGS ours:
        // the tombstone's wall-clock delete time predates our last_sync_at,
        // which would wrongly discard it — but the monotonic revision proves
        // it happened after our last sync. The deletion is new.
        let last_sync = utc("2026-03-23 17:12:33");
        // Our last stored rev is generation 3; the tombstone is generation 4.
        let mut state = make_state("f", last_sync);
        state.couch_rev = Some(CouchRev::new("3-abc").must());
        // Remote clock is ~2 days behind ours → delete_time looks stale.
        let skewed_delete_time = last_sync - Duration::days(2);

        assert!(remote_delete_is_new(
            Some("4-def"),
            Some(skewed_delete_time),
            Some(&state),
        ));
    }

    #[test]
    fn stale_delete_with_older_or_equal_rev_is_not_new() {
        // A tombstone whose revision is not ahead of our stored revision is
        // stale even if its wall-clock time looks "new" (the reverse skew).
        let last_sync = utc("2026-03-23 17:12:33");
        let mut state = make_state("f", last_sync);
        state.couch_rev = Some(CouchRev::new("3-abc").must());
        let future_delete_time = last_sync + Duration::days(2);

        assert!(!remote_delete_is_new(
            Some("3-abc"), // same generation → not newer
            Some(future_delete_time),
            Some(&state),
        ));
        assert!(!remote_delete_is_new(
            Some("2-old"), // older generation → not newer
            Some(future_delete_time),
            Some(&state),
        ));
    }

    // ── arbitrate_remote_delete ─────────────────────────────────────

    #[test]
    fn unchanged_local_file_propagates_new_delete() {
        // Local file unchanged since last sync + new deletion → apply.
        let last_sync = utc("2026-03-23 17:12:33");
        let state = make_state("f", last_sync);
        let remote_delete = last_sync + Duration::seconds(1);

        assert_eq!(
            arbitrate_remote_delete(
                Some(&state),
                None,
                Some(remote_delete),
                Some(state.modified_at),
                ContentMatch::Matches,
            ),
            RemoteDeleteVerdict::Apply
        );
    }

    #[test]
    fn missing_local_file_with_new_delete_is_applied() {
        // No local file on disk (nothing to protect) and the delete is newer
        // than the last sync → apply it (a no-op locally, but recorded).
        let last_sync = utc("2026-03-23 17:12:33");
        let state = make_state("f", last_sync);
        let remote_delete = last_sync + Duration::seconds(1);

        assert_eq!(
            arbitrate_remote_delete(
                Some(&state),
                None,
                Some(remote_delete),
                None,
                ContentMatch::Matches,
            ),
            RemoteDeleteVerdict::Apply
        );
    }

    #[test]
    fn locally_edited_file_conflicts_with_remote_delete() {
        // The remote delete is newer than the last sync, but the local file was
        // edited since the last sync (on-disk mtime differs from stored), so
        // the deletion races a local edit → conflict.
        let last_sync = utc("2026-03-23 17:12:33");
        let remote_delete = last_sync + Duration::seconds(1);
        let state = make_state("f", last_sync);
        let edited_local = state.modified_at + Duration::hours(1);

        assert_eq!(
            arbitrate_remote_delete(
                Some(&state),
                None,
                Some(remote_delete),
                Some(edited_local),
                ContentMatch::Matches,
            ),
            RemoteDeleteVerdict::Conflict
        );
    }

    #[test]
    fn same_mtime_content_edit_conflicts_with_remote_delete() {
        // The local mtime matches the stored sync-time mtime (cp -p, rsync -t,
        // touch -r preserved it) but the content differs → the same-mtime edit
        // must be protected from the remote delete.
        let last_sync = utc("2026-03-23 17:12:33");
        let remote_delete = last_sync + Duration::seconds(1);
        let state = make_state("f", last_sync);

        assert_eq!(
            arbitrate_remote_delete(
                Some(&state),
                None,
                Some(remote_delete),
                Some(state.modified_at), // mtime matches
                ContentMatch::Differs,   // ...but content differs
            ),
            RemoteDeleteVerdict::Conflict
        );
    }

    #[test]
    fn untracked_local_file_conflicts_with_remote_delete() {
        // No stored state for an existing local file: the tombstone cannot be
        // trusted to delete it → conflict (preserve the untracked file).
        let remote_delete = utc("2026-03-23 17:12:33");

        assert_eq!(
            arbitrate_remote_delete(
                None,
                None,
                Some(remote_delete),
                Some(remote_delete),
                ContentMatch::Matches,
            ),
            RemoteDeleteVerdict::Conflict
        );
        // No stored state and no local file → nothing to do.
        assert_eq!(
            arbitrate_remote_delete(None, None, Some(remote_delete), None, ContentMatch::Matches,),
            RemoteDeleteVerdict::Skip
        );
    }

    #[test]
    fn stale_delete_with_unchanged_local_is_skipped() {
        // Local unchanged but the deletion predates our last sync → skip.
        let last_sync = utc("2026-03-23 17:12:33");
        let remote_delete = last_sync - Duration::days(6);
        let state = make_state("f", last_sync);

        assert_eq!(
            arbitrate_remote_delete(
                Some(&state),
                None,
                Some(remote_delete),
                Some(state.modified_at),
                ContentMatch::Matches,
            ),
            RemoteDeleteVerdict::Skip
        );
    }

    // ── remote_is_newer ─────────────────────────────────────────────

    #[test]
    fn remote_is_newer_when_mtime_after_last_sync() {
        let last_sync = utc("2026-07-28 10:00:00");
        let remote_mtime = utc("2026-07-28 12:00:00");
        assert!(remote_is_newer(
            Some(remote_mtime),
            Some(&make_state("f", last_sync)),
        ));
    }

    #[test]
    fn remote_not_newer_when_mtime_before_last_sync() {
        let last_sync = utc("2026-07-28 12:00:00");
        let remote_mtime = utc("2026-07-28 10:00:00");
        assert!(!remote_is_newer(
            Some(remote_mtime),
            Some(&make_state("f", last_sync)),
        ));
    }

    #[test]
    fn remote_is_newer_when_no_mtime_available() {
        let last_sync = utc("2026-07-28 10:00:00");
        assert!(remote_is_newer(None, Some(&make_state("f", last_sync))));
    }

    #[test]
    fn remote_is_newer_when_no_stored_state() {
        let remote_mtime = utc("2026-07-28 12:00:00");
        assert!(remote_is_newer(Some(remote_mtime), None));
    }

    // ── remote_revision_changed ─────────────────────────────────────

    #[test]
    fn revision_changed_when_different() {
        assert!(remote_revision_changed(Some("2-def"), Some("1-abc")));
    }

    #[test]
    fn revision_unchanged_when_same() {
        assert!(!remote_revision_changed(Some("1-abc"), Some("1-abc")));
    }

    #[test]
    fn revision_changed_when_stored_rev_missing() {
        assert!(remote_revision_changed(Some("1-abc"), None));
    }

    #[test]
    fn revision_not_changed_when_remote_rev_missing() {
        assert!(!remote_revision_changed(None, Some("1-abc")));
    }

    #[test]
    fn revision_not_changed_when_both_missing() {
        assert!(!remote_revision_changed(None, None));
    }

    // ── live_should_apply_remote ────────────────────────────────────

    #[test]
    fn live_remote_change_with_stale_mtime_downloads_when_local_unchanged() {
        // The remote edit advances the CouchDB revision, but its mtime is
        // stale/older than the local mtime — e.g. preserved via cp -p,
        // rsync -t, git checkout, or touch -t. The old mtime heuristic would
        // treat local as newer and wrongly upload, clobbering the remote edit.
        // Revision-based arbitration downloads because the local file is
        // unchanged since the last sync.
        let last_sync = utc("2026-07-28 10:00:00");
        let state = make_state("f.txt", last_sync);
        // Local mtime is identical to the stored sync-time mtime (same machine,
        // immune to clock skew).
        let local_mtime = state.modified_at;

        assert!(live_should_apply_remote(
            Some("2-def"), // remote rev advanced past stored "1-abc"
            Some(&state),
            LocalPresence::Present,
            local_mtime,
        ));
    }

    #[test]
    fn live_remote_change_uploads_when_local_changed_since_sync() {
        // Both sides changed: remote rev advanced AND the local file was edited
        // since the last sync → upload local to arbitrate the concurrent edit.
        let last_sync = utc("2026-07-28 10:00:00");
        let state = make_state("f.txt", last_sync);
        let local_mtime = state.modified_at + Duration::seconds(5);

        assert!(!live_should_apply_remote(
            Some("2-def"),
            Some(&state),
            LocalPresence::Present,
            local_mtime,
        ));
    }

    #[test]
    fn live_remote_change_downloads_when_local_file_absent() {
        // No local file to preserve — the remote change is authoritative.
        let last_sync = utc("2026-07-28 10:00:00");
        let state = make_state("f.txt", last_sync);

        assert!(live_should_apply_remote(
            Some("2-def"),
            Some(&state),
            LocalPresence::Absent,
            state.modified_at,
        ));
    }

    #[test]
    fn live_remote_echo_with_matching_rev_does_not_download() {
        // Remote revision still equals the stored revision — our own echo —
        // so there is nothing new to download (the live handler also skips
        // these up front).
        let last_sync = utc("2026-07-28 10:00:00");
        let state = make_state("f.txt", last_sync);

        assert!(!live_should_apply_remote(
            Some("1-abc"),
            Some(&state),
            LocalPresence::Present,
            state.modified_at,
        ));
    }

    #[test]
    fn live_remote_change_preserves_untracked_local_file() {
        // No stored state for an existing local file: it cannot be proven
        // unchanged, so it is preserved by uploading rather than overwritten.
        let last_sync = utc("2026-07-28 10:00:00");

        assert!(!live_should_apply_remote(
            Some("2-def"),
            None,
            LocalPresence::Present,
            last_sync
        ));
    }

    // ── triage_changes: local deletes ───────────────────────────────

    #[test]
    fn local_delete_always_uploads() {
        let local = vec![local_change("f.txt", ChangeType::Deleted)];
        let result = triage_changes(
            local,
            Vec::new(),
            &HashMap::new(),
            "",
            std::path::Path::new(""),
        );

        assert_eq!(result.uploads.len(), 1);
        assert_eq!(result.uploads[0].path(), "f.txt");
        assert!(result.needs_comparison.is_empty());
        assert!(result.downloads.is_empty());
    }

    #[test]
    fn local_delete_racing_remote_edit_needs_comparison() {
        // Local-delete / remote-edit is an edit/delete conflict: the local
        // delete must not blindly upload (which would destroy the remote edit).
        // It is surfaced for comparison instead.
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(last_sync + Duration::hours(1)),
            Some("2-def"), // remote revision advanced past stored "1-abc"
        )];
        let mut states = HashMap::new();
        states.insert("f.txt".to_string(), make_state("f.txt", last_sync));

        let local = vec![local_change("f.txt", ChangeType::Deleted)];
        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        assert!(
            result.uploads.is_empty(),
            "local delete racing a remote edit must not upload"
        );
        assert_eq!(result.needs_comparison.len(), 1);
        assert_eq!(result.needs_comparison[0].path, "f.txt");
    }

    #[test]
    fn local_delete_with_unchanged_remote_uploads() {
        // Remote revision matches what we stored (no remote change) → the local
        // delete propagates normally.
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(last_sync - Duration::hours(1)),
            Some("1-abc"), // same revision as stored
        )];
        let mut states = HashMap::new();
        states.insert("f.txt".to_string(), make_state("f.txt", last_sync));

        let local = vec![local_change("f.txt", ChangeType::Deleted)];
        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.uploads.len(), 1);
        assert_eq!(result.uploads[0].path(), "f.txt");
        assert!(result.needs_comparison.is_empty());
    }

    #[test]
    fn local_delete_with_remote_also_deleted_uploads_idempotently() {
        // Both sides deleted: the local delete is an idempotent no-op against
        // the already-deleted remote and cleans up the local state row. It must
        // NOT be surfaced as an edit/delete conflict.
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Deleted,
            Some(last_sync + Duration::hours(1)),
            None,
        )];
        let mut states = HashMap::new();
        states.insert("f.txt".to_string(), make_state("f.txt", last_sync));

        let local = vec![local_change("f.txt", ChangeType::Deleted)];
        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.uploads.len(), 1);
        assert_eq!(result.uploads[0].path(), "f.txt");
        assert!(result.needs_comparison.is_empty());
    }

    #[test]
    fn local_delete_racing_remote_edit_without_stored_state_uploads() {
        // No tracked local base to arbitrate against: the local delete of an
        // untracked file propagates (the remote edit is treated as independent).
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(last_sync + Duration::hours(1)),
            Some("2-def"),
        )];

        let local = vec![local_change("f.txt", ChangeType::Deleted)];
        let result = triage_changes(local, remote, &HashMap::new(), "", std::path::Path::new(""));

        assert_eq!(result.uploads.len(), 1);
        assert_eq!(result.uploads[0].path(), "f.txt");
        assert!(result.needs_comparison.is_empty());
    }

    // ── triage_changes: upload when remote unchanged ────────────────

    #[test]
    fn local_created_uploads_when_no_remote() {
        let local = vec![local_change("f.txt", ChangeType::Created)];
        let result = triage_changes(
            local,
            Vec::new(),
            &HashMap::new(),
            "",
            std::path::Path::new(""),
        );

        assert_eq!(result.uploads.len(), 1);
        assert_eq!(result.uploads[0].path(), "f.txt");
        // Create is planned against an absent remote; a doc appearing before
        // publication is a concurrent-creation race, not a license to overwrite.
        assert_eq!(result.uploads[0].expected_rev(), ExpectedRemote::Absent);
    }

    #[test]
    fn local_modified_uploads_when_remote_unchanged() {
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(last_sync - Duration::hours(1)), // mtime before last sync
            Some("1-abc"),
        )];
        let mut states = HashMap::new();
        states.insert("f.txt".to_string(), make_state("f.txt", last_sync));

        let local = vec![local_change("f.txt", ChangeType::Modified)];
        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.uploads.len(), 1);
        // Overwrite is planned against the observed remote revision; a remote
        // edit landing between planning and publication must be rejected.
        assert_eq!(
            result.uploads[0].expected_rev(),
            ExpectedRemote::At("1-abc".to_string())
        );
    }

    // ── triage_changes: needs comparison when both changed ──────────

    #[test]
    fn both_changed_needs_comparison() {
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(last_sync + Duration::hours(1)), // mtime after last sync
            Some("2-def"),
        )];
        let mut states = HashMap::new();
        states.insert("f.txt".to_string(), make_state("f.txt", last_sync));

        let local = vec![local_change("f.txt", ChangeType::Modified)];
        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.needs_comparison.len(), 1);
        assert_eq!(result.needs_comparison[0].path, "f.txt");
        assert_eq!(
            result.needs_comparison[0].outcome,
            TriageOutcome::NeedsComparison
        );
        assert!(result.uploads.is_empty());
    }

    // ── triage_changes: downloads when remote not in local ──────────

    #[test]
    fn stale_mtime_concurrent_edit_needs_comparison() {
        // Finding #1: a remote edit carrying a stale mtime (cp -p, rsync -t,
        // git checkout, touch -t) must still be surfaced as a concurrent
        // change via the authoritative CouchDB revision, not silently
        // overwritten by a local upload.
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(last_sync - Duration::hours(1)), // stale mtime BEFORE last sync
            Some("2-def"),                        // ...but the revision advanced
        )];
        let mut states = HashMap::new();
        states.insert("f.txt".to_string(), make_state("f.txt", last_sync));

        let local = vec![local_change("f.txt", ChangeType::Modified)];
        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.needs_comparison.len(), 1);
        assert_eq!(result.needs_comparison[0].path, "f.txt");
        assert_eq!(
            result.needs_comparison[0].outcome,
            TriageOutcome::NeedsComparison
        );
        assert!(result.uploads.is_empty());
    }

    #[test]
    fn same_revision_remote_uploads_even_with_stale_mtime() {
        // Guard: when the remote revision is unchanged from what we stored, a
        // stale mtime must not turn it into a false conflict — we still upload.
        let last_sync = utc("2026-07-28 10:00:00");
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(last_sync - Duration::hours(1)), // stale mtime
            Some("1-abc"),                        // same revision
        )];
        let mut states = HashMap::new();
        states.insert("f.txt".to_string(), make_state("f.txt", last_sync));

        let local = vec![local_change("f.txt", ChangeType::Modified)];
        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.uploads.len(), 1);
        assert!(result.needs_comparison.is_empty());
    }

    #[test]
    fn remote_new_file_downloads_when_not_tracked() {
        let remote = vec![remote_change(
            "remote/f.txt",
            ChangeType::Created,
            Some(utc("2026-07-28 12:00:00")),
            Some("1-abc"),
        )];
        let result = triage_changes(
            Vec::new(),
            remote,
            &HashMap::new(),
            "remote/",
            std::path::Path::new(""),
        );

        assert_eq!(result.downloads.len(), 1);
        assert_eq!(result.downloads[0].path(), "remote/f.txt");
    }

    #[test]
    fn remote_new_file_skipped_when_local_copy_exists_in_root_dir() {
        // The existence check must resolve against the sync root (root_dir),
        // not the process CWD, so a remote file whose local counterpart exists
        // under the root is not downloaded/overwritten.
        let temp_dir = TempDir::new().must();
        std::fs::write(temp_dir.path().join("f.txt"), b"local copy").must();

        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Created,
            Some(utc("2026-07-28 12:00:00")),
            Some("1-abc"),
        )];
        let result = triage_changes(Vec::new(), remote, &HashMap::new(), "", temp_dir.path());

        assert!(
            result.downloads.is_empty(),
            "existing local file must not be downloaded"
        );
    }

    #[test]
    fn remote_new_file_downloads_over_existing_empty_directory() {
        // A remote file whose local counterpart is an existing (leftover/empty)
        // directory is a directory-to-file transition: it must be downloaded,
        // not silently skipped as if it were an untracked local file. The old
        // `exists()` check wrongly treated the directory as a file and skipped
        // it, leaving the remote file permanently unsynced.
        let temp_dir = TempDir::new().must();
        std::fs::create_dir_all(temp_dir.path().join("f.txt")).must();

        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Created,
            Some(utc("2026-07-28 12:00:00")),
            Some("1-abc"),
        )];
        let result = triage_changes(Vec::new(), remote, &HashMap::new(), "", temp_dir.path());

        assert_eq!(
            result.downloads.len(),
            1,
            "a remote file over an existing directory must be downloaded for transition"
        );
        assert_eq!(result.downloads[0].path(), "f.txt");
    }

    #[test]
    fn remote_modified_downloads_when_revision_changed() {
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(utc("2026-07-28 12:00:00")),
            Some("2-def"),
        )];
        let mut states = HashMap::new();
        let mut state = make_state("f.txt", utc("2026-07-28 10:00:00"));
        state.couch_rev = Some(CouchRev::new("1-abc").must());
        states.insert("f.txt".to_string(), state);

        let result = triage_changes(Vec::new(), remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.downloads.len(), 1);
    }

    #[test]
    fn remote_unchanged_skips_when_revision_same() {
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Modified,
            Some(utc("2026-07-28 12:00:00")),
            Some("1-abc"),
        )];
        let mut states = HashMap::new();
        let mut state = make_state("f.txt", utc("2026-07-28 10:00:00"));
        state.couch_rev = Some(CouchRev::new("1-abc").must());
        states.insert("f.txt".to_string(), state);

        let result = triage_changes(Vec::new(), remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.downloads.len(), 0);
        assert_eq!(result.skipped.len(), 1);
    }

    // ── triage_changes: remote delete ───────────────────────────────

    #[test]
    fn remote_delete_applied_when_newer_than_last_sync() {
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Deleted,
            Some(utc("2026-07-28 12:00:00")),
            None,
        )];
        let mut states = HashMap::new();
        states.insert(
            "f.txt".to_string(),
            make_state("f.txt", utc("2026-07-28 10:00:00")),
        );

        let result = triage_changes(Vec::new(), remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.remote_deletes.len(), 1);
    }

    #[test]
    fn remote_delete_skipped_when_stale() {
        let remote = vec![remote_change(
            "f.txt",
            ChangeType::Deleted,
            Some(utc("2026-07-28 08:00:00")),
            None,
        )];
        let mut states = HashMap::new();
        states.insert(
            "f.txt".to_string(),
            make_state("f.txt", utc("2026-07-28 10:00:00")),
        );

        let result = triage_changes(Vec::new(), remote, &states, "", std::path::Path::new(""));

        assert_eq!(result.remote_deletes.len(), 0);
        assert_eq!(result.skipped.len(), 1);
    }

    // ── triage_changes: remote prefix handling ──────────────────────

    #[test]
    fn remote_prefix_is_stripped_when_mapping_remote_paths() {
        assert_eq!(
            remote_path_to_local_path("Agents/ross-coulthart/AGENT.md", "Agents/"),
            "ross-coulthart/AGENT.md"
        );
        assert_eq!(
            remote_path_to_local_path("notes/test.md", ""),
            "notes/test.md"
        );
    }

    #[test]
    fn triage_with_remote_prefix_matches_correctly() {
        // Local file at "doc.txt", remote stores it as "prefix/doc.txt"
        let local = vec![local_change("doc.txt", ChangeType::Modified)];
        let remote = vec![remote_change(
            "prefix/doc.txt",
            ChangeType::Modified,
            Some(utc("2026-07-28 08:00:00")), // before last sync
            Some("1-abc"),
        )];
        let mut states = HashMap::new();
        states.insert(
            "doc.txt".to_string(),
            make_state("doc.txt", utc("2026-07-28 10:00:00")),
        );

        let result = triage_changes(local, remote, &states, "prefix/", std::path::Path::new(""));

        // Remote mtime is before last sync → upload local
        assert_eq!(result.uploads.len(), 1);
        assert_eq!(result.uploads[0].path(), "doc.txt");
    }

    // ── plan_remote_rebuild ─────────────────────────────────────────

    #[test]
    fn remote_rebuild_uploads_local_files_and_deletes_remote_orphans() {
        use crate::models::FileDoc;
        let local_states = vec![
            FileState::new(
                "notes/a.md".to_string(),
                "hash-a".to_string(),
                10,
                Utc::now(),
            ),
            FileState::new(
                "notes/b.md".to_string(),
                "hash-b".to_string(),
                20,
                Utc::now(),
            ),
        ];
        let remote_docs = vec![
            FileDoc::new("mirror/notes/a.md".to_string(), String::new(), 10),
            FileDoc::new("mirror/notes/orphan.md".to_string(), String::new(), 30),
            FileDoc {
                deleted: true,
                ..FileDoc::new("mirror/notes/deleted.md".to_string(), String::new(), 0)
            },
        ];

        let (uploads, remote_deletes) = plan_remote_rebuild(local_states, remote_docs, "mirror/");

        assert_eq!(
            uploads,
            vec!["notes/a.md".to_string(), "notes/b.md".to_string()]
        );
        assert_eq!(remote_deletes, vec!["mirror/notes/orphan.md".to_string()]);
    }

    // ── plan_local_rebuild ──────────────────────────────────────────

    #[test]
    fn local_rebuild_deletes_local_files_and_downloads_live_remote_docs() {
        use crate::models::FileDoc;
        let local_states = vec![
            FileState::new(
                "notes/old.md".to_string(),
                "hash-old".to_string(),
                10,
                Utc::now(),
            ),
            FileState::new(
                "notes/extra.md".to_string(),
                "hash-extra".to_string(),
                20,
                Utc::now(),
            ),
        ];
        let remote_docs = vec![
            FileDoc::new("mirror/notes/new.md".to_string(), String::new(), 15),
            FileDoc {
                deleted: true,
                ..FileDoc::new("mirror/notes/deleted.md".to_string(), String::new(), 0)
            },
        ];

        let (local_deletes, remote_downloads) = plan_local_rebuild(local_states, remote_docs);

        assert_eq!(
            local_deletes,
            vec!["notes/old.md".to_string(), "notes/extra.md".to_string()]
        );
        assert_eq!(remote_downloads, vec!["mirror/notes/new.md".to_string()]);
    }

    // ── Integration-style: mixed changes ────────────────────────────

    #[test]
    fn triage_mixed_scenario() {
        // Simulate multiple changes of different types
        let last_sync = utc("2026-07-28 10:00:00");

        let local = vec![
            // Local delete → upload
            local_change("delete_me.txt", ChangeType::Deleted),
            // Local new file → upload
            local_change("new_file.txt", ChangeType::Created),
            // Both changed → needs comparison
            local_change("both_changed.txt", ChangeType::Modified),
        ];

        let remote = vec![
            remote_change(
                "both_changed.txt",
                ChangeType::Modified,
                Some(last_sync + Duration::hours(1)),
                Some("2-def"),
            ),
            // Remote new file → download
            remote_change(
                "remote_new.txt",
                ChangeType::Created,
                Some(utc("2026-07-28 12:00:00")),
                Some("1-abc"),
            ),
            // Remote delete → apply
            remote_change(
                "remote_delete.txt",
                ChangeType::Deleted,
                Some(last_sync + Duration::hours(1)),
                None,
            ),
        ];

        let mut states = HashMap::new();
        states.insert(
            "delete_me.txt".to_string(),
            make_state("delete_me.txt", last_sync),
        );
        states.insert(
            "both_changed.txt".to_string(),
            make_state("both_changed.txt", last_sync),
        );
        states.insert(
            "remote_delete.txt".to_string(),
            make_state("remote_delete.txt", last_sync),
        );

        let result = triage_changes(local, remote, &states, "", std::path::Path::new(""));

        // Local delete queued for upload
        assert_eq!(result.uploads.len(), 2);
        let upload_paths: Vec<&str> = result
            .uploads
            .iter()
            .map(crate::models::change::Change::path)
            .collect();
        assert!(upload_paths.contains(&"delete_me.txt"));
        assert!(upload_paths.contains(&"new_file.txt"));

        // Both-changed flagged for comparison
        assert_eq!(result.needs_comparison.len(), 1);
        assert_eq!(result.needs_comparison[0].path, "both_changed.txt");

        // Remote new file queued for download
        assert_eq!(result.downloads.len(), 1);
        assert_eq!(result.downloads[0].path(), "remote_new.txt");

        // Remote delete applied
        assert_eq!(result.remote_deletes.len(), 1);
        assert_eq!(result.remote_deletes[0].path(), "remote_delete.txt");
    }
}
