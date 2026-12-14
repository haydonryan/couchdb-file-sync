use crate::config::IgnoreConfig;
use globset::{Glob, GlobMatcher};
use std::collections::HashSet;
use std::path::Path;
use tracing::{debug, warn};

/// Whether an ignore path refers to a file or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// A regular file.
    File,
    /// A directory (or a directory ancestor prefix).
    Directory,
}

impl PathKind {
    /// Classify a filesystem path by whether it is currently a directory.
    #[must_use]
    pub fn of(path: &Path) -> Self {
        if path.is_dir() {
            Self::Directory
        } else {
            Self::File
        }
    }
}

/// How malformed ignore patterns are handled during parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseMode {
    /// Warn and skip malformed lines.
    Lenient,
    /// Abort with an error on the first malformed line.
    Strict,
}

/// Whether a compiled pattern excludes matching paths or re-includes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternPolarity {
    /// A regular rule that excludes matching paths.
    Exclude,
    /// A negation (`!`) rule that re-includes matching paths.
    Include,
}

/// A single compiled ignore entry.
///
/// Each entry is compiled into either a *pathname* glob (patterns containing a
/// `/` or `**`, matched against the full root-relative path) or a *basename*
/// glob (slashless patterns, matched against any single path component).
/// `dir_only` marks a trailing-`/` pattern that only matches directories, and
/// `anchored` marks a leading-`/` slashless pattern that only matches at the
/// sync root.
#[derive(Debug, Clone)]
pub struct IgnoreEntry {
    /// Full-path glob for patterns containing a `/` or `**`.
    pathname: Option<GlobMatcher>,
    /// Single-component glob for slashless patterns.
    basename: Option<GlobMatcher>,
    /// Whether this is a negation pattern (prefixed with `!`).
    is_negation: bool,
    /// Whether the pattern ends with `/`, so it only matches directories.
    dir_only: bool,
    /// Whether the pattern starts with `/`, anchoring a slashless pattern to
    /// the sync root. Pathname patterns are inherently root-anchored.
    anchored: bool,
}

impl IgnoreEntry {
    /// Whether this entry matches `path` (root-relative) as a file or
    /// directory. A pattern that excludes an ancestor directory excludes
    /// everything beneath it, so every ancestor prefix is checked too.
    fn matches(&self, path: &str, kind: PathKind) -> bool {
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        for i in 0..comps.len() {
            let prefix = comps[..=i].join("/");
            let prefix_is_dir = if i < comps.len() - 1 {
                PathKind::Directory
            } else {
                kind
            };
            if self.matches_prefix(&prefix, prefix_is_dir) {
                return true;
            }
        }
        false
    }

    /// Whether this entry matches a single root-relative path prefix.
    fn matches_prefix(&self, prefix: &str, kind: PathKind) -> bool {
        if let Some(basename) = &self.basename {
            let last = prefix.rsplit('/').next().unwrap_or(prefix);
            if !basename.is_match(last) {
                return false;
            }
            // A leading-`/` slashless pattern is anchored to the root.
            if self.anchored && prefix.contains('/') {
                return false;
            }
            if self.dir_only && kind != PathKind::Directory {
                return false;
            }
            true
        } else if let Some(pathname) = &self.pathname {
            if !pathname.is_match(prefix) {
                return false;
            }
            if self.dir_only && kind != PathKind::Directory {
                return false;
            }
            true
        } else {
            false
        }
    }
}

/// Manages ignore patterns from .sync-ignore files
#[derive(Debug, Clone)]
pub struct IgnoreMatcher {
    patterns: Vec<IgnoreEntry>,
}

impl Default for IgnoreMatcher {
    fn default() -> Self {
        Self::empty()
    }
}

impl IgnoreMatcher {
    /// Create an empty matcher (ignores nothing)
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            patterns: Vec::new(),
        }
    }

    /// Parse patterns from string content, tolerating malformed lines by
    /// warning and skipping them (used by internal/legacy callers).
    #[must_use]
    pub fn from_content(content: &str) -> Self {
        let patterns = match Self::parse_patterns(content, ParseMode::Lenient) {
            Ok(patterns) => patterns,
            Err(error) => {
                warn!("Failed to parse ignore patterns leniently: {error}");
                Vec::new()
            }
        };
        Self { patterns }
    }

    /// Append patterns parsed strictly from `content` to this matcher.
    ///
    /// # Errors
    ///
    /// Returns an error on the first malformed pattern; the matcher is left
    /// unchanged on failure.
    pub fn extend_from_content_result(&mut self, content: &str) -> anyhow::Result<()> {
        let entries = Self::parse_patterns(content, ParseMode::Strict)?;
        self.patterns.extend(entries);
        Ok(())
    }

    /// Append patterns parsed strictly from the file at `path` to this matcher.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or contains a malformed
    /// pattern (fail closed).
    pub fn extend_from_file(&mut self, path: &Path) -> anyhow::Result<()> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read ignore file {}: {}", path.display(), e))?;
        self.extend_from_content_result(&content)
    }

    /// Build the effective ignore policy from every configured source.
    ///
    /// Sources are applied in precedence order, and because later patterns
    /// override earlier ones (a negation can re-include a path ignored by an
    /// earlier pattern), later sources take precedence:
    ///
    /// 1. `config.patterns` — inline YAML patterns.
    /// 2. Each file in `config.ignore_files`, in listed order.
    /// 3. `.sync-ignore` — always applied last (highest precedence), unless it
    ///    was already listed in `ignore_files`.
    ///
    /// This fails closed: a malformed pattern in any source, or an explicitly
    /// configured `ignore_files` entry that is missing or unreadable, aborts
    /// the build with an error so the operator's exclusion policy can never
    /// silently degrade to "ignore nothing". The default `.sync-ignore` file is
    /// optional — if absent it is skipped — but any explicitly configured
    /// `ignore_files` entry must exist and be readable.
    ///
    /// # Errors
    ///
    /// Returns an error if a configured pattern is malformed or a configured
    /// ignore file is missing, unreadable, or malformed.
    pub fn from_config(root: &Path, config: &IgnoreConfig) -> anyhow::Result<Self> {
        let mut matcher = Self {
            patterns: Self::parse_patterns(&config.patterns.join("\n"), ParseMode::Strict)?,
        };

        let mut seen = HashSet::new();
        for file in &config.ignore_files {
            matcher.extend_from_file(&root.join(file))?;
            seen.insert(file.as_str());
        }

        // `.sync-ignore` is always the final, highest-precedence source. Skip
        // re-processing it if the operator already listed it in `ignore_files`.
        if !seen.contains(".sync-ignore") {
            let sync_ignore = root.join(".sync-ignore");
            if sync_ignore.exists() {
                matcher.extend_from_file(&sync_ignore)?;
            }
        }

        Ok(matcher)
    }

    /// Parse gitignore-style pattern lines into compiled entries.
    ///
    /// When `mode` is [`ParseMode::Lenient`] a malformed line is warned and
    /// skipped (legacy behavior); when it is [`ParseMode::Strict`] the first
    /// malformed line aborts the parse with an error so operator-configured
    /// rules fail closed.
    fn parse_patterns(content: &str, mode: ParseMode) -> anyhow::Result<Vec<IgnoreEntry>> {
        let mut patterns = Vec::new();

        for raw in content.lines() {
            // A leading `\#` or `\!` escapes the comment/negation marker so the
            // pattern matches a literal `#` or `!` (gitignore semantics).
            let (escaped_marker, line) = if raw.starts_with("\\#") || raw.starts_with("\\!") {
                (true, &raw[1..])
            } else {
                (false, raw)
            };
            let line = line.trim();

            // Skip empty lines and comments
            if line.is_empty() {
                continue;
            }
            if !escaped_marker && line.starts_with('#') {
                continue;
            }

            let is_negation = !escaped_marker && line.starts_with('!');
            let pattern_str = if is_negation { &line[1..] } else { line };

            // Skip empty patterns after removing !
            let pattern_str = pattern_str.trim();
            if pattern_str.is_empty() {
                continue;
            }

            // Convert gitignore pattern to a compiled entry
            let polarity = if is_negation {
                PatternPolarity::Include
            } else {
                PatternPolarity::Exclude
            };
            let entry = match Self::compile_pattern(pattern_str, polarity) {
                Ok(entry) => entry,
                Err(e) => {
                    if mode == ParseMode::Strict {
                        return Err(anyhow::anyhow!(
                            "invalid ignore pattern '{pattern_str}': {e}"
                        ));
                    }
                    warn!("Invalid ignore pattern '{}': {}", pattern_str, e);
                    continue;
                }
            };

            patterns.push(entry);
            debug!("Added ignore pattern: {} (negation: {})", line, is_negation);
        }

        Ok(patterns)
    }

    /// Compile a gitignore-style pattern into a matcher entry.
    fn compile_pattern(pattern: &str, polarity: PatternPolarity) -> anyhow::Result<IgnoreEntry> {
        let mut pat = pattern;
        let mut dir_only = false;
        let mut anchored = false;

        // A trailing `/` restricts the pattern to directories.
        if pat.ends_with('/') {
            dir_only = true;
            pat = &pat[..pat.len() - 1];
        }
        // A leading `/` anchors a slashless pattern to the sync root.
        if pat.starts_with('/') {
            anchored = true;
            pat = &pat[1..];
        }
        if pat.is_empty() {
            anyhow::bail!("empty pattern");
        }

        // Patterns containing a path separator or `**` match across separators
        // against the full root-relative path; slashless patterns match a
        // single component at any depth.
        let matcher = Glob::new(pat)?;
        if pat.contains('/') || pat.contains("**") {
            Ok(IgnoreEntry {
                pathname: Some(matcher.compile_matcher()),
                basename: None,
                is_negation: polarity == PatternPolarity::Include,
                dir_only,
                anchored,
            })
        } else {
            Ok(IgnoreEntry {
                pathname: None,
                basename: Some(matcher.compile_matcher()),
                is_negation: polarity == PatternPolarity::Include,
                dir_only,
                anchored,
            })
        }
    }

    /// Check if a path matches any ignore pattern, honoring gitignore ordering
    /// and negation semantics. An ancestor directory that ends up excluded
    /// excludes the whole subtree beneath it (matching git's rule that a file
    /// inside an excluded directory cannot be re-included).
    #[must_use]
    pub fn is_ignored(&self, path: &str, kind: PathKind) -> bool {
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        if comps.is_empty() {
            return false;
        }

        let mut excluded = false;
        for i in 0..comps.len() {
            let prefix = comps[..=i].join("/");
            let prefix_is_dir = if i < comps.len() - 1 {
                PathKind::Directory
            } else {
                kind
            };

            // Apply every pattern in order; the last match wins, so a negation
            // can re-include a path an earlier pattern excluded.
            for entry in &self.patterns {
                if entry.matches_prefix(&prefix, prefix_is_dir) {
                    excluded = !entry.is_negation;
                }
            }

            // An excluded directory hides everything below it.
            if prefix_is_dir == PathKind::Directory && i < comps.len() - 1 && excluded {
                return true;
            }
        }

        excluded
    }

    /// Returns true if any pattern (positive or negation) matches the path or
    /// an ancestor directory of it.
    fn has_matching_pattern(&self, path: &str, kind: PathKind) -> bool {
        self.patterns.iter().any(|entry| entry.matches(path, kind))
    }

    /// Check if a file should be ignored
    #[must_use]
    pub fn should_ignore(&self, path: &Path) -> bool {
        let path_str = path.to_string_lossy();

        // Always ignore .sync-ignore itself and internal files
        if path.file_name() == Some(std::ffi::OsStr::new(".sync-ignore")) {
            return true;
        }
        if path_str.contains(".couchdb-file-sync/") || path_str.contains(".couchfs/") {
            return true;
        }

        // Default rule: ignore any path with a dot-prefixed component.
        let dotfile = path.components().any(|component| {
            matches!(
                component,
                std::path::Component::Normal(name)
                    if name.to_str().is_some_and(|s| s.starts_with('.'))
            )
        });

        let kind = PathKind::of(path);
        let pattern_ignored = self.is_ignored(&path_str, kind);

        if dotfile {
            // An explicit pattern takes precedence over the default dotfile
            // rule, so a negation (e.g. `!.env`) can re-include a dotfile.
            // When no pattern matches the dotfile, keep the default ignore.
            if !self.has_matching_pattern(&path_str, kind) {
                return true;
            }
        }

        pattern_ignored
    }

    /// Returns true if no patterns are defined
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn test_ignore_wildcard() {
        let matcher = IgnoreMatcher::from_content("*.log");
        assert!(matcher.is_ignored("debug.log", PathKind::File));
        assert!(matcher.is_ignored("error.log", PathKind::File));
        assert!(!matcher.is_ignored("app.txt", PathKind::File));
    }

    #[test]
    fn test_ignore_directory() {
        let matcher = IgnoreMatcher::from_content("build/");
        assert!(matcher.is_ignored("build/output.bin", PathKind::File));
        assert!(matcher.is_ignored("build/", PathKind::Directory));
    }

    #[test]
    fn test_negation() {
        let matcher = IgnoreMatcher::from_content("*.log\n!important.log");
        assert!(matcher.is_ignored("debug.log", PathKind::File));
        assert!(!matcher.is_ignored("important.log", PathKind::File));
    }

    #[test]
    fn test_comments_and_empty_lines() {
        let matcher = IgnoreMatcher::from_content("# This is a comment\n\n*.tmp");
        assert!(matcher.is_ignored("file.tmp", PathKind::File));
        assert!(!matcher.is_ignored("# This is a comment", PathKind::File));
    }

    #[test]
    fn test_dotfiles_ignored() {
        let matcher = IgnoreMatcher::empty();
        assert!(matcher.should_ignore(Path::new(".hidden")));
        assert!(matcher.should_ignore(Path::new(".couchdb-file-sync2")));
        assert!(matcher.should_ignore(Path::new(".git")));
        assert!(matcher.should_ignore(Path::new("folder/.hidden")));
        assert!(matcher.should_ignore(Path::new(".dotdir/file.txt")));
        assert!(!matcher.should_ignore(Path::new("visible")));
        assert!(!matcher.should_ignore(Path::new("folder/visible.txt")));
    }

    #[test]
    fn test_negation_reincludes_dotfile() {
        // A negation pattern re-includes a dotfile the default rule ignores.
        let matcher = IgnoreMatcher::from_content("!.env");
        assert!(!matcher.should_ignore(Path::new(".env")));
        // Unrelated dotfiles are still ignored by default.
        assert!(matcher.should_ignore(Path::new(".other")));
        // Non-dotfiles remain unaffected.
        assert!(!matcher.should_ignore(Path::new("visible.txt")));
    }

    #[test]
    fn test_negation_reincludes_nested_dotfile() {
        let matcher = IgnoreMatcher::from_content("!config/.env");
        assert!(!matcher.should_ignore(Path::new("config/.env")));
        assert!(matcher.should_ignore(Path::new("config/.other")));
    }

    #[test]
    fn test_negation_does_not_override_explicit_ignore() {
        // A positive pattern still wins over the dotfile default re-include.
        let matcher = IgnoreMatcher::from_content("!.env\n.env");
        assert!(matcher.should_ignore(Path::new(".env")));
    }

    #[test]
    fn test_gitignore_semantics_table() {
        // (pattern, path, is_dir, expected_ignored)
        let cases: &[(&str, &str, bool, bool)] = &[
            // Root anchoring: a leading `/` matches only at the sync root.
            ("/secret.txt", "secret.txt", false, true),
            ("/secret.txt", "dir/secret.txt", false, false),
            ("/cache", "cache", true, true),
            ("/cache", "nested/cache", true, false),
            // Slashless directory-only pattern matches at any depth.
            ("cache/", "cache/x.txt", false, true),
            ("cache/", "nested/cache/a.txt", false, true),
            ("cache/", "a/b/cache/y.txt", false, true),
            ("cache/", "cache.txt", false, false),
            ("cache/", "visible.txt", false, false),
            // Slashless name matches the directory and everything beneath it.
            ("private", "private", true, true),
            ("private", "private/a.txt", false, true),
            ("private", "a/private/x.txt", false, true),
            ("private", "privatex", false, false),
            // ** patterns match at any depth, leaving unrelated files visible.
            ("**/cache/", "cache/x.txt", false, true),
            ("**/cache/", "a/b/cache/y.txt", false, true),
            ("**/cache/", "visible.txt", false, false),
            ("**/cache/", "cache.txt", false, false),
            ("**/target", "target", true, true),
            ("**/target", "a/b/target", true, true),
            // Internal-slash patterns are relative to the sync root.
            ("docs/*.md", "docs/readme.md", false, true),
            ("docs/*.md", "sub/docs/readme.md", false, false),
        ];

        for (i, (pattern, path, is_dir, expected)) in cases.iter().enumerate() {
            let matcher = IgnoreMatcher::from_content(pattern);
            assert_eq!(
                matcher.is_ignored(
                    path,
                    if *is_dir {
                        PathKind::Directory
                    } else {
                        PathKind::File
                    },
                ),
                *expected,
                "case {i}: pattern {pattern:?} vs {path:?} (dir={is_dir})"
            );
        }
    }

    #[test]
    fn test_ordered_negation_and_ancestor_exclusion() {
        // A negation after a positive re-includes the path.
        let matcher = IgnoreMatcher::from_content("*.log\n!important.log");
        assert!(!matcher.is_ignored("important.log", PathKind::File));
        assert!(matcher.is_ignored("debug.log", PathKind::File));
        // Order matters: a positive after a negation wins.
        let matcher = IgnoreMatcher::from_content("!important.log\n*.log");
        assert!(matcher.is_ignored("important.log", PathKind::File));
        // A file inside an excluded directory cannot be re-included.
        let matcher = IgnoreMatcher::from_content("cache/\n!cache/keep.txt");
        assert!(matcher.is_ignored("cache/keep.txt", PathKind::File));
        // Re-including the directory itself allows its contents again.
        let matcher = IgnoreMatcher::from_content("cache/\n!cache/");
        assert!(!matcher.is_ignored("cache/keep.txt", PathKind::File));
    }

    #[test]
    fn test_escaped_literals() {
        // \# at line start is a literal #, not a comment.
        let matcher = IgnoreMatcher::from_content("\\#secret");
        assert!(matcher.is_ignored("#secret", PathKind::File));
        assert!(!matcher.is_ignored("other", PathKind::File));
        // \! at line start is a literal !, not a negation.
        let matcher = IgnoreMatcher::from_content("\\!bang");
        assert!(matcher.is_ignored("!bang", PathKind::File));
        // \* inside a pattern is a literal asterisk.
        let matcher = IgnoreMatcher::from_content("\\*foo");
        assert!(matcher.is_ignored("*foo", PathKind::File));
        assert!(!matcher.is_ignored("xfoo", PathKind::File));
    }

    fn safe_segment() -> impl Strategy<Value = String> {
        proptest::string::string_regex("[a-z0-9_-]{1,12}").unwrap()
    }

    fn malformed_pattern() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec!["[", "[]", "[!", "[!]", "[z-a]", "[z--]"])
    }

    proptest! {
        #[test]
        fn lenient_parse_compiles_every_valid_basename(name in safe_segment()) {
            let matcher = IgnoreMatcher::from_content(&name);
            prop_assert!(!matcher.is_empty());
            prop_assert!(matcher.is_ignored(&name, PathKind::File));
            prop_assert!(matcher.is_ignored(&name, PathKind::Directory));
        }

        #[test]
        fn negation_order_makes_the_last_matching_line_win(name in safe_segment()) {
            let negated = IgnoreMatcher::from_content(&format!("{name}\n!{name}"));
            prop_assert!(!negated.is_ignored(&name, PathKind::File));
            let positive_last = IgnoreMatcher::from_content(&format!("!{name}\n{name}"));
            prop_assert!(positive_last.is_ignored(&name, PathKind::File));
        }

        #[test]
        fn directory_only_pattern_matches_descendants_but_not_files(
            dir in safe_segment(),
            child in safe_segment(),
        ) {
            let matcher = IgnoreMatcher::from_content(&format!("{dir}/"));
            let descendant = format!("{dir}/{child}");
            prop_assert!(matcher.is_ignored(&dir, PathKind::Directory));
            prop_assert!(matcher.is_ignored(&descendant, PathKind::File));
            prop_assert!(!matcher.is_ignored(&dir, PathKind::File));
        }

        #[test]
        fn anchored_slashless_pattern_matches_only_at_the_root(
            name in safe_segment(),
            parent in safe_segment(),
        ) {
            let matcher = IgnoreMatcher::from_content(&format!("/{name}"));
            prop_assert!(matcher.is_ignored(&name, PathKind::File));
            let nested = format!("{parent}/{name}");
            prop_assert_eq!(matcher.is_ignored(&nested, PathKind::File), parent == name);
        }

        #[test]
        fn pathname_pattern_is_root_relative(
            dir in safe_segment(),
            file in safe_segment(),
            outer in safe_segment(),
        ) {
            let matcher = IgnoreMatcher::from_content(&format!("{dir}/{file}"));
            let target = format!("{dir}/{file}");
            let nested = format!("{outer}/{dir}/{file}");
            prop_assert!(matcher.is_ignored(&target, PathKind::File));
            // The ancestor prefix `outer/dir` coincides with the pattern only
            // when all three segments are equal. In that case `outer/dir` is
            // itself the excluded directory, so gitignore semantics hide every
            // path beneath it — the root-relative rule still holds otherwise.
            let ancestor_is_the_pattern = outer == dir && dir == file;
            prop_assert_eq!(
                matcher.is_ignored(&nested, PathKind::File),
                ancestor_is_the_pattern
            );
        }

        #[test]
        fn slashless_pattern_compiles_as_basename(name in safe_segment()) {
            let entry = IgnoreMatcher::compile_pattern(&name, PatternPolarity::Exclude).unwrap();
            prop_assert!(entry.basename.is_some());
            prop_assert!(entry.pathname.is_none());
            prop_assert!(!entry.dir_only);
            prop_assert!(!entry.anchored);
            prop_assert!(!entry.is_negation);
        }

        #[test]
        fn slashed_pattern_compiles_as_pathname(
            dir in safe_segment(),
            file in safe_segment(),
        ) {
            let entry = IgnoreMatcher::compile_pattern(&format!("{dir}/{file}"), PatternPolarity::Exclude).unwrap();
            prop_assert!(entry.pathname.is_some());
            prop_assert!(entry.basename.is_none());
        }

        #[test]
        fn compile_pattern_tracks_directory_only_and_anchor(name in safe_segment()) {
            let directory_entry = IgnoreMatcher::compile_pattern(&format!("{name}/"), PatternPolarity::Exclude).unwrap();
            prop_assert!(directory_entry.dir_only);
            prop_assert!(!directory_entry.anchored);
            prop_assert!(directory_entry.basename.is_some());
            let anchored_entry = IgnoreMatcher::compile_pattern(&format!("/{name}"), PatternPolarity::Exclude).unwrap();
            prop_assert!(anchored_entry.anchored);
            prop_assert!(!anchored_entry.dir_only);
            prop_assert!(anchored_entry.basename.is_some());
        }

        #[test]
        fn compile_pattern_marks_negation_from_polarity(
            name in safe_segment(),
            polarity in prop::sample::select(vec![PatternPolarity::Exclude, PatternPolarity::Include]),
        ) {
            let entry = IgnoreMatcher::compile_pattern(&name, polarity).unwrap();
            prop_assert_eq!(entry.is_negation, polarity == PatternPolarity::Include);
        }

        #[test]
        fn strict_parse_rejects_malformed_pattern_without_mutating(
            pattern in malformed_pattern()
        ) {
            let mut matcher = IgnoreMatcher::empty();
            let err = matcher.extend_from_content_result(pattern);
            prop_assert!(err.is_err());
            prop_assert!(matcher.is_empty());
        }

        #[test]
        fn lenient_parse_skips_malformed_patterns(pattern in malformed_pattern()) {
            let matcher = IgnoreMatcher::from_content(pattern);
            prop_assert!(matcher.is_empty());
        }

        #[test]
        fn negation_reincludes_a_dotfile(name in safe_segment()) {
            let dotfile = format!(".{name}");
            let negated = IgnoreMatcher::from_content(&format!("!{dotfile}"));
            prop_assert!(!negated.should_ignore(Path::new(&dotfile)));
            prop_assert!(IgnoreMatcher::empty().should_ignore(Path::new(&dotfile)));
            let positive = IgnoreMatcher::from_content(&dotfile);
            prop_assert!(positive.should_ignore(Path::new(&dotfile)));
        }

        #[test]
        fn internal_state_paths_are_always_ignored(
            name in safe_segment(),
            child in safe_segment(),
        ) {
            let matcher = IgnoreMatcher::empty();
            let couchdb_state = format!("{name}.couchdb-file-sync/{child}");
            let couchfs_state = format!("{name}.couchfs/{child}");
            let visible = format!("visible-{name}.txt");
            prop_assert!(matcher.should_ignore(Path::new(&couchdb_state)));
            prop_assert!(matcher.should_ignore(Path::new(&couchfs_state)));
            prop_assert!(matcher.should_ignore(Path::new(".sync-ignore")));
            prop_assert!(!matcher.should_ignore(Path::new(&visible)));
        }

        #[test]
        fn empty_matcher_is_empty_and_ignores_nothing(name in safe_segment()) {
            let matcher = IgnoreMatcher::empty();
            prop_assert!(matcher.is_empty());
            prop_assert!(!matcher.is_ignored(&name, PathKind::File));
            let populated = IgnoreMatcher::from_content(&name);
            prop_assert!(!populated.is_empty());
        }

        #[test]
        fn excluded_directory_hides_negated_child(
            dir in safe_segment(),
            child in safe_segment(),
        ) {
            let hidden = IgnoreMatcher::from_content(&format!("{dir}/\n!{dir}/{child}"));
            let hidden_path = format!("{dir}/{child}");
            prop_assert!(hidden.is_ignored(&hidden_path, PathKind::File));
            let reinclude_dir = IgnoreMatcher::from_content(&format!("{dir}/\n!{dir}/"));
            prop_assert!(!reinclude_dir.is_ignored(&hidden_path, PathKind::File));
        }

        #[test]
        fn empty_or_slash_only_paths_are_not_ignored(
            path in prop::sample::select(vec!["", "/", "///", "//"])
        ) {
            let matcher = IgnoreMatcher::from_content("*.txt");
            prop_assert!(!matcher.is_ignored(path, PathKind::File));
        }
    }

    // ── Direct matches_prefix / parse_patterns coverage ───────────────────

    #[test]
    fn matches_prefix_basename_matches_any_component_and_kind() {
        let entry = IgnoreMatcher::compile_pattern("*.log", PatternPolarity::Exclude).unwrap();
        assert!(entry.matches_prefix("debug.log", PathKind::File));
        assert!(entry.matches_prefix("dir/debug.log", PathKind::File));
        assert!(entry.matches_prefix("debug.log", PathKind::Directory));
        assert!(!entry.matches_prefix("debug.txt", PathKind::File));
    }

    #[test]
    fn matches_prefix_anchored_basename_only_matches_at_root() {
        let entry =
            IgnoreMatcher::compile_pattern("/secret.txt", PatternPolarity::Exclude).unwrap();
        assert!(entry.matches_prefix("secret.txt", PathKind::File));
        assert!(
            !entry.matches_prefix("dir/secret.txt", PathKind::File),
            "anchored slashless pattern must not match nested paths"
        );
        assert!(!entry.matches_prefix("other.txt", PathKind::File));
    }

    #[test]
    fn matches_prefix_directory_only_rejects_files_at_every_depth() {
        let entry = IgnoreMatcher::compile_pattern("cache/", PatternPolarity::Exclude).unwrap();
        assert!(entry.matches_prefix("cache", PathKind::Directory));
        assert!(entry.matches_prefix("nested/cache", PathKind::Directory));
        assert!(!entry.matches_prefix("cache", PathKind::File));
        assert!(!entry.matches_prefix("nested/cache", PathKind::File));
    }

    #[test]
    fn matches_prefix_pathname_matches_full_root_relative_path() {
        let entry = IgnoreMatcher::compile_pattern("docs/*.md", PatternPolarity::Exclude).unwrap();
        assert!(entry.matches_prefix("docs/readme.md", PathKind::File));
        assert!(
            !entry.matches_prefix("other/docs/readme.md", PathKind::File),
            "pathname patterns are root-relative"
        );
        assert!(!entry.matches_prefix("docs/readme.txt", PathKind::File));
    }

    #[test]
    fn matches_prefix_directory_only_pathname_rejects_files() {
        let entry = IgnoreMatcher::compile_pattern("docs/", PatternPolarity::Exclude).unwrap();
        assert!(entry.matches_prefix("docs", PathKind::Directory));
        assert!(!entry.matches_prefix("docs", PathKind::File));
    }

    #[test]
    fn matches_prefix_entry_without_matchers_never_matches() {
        let entry = IgnoreEntry {
            pathname: None,
            basename: None,
            is_negation: false,
            dir_only: false,
            anchored: false,
        };
        assert!(!entry.matches_prefix("anything", PathKind::File));
    }

    #[test]
    fn parse_patterns_lenient_skips_malformed_and_strict_fails() {
        // Lenient mode drops the malformed line and keeps the valid one.
        let lenient = IgnoreMatcher::parse_patterns("*.log\n[bad\n", ParseMode::Lenient).unwrap();
        assert_eq!(lenient.len(), 1);
        assert!(lenient[0].matches_prefix("debug.log", PathKind::File));

        // Strict mode fails closed on the malformed line.
        assert!(IgnoreMatcher::parse_patterns("*.log\n[bad\n", ParseMode::Strict).is_err());
    }

    #[test]
    fn parse_patterns_escaped_markers_are_literal_not_comment_or_negation() {
        let hash = IgnoreMatcher::parse_patterns("\\#literal", ParseMode::Strict).unwrap();
        assert_eq!(hash.len(), 1);
        assert!(!hash[0].is_negation);
        assert!(hash[0].matches_prefix("#literal", PathKind::File));

        let bang = IgnoreMatcher::parse_patterns("\\!bang", ParseMode::Strict).unwrap();
        assert_eq!(bang.len(), 1);
        assert!(!bang[0].is_negation);
        assert!(bang[0].matches_prefix("!bang", PathKind::File));
    }

    #[test]
    fn parse_patterns_skips_comments_empty_and_bare_negation() {
        let entries =
            IgnoreMatcher::parse_patterns("# comment\n\n!\n*.tmp\n", ParseMode::Strict).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].matches_prefix("file.tmp", PathKind::File));
    }

    #[test]
    fn matches_walks_ancestors_and_marks_ancestors_as_directories() {
        let dir_only = IgnoreMatcher::compile_pattern("cache/", PatternPolarity::Exclude).unwrap();
        assert!(dir_only.matches("cache/x.txt", PathKind::File));
        assert!(dir_only.matches("cache", PathKind::Directory));
        assert!(!dir_only.matches("cache", PathKind::File));

        let anchored =
            IgnoreMatcher::compile_pattern("/secret.txt", PatternPolarity::Exclude).unwrap();
        assert!(anchored.matches("secret.txt", PathKind::File));
        assert!(!anchored.matches("dir/secret.txt", PathKind::File));

        let pathname =
            IgnoreMatcher::compile_pattern("docs/*.md", PatternPolarity::Exclude).unwrap();
        assert!(pathname.matches("docs/readme.md", PathKind::File));
        assert!(!pathname.matches("other/docs/readme.md", PathKind::File));
        assert!(!pathname.matches("docs/readme.txt", PathKind::File));
    }

    #[test]
    fn is_ignored_walks_ancestors_for_directory_only_patterns() {
        let matcher = IgnoreMatcher::from_content("cache/");
        assert!(matcher.is_ignored("cache/x.txt", PathKind::File));
        assert!(matcher.is_ignored("cache/sub/y.txt", PathKind::File));
        assert!(matcher.is_ignored("cache", PathKind::Directory));
        assert!(!matcher.is_ignored("cache", PathKind::File));
        assert!(!matcher.is_ignored("visible.txt", PathKind::File));
    }

    #[test]
    fn pathname_pattern_excludes_descendants_only_when_the_ancestor_matches() {
        // A pathname pattern ignores the directory it names and everything
        // beneath it; an unrelated ancestor with the same trailing segments
        // is not ignored because the pattern is root-relative.
        let matcher = IgnoreMatcher::from_content("a/a");
        assert!(matcher.is_ignored("a/a", PathKind::Directory));
        assert!(matcher.is_ignored("a/a/a", PathKind::File));
        assert!(!matcher.is_ignored("b/a/a", PathKind::File));
    }
}
