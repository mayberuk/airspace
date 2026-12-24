use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch {
    dir: tempfile::TempDir,
    script: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        // The system temp folder, not the target folder, which lies inside this repository.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("build-script");
        let status = Command::new("rustc")
            .args(["--edition", "2024", "-o"])
            .arg(&script)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("build.rs"))
            .status()
            .unwrap();
        assert!(status.success());
        Self { dir, script }
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", self.dir.path());
        command
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self
            .command("git", cwd)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.dir.path().join(name);
        fs::create_dir(&folder).unwrap();
        folder
    }

    fn repository(&self) -> PathBuf {
        let repo = self.folder("repo");
        self.git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("tracked"), "one").unwrap();
        self.git(&repo, &["add", "tracked"]);
        self.git(&repo, &["commit", "-q", "-m", "first"]);
        repo
    }

    fn build(&self, cwd: &Path) -> Vec<String> {
        run(self.command(&self.script, cwd))
    }
}

fn run(mut script: Command) -> Vec<String> {
    let output = script.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    stdout.lines().map(str::to_owned).collect()
}

fn commit(lines: &[String]) -> &str {
    lines
        .iter()
        .find_map(|line| line.strip_prefix("cargo:rustc-env=AIRSPACE_COMMIT="))
        .unwrap_or_else(|| panic!("no commit in {lines:?}"))
}

fn watched(lines: &[String], cwd: &Path) -> Vec<PathBuf> {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix("cargo:rerun-if-changed="))
        .map(|path| fs::canonicalize(cwd.join(path)).unwrap())
        .collect()
}

#[test]
fn the_commit_is_the_given_one_then_the_checkouts_head_then_unknown() {
    let scratch = Scratch::new();
    let repo = scratch.repository();
    let head = scratch.git(&repo, &["rev-parse", "HEAD"]);

    assert_eq!(commit(&scratch.build(&repo)), head);

    fs::write(repo.join("untracked"), "new").unwrap();
    assert_eq!(commit(&scratch.build(&repo)), head, "untracked file");

    fs::write(repo.join("tracked"), "two").unwrap();
    assert_eq!(commit(&scratch.build(&repo)), format!("{head}-dirty"));

    for (given, expected) in [("release-7", "release-7"), ("", &format!("{head}-dirty"))] {
        let mut script = scratch.command(&scratch.script, &repo);
        script.env("AIRSPACE_BUILD_COMMIT", given);
        let lines = run(script);
        assert_eq!(commit(&lines), expected, "{given:?}");
        assert!(lines.contains(&"cargo:rerun-if-env-changed=AIRSPACE_BUILD_COMMIT".into()));
    }

    let mut without_git = scratch.command(&scratch.script, &repo);
    without_git.env("PATH", scratch.folder("no-programs"));
    assert_eq!(commit(&run(without_git)), "unknown", "git missing");

    let plain = scratch.folder("plain");
    assert_eq!(commit(&scratch.build(&plain)), "unknown", "no repository");
}

#[test]
fn a_worktree_build_reruns_when_its_head_or_branch_moves() {
    let scratch = Scratch::new();
    let repo = scratch.repository();
    scratch.git(&repo, &["worktree", "add", "-q", "-b", "side", "../tree"]);
    let tree = scratch.dir.path().join("tree");
    assert!(tree.join(".git").is_file());

    let git_dir = fs::canonicalize(repo.join(".git")).unwrap();
    assert_eq!(
        watched(&scratch.build(&tree), &tree),
        [
            git_dir.join("worktrees/tree/HEAD"),
            git_dir.join("refs/heads/side")
        ]
    );

    // A missing watched path would rerun the script on every build.
    scratch.git(&repo, &["pack-refs", "--all"]);
    assert_eq!(
        watched(&scratch.build(&tree), &tree),
        [
            git_dir.join("worktrees/tree/HEAD"),
            git_dir.join("refs/heads")
        ]
    );
}
