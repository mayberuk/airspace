use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use airspace_decl::{CallerGo, GoList, GoLister, REPO_FILE, StepDecl, expand_units, load_repo};
use tempfile::TempDir;

#[derive(Default)]
struct FakeGo {
    packages: Vec<PathBuf>,
    fail: bool,
    calls: RefCell<Vec<(PathBuf, String)>>,
}

impl GoLister for FakeGo {
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        _env: &std::collections::BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>> {
        self.calls
            .borrow_mut()
            .push((dir.to_path_buf(), pattern.to_owned()));
        if self.fail {
            return Err(io::Error::other("go: no packages"));
        }
        Ok(self.packages.clone())
    }
}

fn repo(files: &[&str], units: &str, dir: Option<&str>) -> (TempDir, StepDecl) {
    let root = tempfile::tempdir().unwrap();
    for file in files {
        let path = root.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
    let dir_line = dir
        .map(|dir| format!("dir = \"{dir}\"\n"))
        .unwrap_or_default();
    let text =
        format!("version = 1\n\n[steps.unit]\nrun = \"t {{units}}\"\n{dir_line}units = {units}\n");
    fs::write(root.path().join(REPO_FILE), text).unwrap();
    let decl = load_repo(root.path()).unwrap().unwrap();
    let step = decl.steps["unit"].clone();
    (root, step)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|&item| item.to_owned()).collect()
}

#[test]
fn single_star_stays_within_one_directory() {
    let (root, step) = repo(
        &["src/a.ts", "src/b.ts", "src/sub/c.ts", "src/a.js", "top.ts"],
        r#"["src/*.ts"]"#,
        None,
    );
    let units = expand_units(&step, root.path(), &FakeGo::default()).unwrap();
    assert_eq!(units, strings(&["src/a.ts", "src/b.ts"]));
}

#[test]
fn double_star_crosses_directories() {
    let (root, step) = repo(
        &[
            "scripts/x.test.ts",
            "scripts/deep/er/y.test.ts",
            "scripts/z.ts",
            "other/w.test.ts",
        ],
        r#"["scripts/**/*.test.ts"]"#,
        None,
    );
    let units = expand_units(&step, root.path(), &FakeGo::default()).unwrap();
    assert_eq!(
        units,
        strings(&["scripts/deep/er/y.test.ts", "scripts/x.test.ts"])
    );
}

#[test]
fn alternation_matches_each_branch() {
    let (root, step) = repo(
        &["a.spec.ts", "b.test.ts", "c.unit.ts"],
        r#"["*.{test,spec}.ts"]"#,
        None,
    );
    let units = expand_units(&step, root.path(), &FakeGo::default()).unwrap();
    assert_eq!(units, strings(&["a.spec.ts", "b.test.ts"]));
}

#[test]
fn vendor_and_build_directories_are_skipped() {
    let (root, step) = repo(
        &[
            "lib/ok.test.js",
            "node_modules/dep/x.test.js",
            "lib/node_modules/y.test.js",
            "target/debug/z.test.js",
            ".git/hooks/h.test.js",
        ],
        r#"["**/*.test.js"]"#,
        None,
    );
    let units = expand_units(&step, root.path(), &FakeGo::default()).unwrap();
    assert_eq!(units, strings(&["lib/ok.test.js"]));
}

#[test]
fn directories_are_not_units() {
    let (root, step) = repo(&["pkg.test/inner.txt", "file.test"], r#"["*.test"]"#, None);
    let units = expand_units(&step, root.path(), &FakeGo::default()).unwrap();
    assert_eq!(units, strings(&["file.test"]));
}

#[test]
fn globs_are_relative_to_the_step_dir() {
    let (root, step) = repo(
        &["web/src/a.test.ts", "src/root.test.ts"],
        r#"["src/*.test.ts", "./src/*.test.ts"]"#,
        Some("web"),
    );
    let units = expand_units(&step, root.path(), &FakeGo::default()).unwrap();
    assert_eq!(units, strings(&["src/a.test.ts"]));
}

#[test]
fn globs_and_go_packages_merge_sorted_and_deduplicated() {
    let (root, step) = repo(
        &["scripts/b.test.ts", "scripts/a.test.ts"],
        r#"["scripts/*.test.ts", "scripts/a.*", "go:./plugins/..."]"#,
        None,
    );
    let go = FakeGo {
        packages: vec![
            root.path().join("plugins/zeta"),
            root.path().join("plugins/alpha/beta"),
            root.path().join("plugins/zeta"),
        ],
        ..FakeGo::default()
    };
    let units = expand_units(&step, root.path(), &go).unwrap();
    assert_eq!(
        units,
        strings(&[
            "./plugins/alpha/beta",
            "./plugins/zeta",
            "scripts/a.test.ts",
            "scripts/b.test.ts",
        ])
    );
    assert_eq!(
        go.calls.borrow().as_slice(),
        &[(root.path().to_path_buf(), "./plugins/...".to_owned())]
    );
}

#[test]
fn go_packages_are_relative_to_the_step_dir() {
    let (root, step) = repo(&[], r#"["go:./..."]"#, Some("svc"));
    fs::create_dir_all(root.path().join("svc")).unwrap();
    let go = FakeGo {
        packages: vec![root.path().join("svc"), root.path().join("svc/api")],
        ..FakeGo::default()
    };
    let units = expand_units(&step, root.path(), &go).unwrap();
    assert_eq!(units, strings(&[".", "./api"]));
    assert_eq!(go.calls.borrow()[0].0, root.path().join("svc"));
}

#[test]
fn go_packages_under_the_resolved_path_are_accepted() {
    let real = tempfile::tempdir().unwrap();
    let link_parent = tempfile::tempdir().unwrap();
    let link = link_parent.path().join("repo");
    std::os::unix::fs::symlink(real.path(), &link).unwrap();
    fs::write(
        real.path().join(REPO_FILE),
        "version = 1\n[steps.unit]\nrun = \"t\"\nunits = [\"go:./...\"]\n",
    )
    .unwrap();
    let step = load_repo(&link).unwrap().unwrap().steps["unit"].clone();
    let go = FakeGo {
        packages: vec![real.path().canonicalize().unwrap().join("pkg")],
        ..FakeGo::default()
    };
    assert_eq!(
        expand_units(&step, &link, &go).unwrap(),
        strings(&["./pkg"])
    );
}

#[test]
fn go_package_outside_the_step_dir_is_an_error() {
    let (root, step) = repo(&[], r#"["go:example.com/other/..."]"#, None);
    let go = FakeGo {
        packages: vec![PathBuf::from("/elsewhere/pkg")],
        ..FakeGo::default()
    };
    let error = expand_units(&step, root.path(), &go).unwrap_err();
    assert_eq!(error.key, "steps.unit.units");
    assert_eq!(error.line, Some(5));
    assert_eq!(error.file, root.path().join(REPO_FILE));
}

#[test]
fn go_list_failure_names_the_units_key() {
    let (root, step) = repo(&[], r#"["go:./..."]"#, None);
    let go = FakeGo {
        fail: true,
        ..FakeGo::default()
    };
    let error = expand_units(&step, root.path(), &go).unwrap_err();
    assert_eq!(error.key, "steps.unit.units");
    assert_eq!(error.line, Some(5));
    assert!(error.message.contains("no packages"), "{error}");
}

#[test]
fn step_without_units_expands_to_nothing() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join(REPO_FILE),
        "version = 1\n[steps.unit]\nrun = \"t\"\n",
    )
    .unwrap();
    let step = load_repo(root.path()).unwrap().unwrap().steps["unit"].clone();
    let go = FakeGo::default();
    assert_eq!(
        expand_units(&step, root.path(), &go).unwrap(),
        Vec::<String>::new()
    );
    assert!(go.calls.borrow().is_empty());
}

#[test]
fn missing_step_dir_is_an_error() {
    let (root, step) = repo(&[], r#"["*.ts"]"#, Some("absent"));
    let error = expand_units(&step, root.path(), &FakeGo::default()).unwrap_err();
    assert_eq!(error.key, "steps.unit.dir");
}

/// A stand-in `go` that reports what it was run with, one line.
fn fake_go(path: &Path, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$HOME\" \"$PATH\" \"$*\"\n",
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn caller(path: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("HOME".to_owned(), "/caller/home".to_owned()),
        ("PATH".to_owned(), path.to_owned()),
    ])
}

#[test]
fn go_runs_from_the_callers_path_with_the_callers_home() {
    let root = tempfile::tempdir().unwrap();
    let at = |name: &str| root.path().join(name);
    fake_go(&at("plain/go"), 0o644);
    fs::create_dir_all(at("folder/go")).unwrap();
    fake_go(&at("real/go"), 0o755);
    let path = ["plain", "folder", "real"]
        .map(|name| at(name).display().to_string())
        .join(":");

    let listed = GoList.list(root.path(), "./...", &caller(&path)).unwrap();

    let line = format!("/caller/home|{path}|list -f {{{{.Dir}}}} ./...");
    assert_eq!(listed, [PathBuf::from(line)]);
}

#[test]
fn a_go_outside_the_callers_path_is_not_run() {
    let (root, step) = repo(&[], r#"["go:./..."]"#, None);
    // Relative to the step's folder, where a relative PATH entry would resolve.
    fake_go(&root.path().join("tools/go"), 0o755);
    fake_go(&root.path().join("go"), 0o755);
    fake_go(&root.path().join("plain/go"), 0o644);
    let plain = root.path().join("plain").display().to_string();
    for path in [String::new(), format!("tools::.:{plain}")] {
        let env = caller(&path);
        let go = CallerGo {
            go: &GoList,
            env: &env,
        };
        let error = expand_units(&step, root.path(), &go).unwrap_err();
        assert_eq!(error.key, "steps.unit.units", "{path}");
        assert_eq!(error.message, "go was not found in your PATH", "{path}");
    }
}
