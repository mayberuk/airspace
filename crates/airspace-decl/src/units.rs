use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::{DeclError, REPO_FILE, StepDecl};

const SKIPPED_DIRS: [&str; 3] = [".git", "node_modules", "target"];

pub trait GoLister {
    /// Absolute directories of the Go packages `pattern` names, resolved in `dir`.
    fn list(&self, dir: &Path, pattern: &str) -> io::Result<Vec<PathBuf>>;
}

/// Runs `go list -f '{{.Dir}}' <pattern>` in the step dir.
#[derive(Clone, Copy, Debug, Default)]
pub struct GoList;

impl GoLister for GoList {
    fn list(&self, dir: &Path, pattern: &str) -> io::Result<Vec<PathBuf>> {
        go_list(dir, pattern, |_| {})
    }
}

/// [`GoList`] for a caller that has to change the command before it starts.
#[derive(Clone, Copy, Debug)]
pub struct PreparedGoList(pub fn(&mut Command));

impl GoLister for PreparedGoList {
    fn list(&self, dir: &Path, pattern: &str) -> io::Result<Vec<PathBuf>> {
        go_list(dir, pattern, self.0)
    }
}

fn go_list(dir: &Path, pattern: &str, prepare: fn(&mut Command)) -> io::Result<Vec<PathBuf>> {
    let mut command = Command::new("go");
    command
        .args(["list", "-f", "{{.Dir}}", pattern])
        .current_dir(dir)
        .stdin(Stdio::null());
    prepare(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "go list {pattern} failed: {}",
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect())
}

/// The step's units: files matched by its globs, relative to the step dir, and Go packages as
/// `./relative` paths (`.` for the step dir itself), sorted and de-duplicated.
pub fn expand_units(
    step: &StepDecl,
    repo_root: &Path,
    go: &dyn GoLister,
) -> Result<Vec<String>, DeclError> {
    let file = repo_root.join(REPO_FILE);
    let error = |line: Option<usize>, key: &str, message: String| DeclError {
        file: file.clone(),
        line,
        key: format!("steps.{}.{key}", step.id),
        message,
    };
    let dir = repo_root.join(&step.dir);
    let mut units = BTreeSet::new();
    let mut globs = GlobSetBuilder::new();
    let mut any_glob = false;

    for unit in &step.units {
        let unit_error = |message: String| error(Some(unit.line), "units", message);
        if let Some(pattern) = unit.pattern.strip_prefix("go:") {
            let packages = go
                .list(&dir, pattern.trim())
                .map_err(|failure| unit_error(failure.to_string()))?;
            let canonical = dir.canonicalize().ok();
            for package in packages {
                let relative = package
                    .strip_prefix(&dir)
                    .ok()
                    .or_else(|| package.strip_prefix(canonical.as_ref()?).ok())
                    .and_then(Path::to_str)
                    .ok_or_else(|| {
                        unit_error(format!(
                            "go list returned {} outside the step dir",
                            package.display()
                        ))
                    })?;
                units.insert(if relative.is_empty() {
                    ".".to_owned()
                } else {
                    format!("./{relative}")
                });
            }
        } else {
            let pattern = unit.pattern.strip_prefix("./").unwrap_or(&unit.pattern);
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|failure| unit_error(format!("invalid glob: {failure}")))?;
            globs.add(glob);
            any_glob = true;
        }
    }

    if any_glob {
        let globs = globs
            .build()
            .map_err(|failure| error(None, "units", failure.to_string()))?;
        walk(&dir, "", &globs, &mut units)
            .map_err(|failure| error(None, "dir", format!("{}: {failure}", dir.display())))?;
    }
    Ok(units.into_iter().collect())
}

fn walk(dir: &Path, prefix: &str, globs: &GlobSet, units: &mut BTreeSet<String>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if !SKIPPED_DIRS.contains(&name.as_str()) {
                walk(&entry.path(), &relative, globs, units)?;
            }
        } else if entry.path().is_file() && globs.is_match(&relative) {
            units.insert(relative);
        }
    }
    Ok(())
}
