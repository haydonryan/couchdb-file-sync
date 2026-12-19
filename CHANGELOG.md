# Changelog

## [Unreleased]

### Fixed

- Retried the `dep-bump-couchdb-file-sync` Concourse job after build 203
  errored during worker volume creation (`failed to create volume`) before any
  task step ran; the retriggered build 204 passed the pre-push test/clippy gates
  and pushed the dependency upgrade `796cfb1`, confirming the pipeline is
  green.
- Retried the `dep-bump-couchdb-file-sync` Concourse job after build 199
  errored during worker volume creation (`failed to create volume`) instead of
  reporting a source failure; the baseline `just test` and `just check` gates
  pass on commit `1d80142`, and the retriggered build 200 confirms the
  pipeline.
- Upgraded `rusqlite` to 0.44 and adapted the `CouchRev` and `FileSize`
  `ToSql` implementations to the new `Assign`-based `to_sql` signature, so the
  dependency-upgrade CI job no longer fails its post-upgrade checks.
- Aligned the `models::ignore::tests::pathname_pattern_is_root_relative`
  proptest with gitignore semantics: a pathname pattern hides descendants only
  when the ancestor directory itself matches the root-relative pattern, so
  proptest 1.12.0's shrunk `dir/file/outer = "-"` case passes the
  dependency-upgrade CI test check.

## [0.6.0] - 2026-12-11

This major release carries ten breaking API checks reported by
`cargo-semver-checks` against the v0.5.0 tag. The breaks are intentional:
restoring the v0.5.0 API would require reverting the snapshot-aware revision
tracking, change fingerprints, strict ignore parsing, and bounded live-mode
rescan behavior added since that release. Library consumers must migrate;
the CLI command surface remains compatible.

### Breaking changes

1. **`constructible_struct_adds_field`** — exhaustively constructible public
   structs gained fields:
   - `FileDoc.deleted_at`, `FileDoc.hash`
   - `FileState.change_fingerprint`
   - `SyncConfig.rescan_interval_secs`, `SyncConfig.tombstone_retention_secs`,
     `SyncConfig.orphan_chunk_grace_secs`, `SyncConfig.legacy_chunk_data`
   - `ChunkDoc.created_at`, `ChunkDoc.codec`

   Struct literals must include the new fields; prefer `..Default::default()`
   where the struct implements `Default`.

2. **`constructible_struct_adds_private_field`** — `IgnoreEntry` gained private
   fields `pathname`, `basename`, `dir_only`, and `anchored`. The struct can no
   longer be built exhaustively from outside the crate; construct ignore policy
   through `IgnoreMatcher::from_config` / `extend_from_file`.

3. **`enum_struct_variant_field_added`** — `Change` struct variants gained
   fields: `expected_rev` on `LocalCreated` and `LocalModified`, and `rev` on
   `RemoteDeleted`. Construction must include them; exhaustive matches should
   use `..` patterns.

4. **`function_missing`** — `sync::triage::should_apply_remote_delete` was
   removed. Use the triage decisions returned by `triage_changes`.

5. **`function_parameter_count_changed`** — public function arity changed:
   - `sync::triage::triage_changes`: 4 → 5 parameters
   - `cli::commands::sync` (and its `cli::sync` re-export): 3 → 4 parameters
   - `cli::commands::rebuild_remote` (and `cli::rebuild_remote`): 2 → 3 parameters
   - `cli::commands::resolve` (and `cli::resolve`): 2 → 3 parameters
   - `cli::commands::rebuild_local` (and `cli::rebuild_local`): 2 → 3 parameters

6. **`function_requires_different_generic_type_params`** —
   `sync::triage::triage_changes` now takes one generic type parameter (was
   zero); turbofish callers must supply the new parameter.

7. **`inherent_method_missing`** — public methods removed:
   - `LocalDb::queue_change`, `LocalDb::get_pending_changes`,
     `LocalDb::mark_changes_processed`, `LocalDb::clear_processed_changes`
   - `IgnoreMatcher::from_file`

   Use the current local-state and `IgnoreMatcher::from_config` APIs instead.

8. **`method_parameter_count_changed`** — public method arity changed:
   - `Scanner::detect_changes`: 2 → 3 parameters
   - `AsyncFileWatcher::start`: 3 → 6 parameters
   - `CouchDb::get_changes_feed`: 2 → 3 parameters
   - `FileWatcher::new`: 3 → 6 parameters
   - `Change::remote_deleted`: 2 → 3 parameters

9. **`struct_pub_field_missing`** — public fields removed from `IgnoreEntry`:
   `matcher` and `is_negation`.

10. **`struct_pub_field_now_doc_hidden`** — `IgnoreEntry.is_negation` is now
    doc-hidden and no longer part of the documented public API.

### Migration notes

- Treat `IgnoreEntry` as opaque: build and query policies with `IgnoreMatcher`.
- Use `Default` plus struct-update syntax for the expanded configuration and
  document structs.
- Match `Change` variants with `..` and supply the new revision fields when
  constructing them.
- Update calls to the changed CLI library functions; the `couchdb-file-sync`
  binary's command-line flags and behavior are unchanged.
