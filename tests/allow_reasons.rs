//! Regression guard for the ohmyrust `ALLOW_WITHOUT_REASON` rule.
//!
//! Every production `#[allow(...)]` attribute must carry `reason = "..."`.
//! The audit rule only inspects single-line attributes; this guard also covers
//! the multi-line attribute form used throughout `src/`.

use std::fs;
use std::path::Path;
use walkdir::WalkDir;

use couchdb_file_sync::test_support::Must;

/// Returns the index of the line closing the attribute that starts at `start`
/// plus the full attribute block text.
fn attribute_block(lines: &[String], start: usize) -> Option<(usize, String)> {
    let mut depth: i32 = 0;
    let mut block = String::new();
    let mut saw_open = false;
    for (offset, line) in lines.iter().enumerate().skip(start) {
        for ch in line.chars() {
            if ch == '(' {
                depth += 1;
                saw_open = true;
            } else if ch == ')' {
                depth -= 1;
            }
        }
        block.push_str(line);
        block.push('\n');
        if saw_open && depth <= 0 {
            return Some((offset, block));
        }
    }
    None
}

#[test]
fn production_allow_attributes_carry_reasons() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();

    for entry in WalkDir::new(&src_root).into_iter().filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }

        let content = fs::read_to_string(path).must_with("read source file");
        let lines: Vec<String> = content.lines().map(str::to_string).collect();

        let mut index = 0;
        while index < lines.len() {
            if lines[index].trim_start().starts_with("#[allow(") {
                let Some((end, block)) = attribute_block(&lines, index) else {
                    offenders.push(format!(
                        "{}:{}: unterminated #[allow(...)]",
                        path.display(),
                        index + 1
                    ));
                    break;
                };
                if !block.contains("reason") {
                    offenders.push(format!(
                        "{}:{}: #[allow(...)] without reason",
                        path.display(),
                        index + 1
                    ));
                }
                index = end + 1;
            } else {
                index += 1;
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "ALLOW_WITHOUT_REASON offenders:\n{}",
        offenders.join("\n")
    );
}
