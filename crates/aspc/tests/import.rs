use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

/// The layout module has no library to be called through, so it is compiled in here.
#[path = "../src/layout.rs"]
#[allow(dead_code)]
mod layout;

mod local {
    use std::ffi::OsString;
    use std::path::PathBuf;

    pub fn config_path(get: impl Fn(&str) -> Option<OsString>) -> PathBuf {
        get("AIRSPACE_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_default()
    }
}

#[derive(Debug)]
pub struct Failure {
    pub code: airspace_proto::ExitCode,
    pub message: String,
}

impl Failure {
    pub fn new(code: airspace_proto::ExitCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(airspace_proto::ExitCode::Usage, message)
    }
}

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const FILES: [(&str, u32); 6] = [
    ("bin/aspc", 0o755),
    ("bin/airspaced", 0o755),
    ("units/airspace.service", 0o644),
    ("units/airspace-jobs.service", 0o644),
    ("install.sh", 0o755),
    ("uninstall.sh", 0o755),
];

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn sha(path: &Path) -> String {
    let output = Command::new("sha256sum")
        .stdin(fs::File::open(path).unwrap())
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()[..64].to_owned()
}

fn manifest(bundle: &Path) -> Value {
    serde_json::from_str(&read(&bundle.join("MANIFEST.json"))).unwrap()
}

fn write_manifest(bundle: &Path, value: &Value) {
    fs::write(bundle.join("MANIFEST.json"), value.to_string()).unwrap();
}

fn make_bundle(dir: &Path, commit: &str) {
    let mut files = serde_json::Map::new();
    for (name, _) in FILES {
        write(&dir.join(name), &format!("new {name}\n"));
        files.insert(name.to_owned(), sha(&dir.join(name)).into());
    }
    write_manifest(
        dir,
        &json!({"format": 1, "commit": commit, "version": "0.1.0", "files": files,
            "restart_safe": true, "state_epoch": 1, "shim_proto": 1, "inputs_format": 1}),
    );
}

struct Env(tempfile::TempDir);

impl Env {
    fn new() -> Self {
        let env = Self(tempfile::tempdir().unwrap());
        make_bundle(&env.bundle(), COMMIT);
        // Logs its arguments, then answers from a file for the unit or for the manager.
        let stub = env.path("stubs/systemctl");
        write(
            &stub,
            &format!(
                "#!/bin/sh\necho \"$*\" >>'{root}/calls'\n\
                 case \"$*\" in *.service) f=unit-env ;; *) f=manager-env ;; esac\n\
                 if [ -e '{root}/'$f ]; then cat '{root}/'$f; else echo Environment=; fi\n",
                root = env.0.path().display()
            ),
        );
        fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
        env
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn bundle(&self) -> PathBuf {
        self.path("bundle")
    }

    fn version(&self) -> PathBuf {
        self.path("lib").join(COMMIT)
    }

    fn pointer(&self) -> PathBuf {
        self.path("xdg-config/airspace/state-dir")
    }

    fn plain_install(&self) {
        write(&self.path("prefix/bin/aspc"), "old aspc\n");
        write(&self.path("prefix/bin/airspaced"), "old airspaced\n");
        write(&self.path("units/airspace.service"), "old unit\n");
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.0.path())
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("stubs").display()),
            )
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("xdg-config"))
            .env("XDG_STATE_HOME", self.path("xdg-state"))
            .env("XDG_RUNTIME_DIR", self.0.path())
            .env("AIRSPACE_STATE_DIR", self.path("client-state"))
            .env("AIRSPACE_SOCKET", self.path("aspc.sock"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("AIRSPACE_LIB_DIR", self.path("lib"))
            .env("PREFIX", self.path("prefix"))
            .env("SYSTEMD_USER_DIR", self.path("units"));
        command
    }

    fn import(&self) -> Output {
        self.command(env!("CARGO_BIN_EXE_aspc"))
            .args(["import", "bundle"])
            .output()
            .unwrap()
    }

    /// Answers one handshake, with `server` as the daemon's `server` object.
    fn daemon(&self, server: Option<Value>) {
        let listener = UnixListener::bind(self.path("aspc.sock")).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut hello = String::new();
            BufReader::new(&stream).read_line(&mut hello).unwrap();
            assert!(hello.contains(r#""type":"hello""#), "{hello}");
            let mut reply = json!({"type": "hello", "proto": 1, "min_proto": 1,
                "submission_tokens": true, "submission_fingerprints": true,
                "server_version": "0.1.0", "pid": 1});
            if let Some(server) = server {
                reply["server"] = server;
            }
            writeln!(stream, "{reply}").unwrap();
        });
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_ok(output: &Output) {
    assert_eq!(output.status.code(), Some(0), "{}", stderr(output));
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        },
    );
    names.sort();
    names
}

#[test]
fn a_good_bundle_becomes_a_version_and_nothing_active_changes() {
    for commit in [COMMIT.to_owned(), format!("{COMMIT}-dirty")] {
        let env = Env::new();
        make_bundle(&env.bundle(), &commit);
        write(&env.path("lib/old/bin/aspc"), "old aspc\n");
        symlink("old", env.path("lib/current")).unwrap();
        fs::create_dir_all(env.path("prefix/bin")).unwrap();
        symlink(
            env.path("lib/current/bin/aspc"),
            env.path("prefix/bin/aspc"),
        )
        .unwrap();
        write(&env.path("units/airspace.service"), "old unit\n");

        let output = env.import();

        assert_ok(&output);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{commit}\n")
        );
        let version = env.path("lib").join(&commit);
        for (name, expected) in FILES {
            assert_eq!(read(&version.join(name)), format!("new {name}\n"));
            assert_eq!(mode(&version.join(name)), expected, "{name}");
        }
        assert_eq!(manifest(&version), manifest(&env.bundle()));
        assert_eq!(
            entries(&env.path("lib")),
            [commit.as_str(), "current", "old"]
        );
        assert_eq!(
            fs::read_link(env.path("lib/current")).unwrap(),
            Path::new("old")
        );
        assert_eq!(read(&env.path("prefix/bin/aspc")), "old aspc\n");
        assert_eq!(entries(&env.path("prefix/bin")), ["aspc"]);
        assert_eq!(entries(&env.path("units")), ["airspace.service"]);
        assert_eq!(read(&env.path("units/airspace.service")), "old unit\n");
    }
}

type Damage = fn(&Path);

fn edit(bundle: &Path, change: impl FnOnce(&mut Value)) {
    let mut value = manifest(bundle);
    change(&mut value);
    write_manifest(bundle, &value);
}
fn link_out(bundle: &Path, name: &str) {
    let outside = bundle.with_file_name("outside");
    fs::rename(bundle.join(name), &outside).unwrap();
    symlink(outside, bundle.join(name)).unwrap();
}
fn damaged_bundles() -> [(&'static str, Damage, &'static str); 16] {
    [
        (
            "format",
            |b| edit(b, |m| m["format"] = json!(2)),
            "format 2 is not supported",
        ),
        (
            "short commit",
            |b| edit(b, |m| m["commit"] = json!(&COMMIT[1..])),
            "full commit",
        ),
        (
            "upper case commit",
            |b| edit(b, |m| m["commit"] = json!(COMMIT.to_uppercase())),
            "full commit",
        ),
        (
            "other suffix",
            |b| edit(b, |m| m["commit"] = json!(format!("{COMMIT}-wip"))),
            "full commit",
        ),
        (
            "checksum",
            |b| write(&b.join("bin/airspaced"), "changed\n"),
            "bin/airspaced does not match its checksum",
        ),
        (
            "linked file",
            |b| link_out(b, "bin/aspc"),
            "bin/aspc is a link",
        ),
        ("linked folder", |b| link_out(b, "units"), "units is a link"),
        (
            "missing file",
            |b| fs::remove_file(b.join("uninstall.sh")).unwrap(),
            "uninstall.sh is missing or not a file",
        ),
        (
            "unlisted file",
            |b| {
                edit(b, |m| {
                    m["files"].as_object_mut().unwrap().remove("install.sh");
                });
            },
            "does not list install.sh",
        ),
        (
            "listed outside",
            |b| edit(b, |m| m["files"]["../outside"] = json!("0".repeat(64))),
            "unknown file: ../outside",
        ),
        (
            "extra file",
            |b| write(&b.join("bin/extra"), "x"),
            "bin/extra does not belong",
        ),
        (
            "extra folder",
            |b| fs::create_dir(b.join("lib")).unwrap(),
            "lib does not belong",
        ),
        (
            "folder for a file",
            |b| {
                fs::remove_file(b.join("install.sh")).unwrap();
                fs::create_dir(b.join("install.sh")).unwrap();
            },
            "install.sh does not belong",
        ),
        (
            "no manifest",
            |b| fs::remove_file(b.join("MANIFEST.json")).unwrap(),
            "MANIFEST.json is not a regular file",
        ),
        (
            "linked manifest",
            |b| link_out(b, "MANIFEST.json"),
            "MANIFEST.json is not a regular file",
        ),
        (
            "garbled manifest",
            |b| write(&b.join("MANIFEST.json"), "{"),
            "MANIFEST.json: EOF",
        ),
    ]
}

#[test]
fn a_damaged_bundle_exits_65_and_leaves_nothing_behind() {
    for (name, damage, expected) in damaged_bundles() {
        let env = Env::new();
        env.plain_install();
        env.daemon(Some(json!({"state_dir": "/srv/state"})));
        damage(&env.bundle());

        let output = env.import();

        assert_eq!(output.status.code(), Some(65), "{name}");
        assert!(
            stderr(&output).contains(expected),
            "{name}: {}",
            stderr(&output)
        );
        assert!(!env.path("lib").exists(), "{name}");
        assert!(!env.pointer().exists(), "{name}");
    }
}

#[test]
fn a_bundle_folder_that_does_not_exist_is_a_usage_error() {
    let env = Env::new();
    fs::remove_dir_all(env.bundle()).unwrap();

    let output = env.import();

    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert!(!env.path("lib").exists());
}

#[test]
fn a_second_import_keeps_the_version_and_refuses_a_different_or_damaged_one() {
    let env = Env::new();
    assert_ok(&env.import());
    let installed = env.version().join("bin/aspc");
    let inode = fs::metadata(&installed).unwrap().ino();

    assert_ok(&env.import());
    assert_eq!(fs::metadata(&installed).unwrap().ino(), inode);

    write(&env.bundle().join("bin/aspc"), "rebuilt\n");
    let mut value = manifest(&env.bundle());
    value["files"]["bin/aspc"] = sha(&env.bundle().join("bin/aspc")).into();
    write_manifest(&env.bundle(), &value);
    let output = env.import();
    assert_eq!(output.status.code(), Some(65));
    assert!(
        stderr(&output).contains("different build"),
        "{}",
        stderr(&output)
    );
    assert_eq!(read(&installed), "new bin/aspc\n");

    make_bundle(&env.bundle(), COMMIT);
    write(&installed, "rotted\n");
    let output = env.import();
    assert_eq!(output.status.code(), Some(65));
    assert!(
        stderr(&output).contains("does not match"),
        "{}",
        stderr(&output)
    );
    assert_eq!(read(&installed), "rotted\n");
    assert_eq!(entries(&env.path("lib")), [COMMIT]);
}

#[test]
fn an_import_makes_its_version_the_newest_also_when_it_was_there() {
    let env = Env::new();
    let other = "f".repeat(40);
    for commit in [COMMIT, &other, COMMIT, &other] {
        make_bundle(&env.bundle(), commit);
        assert_ok(&env.import());
        let newest = layout_in(env.0.path()).newest_import().unwrap().unwrap();
        assert_eq!(newest.name, commit);
        // File times come from a clock that moves only every few milliseconds.
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn an_import_replaces_the_empty_folders_an_uninstall_leaves() {
    let env = Env::new();
    fs::create_dir_all(env.version().join("saved/airspace.service.d")).unwrap();
    fs::create_dir_all(env.version().join("bin")).unwrap();

    assert_ok(&env.import());

    assert_eq!(read(&env.version().join("bin/aspc")), "new bin/aspc\n");
}

#[test]
fn the_first_import_saves_a_plain_install_once() {
    let env = Env::new();
    env.plain_install();
    let drop_ins = env.path("units/airspace.service.d");
    write(&drop_ins.join("10-state.conf"), "first drop-in\n");
    write(&env.path("units/shared.conf"), "linked inside\n");
    symlink("../shared.conf", drop_ins.join("20-shared.conf")).unwrap();
    write(&env.path("elsewhere.conf"), "linked outside\n");
    symlink(env.path("elsewhere.conf"), drop_ins.join("30-outside.conf")).unwrap();
    write(&drop_ins.join("notes.txt"), "not a drop-in\n");
    write(&env.path("machine.toml"), "# first\n");
    let name = format!("legacy-{}", &sha(&env.path("prefix/bin/airspaced"))[..8]);

    let output = env.import();

    assert_ok(&output);
    assert!(
        stderr(&output).contains("30-outside.conf"),
        "{}",
        stderr(&output)
    );
    let legacy = env.path("lib").join(&name);
    let saved = [
        ("bin/aspc", "old aspc\n"),
        ("bin/airspaced", "old airspaced\n"),
        ("units/airspace.service", "old unit\n"),
        ("saved/airspace.service", "old unit\n"),
        ("saved/airspace.service.d/10-state.conf", "first drop-in\n"),
        ("saved/airspace.service.d/20-shared.conf", "linked inside\n"),
        ("saved/machine.toml", "# first\n"),
    ];
    let listed = manifest(&legacy);
    for (file, text) in saved {
        assert_eq!(read(&legacy.join(file)), text, "{file}");
        assert_eq!(listed["files"][file], sha(&legacy.join(file)), "{file}");
    }
    assert_eq!(listed["files"].as_object().unwrap().len(), saved.len());
    assert_eq!(
        entries(&legacy.join("saved/airspace.service.d")),
        ["10-state.conf", "20-shared.conf"]
    );
    assert_eq!(listed["restart_safe"], false);
    assert_eq!(listed["format"], 1);
    assert_eq!(mode(&legacy.join("bin/airspaced")), 0o755);
    assert_eq!(mode(&legacy.join("saved/machine.toml")), 0o600);
    assert!(
        !env.path("prefix/bin/aspc")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    assert_eq!(entries(&env.path("lib")), [COMMIT, name.as_str()]);

    write(&env.path("machine.toml"), "# second\n");
    assert_ok(&env.import());
    assert_eq!(read(&legacy.join("saved/machine.toml")), "# first\n");
    assert_eq!(entries(&env.path("lib")), [COMMIT, name.as_str()]);
}

#[test]
fn a_drop_in_folder_that_leads_out_of_the_unit_folder_is_not_saved() {
    let env = Env::new();
    env.plain_install();
    write(&env.path("dotfiles/10.conf"), "outside\n");
    symlink(env.path("dotfiles"), env.path("units/airspace.service.d")).unwrap();

    let output = env.import();

    assert_ok(&output);
    assert!(
        stderr(&output).contains("airspace.service.d"),
        "{}",
        stderr(&output)
    );
    let name = format!("legacy-{}", &sha(&env.path("prefix/bin/airspaced"))[..8]);
    assert_eq!(
        entries(&env.path("lib").join(name).join("saved")),
        ["airspace.service"]
    );
}

#[test]
fn an_installed_holder_unit_that_differs_is_reported_and_kept() {
    for (held, noted) in [
        ("new units/airspace-jobs.service\n", false),
        ("older holder\n", true),
    ] {
        let env = Env::new();
        write(&env.path("units/airspace-jobs.service"), held);

        let output = env.import();

        assert_ok(&output);
        assert_eq!(
            stderr(&output).contains("airspace-jobs.service differs"),
            noted,
            "{}",
            stderr(&output)
        );
        assert_eq!(read(&env.path("units/airspace-jobs.service")), held);
    }
}

#[test]
fn the_pointer_file_records_only_a_state_folder_that_is_not_the_default() {
    let env = Env::new();
    env.daemon(Some(json!({"state_dir": "/srv/state"})));
    assert_ok(&env.import());
    assert_eq!(read(&env.pointer()), "/srv/state\n");
    assert_eq!(entries(&env.path("xdg-config/airspace")), ["state-dir"]);
    assert!(!env.path("calls").exists());

    let env = Env::new();
    env.daemon(Some(json!({"state_dir": env.path("xdg-state/airspace")})));
    assert_ok(&env.import());
    assert!(!env.pointer().exists());

    let env = Env::new();
    write(&env.pointer(), "/srv/kept\n");
    env.daemon(Some(json!({"state_dir": "/srv/state"})));
    assert_ok(&env.import());
    assert_eq!(read(&env.pointer()), "/srv/kept\n");

    let env = Env::new();
    write(
        &env.path("unit-env"),
        "Environment=AIRSPACE_STATE_DIR=/srv/unit\n",
    );
    assert_ok(&env.import());
    assert!(!env.pointer().exists(), "no daemon is running");
}

#[test]
fn an_older_daemon_s_folder_comes_from_systemd_and_nothing_else_is_printed() {
    let secret = "hunter2-token";
    let quoted =
        r#"Environment=TOKEN=hunter2-token "AIRSPACE_STATE_DIR=/srv/a b/c\$d\"e'f\\g" P=1"#;
    let plain = "Environment=TOKEN=hunter2-token AIRSPACE_STATE_DIR=/srv/manager\n";
    for (unit, manager, expected) in [
        (Some(quoted), Some(plain), "/srv/a b/c$d\"e'f\\g\n"),
        (None, Some(plain), "/srv/manager\n"),
    ] {
        let env = Env::new();
        if let Some(unit) = unit {
            write(&env.path("unit-env"), unit);
        }
        if let Some(manager) = manager {
            write(&env.path("manager-env"), manager);
        }
        env.daemon(None);

        let output = env.import();

        assert_ok(&output);
        assert_eq!(read(&env.pointer()), expected);
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            stderr(&output)
        );
        assert!(!printed.contains(secret), "{printed}");
        assert!(
            read(&env.path("calls")).starts_with("--user show -p Environment airspace.service\n")
        );
    }
}

#[test]
fn an_import_succeeds_without_systemctl_and_writes_no_pointer() {
    let env = Env::new();
    fs::create_dir(env.path("tools")).unwrap();
    symlink("/usr/bin/sha256sum", env.path("tools/sha256sum")).unwrap();
    env.daemon(None);

    let output = env
        .command(env!("CARGO_BIN_EXE_aspc"))
        .env("PATH", env.path("tools"))
        .args(["import", "bundle"])
        .output()
        .unwrap();

    assert_ok(&output);
    assert!(
        stderr(&output).contains("systemctl could not be asked"),
        "{}",
        stderr(&output)
    );
    assert!(!env.pointer().exists());
    assert!(env.version().join("MANIFEST.json").is_file());
}

/// `bundle.sh` in a scratch repository, with a `cargo` that hands out the built `aspc`.
#[test]
fn a_built_bundle_installs_without_cargo_over_an_existing_install() {
    let env = Env::new();
    let packaging = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging");
    let repo = env.path("repo");
    for name in [
        "bundle.sh",
        "install.sh",
        "uninstall.sh",
        "airspace.service",
        "airspace-jobs.service",
    ] {
        write(
            &repo.join("packaging").join(name),
            &read(&packaging.join(name)),
        );
    }
    let cargo = env.path("builder/cargo");
    write(
        &cargo,
        "#!/bin/sh\nset -e\nmkdir -p \"$CARGO_TARGET_DIR/release\"\n\
         cp \"$BUILT_ASPC\" \"$CARGO_TARGET_DIR/release/aspc\"\n\
         echo daemon >\"$CARGO_TARGET_DIR/release/airspaced\"\n",
    );
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec!["add", "-A"],
        vec!["commit", "--quiet", "-m", "fixture"],
    ] {
        let status = env
            .command("git")
            .current_dir(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let built = env
        .command("bash")
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", env.path("builder").display()),
        )
        .env("CARGO_TARGET_DIR", env.path("target"))
        .env("BUILT_ASPC", env!("CARGO_BIN_EXE_aspc"))
        .args(["repo/packaging/bundle.sh", "out"])
        .output()
        .unwrap();
    assert_ok(&built);
    let commit = manifest(&env.path("out"))["commit"]
        .as_str()
        .unwrap()
        .to_owned();
    env.plain_install();
    // Everything `install.sh` needs, and no `cargo`.
    for tool in ["bash", "dirname", "basename", "readlink", "sha256sum", "rm"] {
        fs::create_dir_all(env.path("tools")).unwrap();
        symlink(
            Path::new("/usr/bin").join(tool),
            env.path("tools").join(tool),
        )
        .unwrap();
    }

    let output = env
        .command("/usr/bin/bash")
        .env("PATH", env.path("tools"))
        .args(["out/install.sh", "--bundle", "out"])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_ok(&output);
    let client = env.path("lib").join(&commit).join("bin/aspc");
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with(&format!(
            "imported {commit}; to switch to it, run: {} upgrade --when-safe\n",
            client.display()
        )),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(read(&env.path("prefix/bin/airspaced")), "old airspaced\n");
    assert_eq!(read(&env.path("units/airspace.service")), "old unit\n");
    assert!(!env.path("lib/current").exists());
}

fn layout_in(root: &Path) -> layout::Layout {
    let lib = root.join("lib");
    layout::Layout::from_env(|name| (name == "AIRSPACE_LIB_DIR").then(|| lib.clone().into()))
}

#[test]
fn the_layout_follows_its_overrides() {
    let defaults = layout::Layout::from_env(|name| (name == "HOME").then(|| "/home/x".into()));
    assert_eq!(defaults.lib, Path::new("/home/x/.local/lib/airspace"));
    assert_eq!(defaults.bin, Path::new("/home/x/.local/bin"));
    assert_eq!(defaults.units, Path::new("/home/x/.config/systemd/user"));
    assert_eq!(defaults.unit, "airspace.service");
    assert_eq!(defaults.holder_unit(), "airspace-jobs.service");

    let set = layout::Layout::from_env(|name| match name {
        "AIRSPACE_LIB_DIR" => Some("/l".into()),
        "PREFIX" => Some("/p".into()),
        "SYSTEMD_USER_DIR" => Some("/u".into()),
        "AIRSPACE_UNIT" => Some("trial.service".into()),
        _ => None,
    });
    assert_eq!(set.lib, Path::new("/l"));
    assert_eq!(set.bin, Path::new("/p/bin"));
    assert_eq!(set.units, Path::new("/u"));
    assert_eq!(set.holder_unit(), "trial-jobs.service");
}

#[test]
fn a_link_moves_whole_or_not_at_all() {
    let root = tempfile::tempdir().unwrap();
    let layout = layout_in(root.path());
    assert!(layout.current().unwrap().is_none());
    assert!(layout.previous().unwrap().is_none());
    for name in ["one", "two"] {
        make_bundle(&layout.lib.join(name), COMMIT);
    }

    layout.point(layout::Link::Current, "one").unwrap();
    layout.point(layout::Link::Previous, "two").unwrap();
    assert_eq!(layout.current().unwrap().unwrap().name, "one");
    assert_eq!(layout.previous().unwrap().unwrap().name, "two");

    // What an interruption between making the new link and renaming it leaves.
    symlink("two", layout.lib.join(".current.new")).unwrap();
    assert_eq!(layout.current().unwrap().unwrap().name, "one");
    layout.point(layout::Link::Current, "two").unwrap();
    let current = layout.current().unwrap().unwrap();
    assert_eq!(current.name, "two");
    assert_eq!(current.dir, layout.lib.join("two"));
    assert_eq!(current.manifest.commit, COMMIT);
    assert_eq!(entries(&layout.lib), ["current", "one", "previous", "two"]);

    for missing in ["three", "../lib/one", ""] {
        let refused = layout.point(layout::Link::Current, missing).unwrap_err();
        assert_eq!(refused.code, airspace_proto::ExitCode::Usage, "{missing}");
        assert_eq!(layout.current().unwrap().unwrap().name, "two");
    }
}
