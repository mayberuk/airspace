use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::{DeclError, REPO_FILE, StepDecl};

const SKIPPED_DIRS: [&str; 3] = [".git", "node_modules", "target"];

pub trait GoLister {
    /// Absolute directories of the Go packages `pattern` names, resolved in `dir`, as a caller
    /// with `env` would list them.
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        env: &BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>>;
}

/// Lists as the caller with `env`, whatever environment it is asked for: [`expand_units`] has
/// none of its own to give.
#[derive(Clone, Copy)]
pub struct CallerGo<'a> {
    pub go: &'a dyn GoLister,
    pub env: &'a BTreeMap<String, String>,
}

impl GoLister for CallerGo<'_> {
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        _: &BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>> {
        self.go.list(dir, pattern, self.env)
    }
}

/// Runs `go list -f '{{.Dir}}' <pattern>` in the step dir.
#[derive(Clone, Copy, Debug, Default)]
pub struct GoList;

impl GoLister for GoList {
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        env: &BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>> {
        go_list(dir, pattern, env, |_| {})
    }
}

/// [`GoList`] for a caller that has to change the command before it starts.
#[derive(Clone, Copy, Debug)]
pub struct PreparedGoList(pub fn(&mut Command));

impl GoLister for PreparedGoList {
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        env: &BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>> {
        go_list(dir, pattern, env, self.0)
    }
}

fn go_list(
    dir: &Path,
    pattern: &str,
    env: &BTreeMap<String, String>,
    prepare: fn(&mut Command),
) -> io::Result<Vec<PathBuf>> {
    let missing = || io::Error::new(io::ErrorKind::NotFound, "go was not found in your PATH");
    // A caller that sent no PATH is listed with this process's own, as its jobs would be.
    let program = match env.get("PATH") {
        Some(path) => find_go(path).ok_or_else(missing)?,
        None => PathBuf::from("go"),
    };
    let mut command = Command::new(program);
    command
        .args(["list", "-f", "{{.Dir}}", pattern])
        .current_dir(dir)
        .stdin(Stdio::null());
    for name in ["HOME", "PATH"] {
        if let Some(value) = env.get(name) {
            command.env(name, value);
        }
    }
    prepare(&mut command);
    let output = command.output().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound && !env.contains_key("PATH") {
            missing()
        } else {
            error
        }
    })?;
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

/// Relative entries are skipped: they would resolve inside the repository being listed.
fn find_go(path: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|entry| entry.is_absolute())
        .map(|entry| entry.join("go"))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
        })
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
                .list(&dir, pattern.trim(), &BTreeMap::new())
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
