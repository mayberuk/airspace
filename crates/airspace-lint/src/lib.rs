//! These rules are a declared subset of dp test-policy's catalog, listed in `rule-ids.txt`.
//! A new rule enters dp's catalog first.

#![deny(unsafe_code)]

mod rules;

use std::path::Path;
use std::sync::LazyLock;

pub use airspace_proto::{LintFinding as Finding, Severity};
use globset::{GlobBuilder, GlobSet};

use rules::{Language, Scanner};

static TEST_FILES: LazyLock<GlobSet> = LazyLock::new(|| {
    let mut builder = GlobSet::builder();
    for pattern in [
        "**/*_test.go",
        "**/*.{test,spec}.{ts,tsx,js,jsx,mjs,cjs}",
        "**/test_*.py",
        "**/*_test.py",
        "**/tests/**/*.rs",
        "**/tests/**/*.sh",
    ] {
        builder.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .expect("valid test-file glob"),
        );
    }
    builder.build().expect("valid test-file globs")
});

pub fn is_test_file(path: impl AsRef<Path>) -> bool {
    TEST_FILES.is_match(path)
}

/// Findings use one-based lines and character columns at the matched value or call.
pub fn lint_file(path: impl AsRef<Path>, text: &str, allowed_rules: &[String]) -> Vec<Finding> {
    let path = path.as_ref();
    if !is_test_file(path) {
        return Vec::new();
    }
    let Some(language) = Language::for_path(path) else {
        return Vec::new();
    };
    let path = path.to_string_lossy();
    let mut scanner = Scanner::new(language);
    let mut findings = Vec::new();
    let mut previous = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let (matches, allowed) = scanner.scan(line);
        for (offset, rule) in matches {
            let id = rule.id();
            if allowed.contains(&id)
                || previous.contains(&id)
                || allowed_rules.iter().any(|name| name == id)
            {
                continue;
            }
            findings.push(Finding {
                path: path.to_string(),
                line: u32::try_from(index + 1).unwrap_or(u32::MAX),
                col: u32::try_from(line[..offset].chars().count() + 1).unwrap_or(u32::MAX),
                rule: id.to_owned(),
                severity: rule.severity(),
                message: rule.message().to_owned(),
            });
        }
        previous = allowed;
    }
    findings
}
