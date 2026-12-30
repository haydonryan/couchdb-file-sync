//! Regression guard for the lint configuration reconciled in [#7441].
//!
//! Dropping the lint-group `priority = -1` entries or the deny-level lints
//! re-breaks `cargo clippy -- -D warnings`; this test pins both contracts so
//! the gate cannot silently regress.

use std::fs;
use std::path::Path;

use couchdb_file_sync::test_support::Must;

fn manifest_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read_config(file: &str) -> String {
    let path = manifest_dir().join(file);
    fs::read_to_string(&path).must_with("read lint configuration")
}

/// Collects `key = value` entries from a TOML table, ignoring comments and
/// blank lines. Values keep their inline-table or quoted representation.
fn table_entries(config: &str, table: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut in_table = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_table = trimmed == format!("[{table}]");
            continue;
        }
        if !in_table || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        entries.push((key.trim().to_string(), value.trim().to_string()));
    }
    entries
}

fn lookup<'a>(entries: &'a [(String, String)], key: &str) -> &'a str {
    entries
        .iter()
        .find(|(entry_key, _)| entry_key == key)
        .map(|(_, value)| value.as_str())
        .must_with("lint entry must exist")
}

/// Reads a field from an inline TOML table such as `{ level = "warn", priority = -1 }`.
fn inline_field(table: &str, field: &str) -> String {
    let inner = table
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .must_with("lint group must be an inline table");
    inner
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| key.trim() == field)
        .map(|(_, value)| value.trim().trim_matches('"').to_string())
        .must_with("inline field must exist")
}

#[test]
fn lint_groups_keep_priority_and_deny_lints_stay_enabled() {
    let manifest = read_config("Cargo.toml");
    let clippy = table_entries(&manifest, "lints.clippy");

    for group in ["all", "pedantic", "nursery"] {
        let table = lookup(&clippy, group);
        assert_eq!(
            inline_field(table, "level"),
            "warn",
            "lint group `{group}` must stay at warn"
        );
        assert_eq!(
            inline_field(table, "priority"),
            "-1",
            "lint group `{group}` must keep priority -1 so individual denies win"
        );
    }

    let denied = [
        "undocumented_unsafe_blocks",
        "allow_attributes_without_reason",
        "unwrap_used",
        "expect_used",
        "panic",
        "fn_params_excessive_bools",
        "dbg_macro",
    ];
    for lint in denied {
        assert_eq!(
            lookup(&clippy, lint),
            "\"deny\"",
            "lint `{lint}` must stay denied"
        );
    }

    let rust = table_entries(&manifest, "lints.rust");
    assert_eq!(lookup(&rust, "unsafe_code"), "\"warn\"");
    assert_eq!(lookup(&rust, "missing_debug_implementations"), "\"warn\"");

    let clippy_toml = read_config("clippy.toml");
    let max_bools = clippy_toml
        .lines()
        .map(str::trim)
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "max-fn-params-bools").then(|| value.trim())
        })
        .must_with("clippy.toml must set max-fn-params-bools");
    assert_eq!(max_bools, "0", "boolean parameters must stay banned");
}
