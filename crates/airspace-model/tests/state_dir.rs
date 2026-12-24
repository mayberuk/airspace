use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use airspace_model::resolve_state_dir;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("state-dir-{}-{next}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn resolve(explicit: Option<&str>, vars: &[(&str, &Path)]) -> Result<PathBuf, String> {
    let vars: BTreeMap<&str, OsString> = vars
        .iter()
        .map(|(name, value)| (*name, value.as_os_str().to_owned()))
        .collect();
    resolve_state_dir(explicit.map(PathBuf::from), |name| vars.get(name).cloned())
        .map_err(|error| error.to_string())
}

fn pointer(config: &Path, contents: &[u8]) -> PathBuf {
    let file = config.join("airspace/state-dir");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, contents).unwrap();
    file
}

#[test]
fn each_rung_of_the_rule_wins_over_the_ones_after_it() {
    let dir = Scratch::new();
    let home = dir.path().join("home");
    let xdg_config = dir.path().join("config");
    pointer(&home.join(".config"), b"/from/home-pointer\n");
    pointer(&xdg_config, b"/from/xdg-pointer\n");
    let env = Path::new("/from/env");
    let xdg_state = Path::new("/from/xdg-state");
    let empty = Path::new("");
    let all = [
        ("HOME", home.as_path()),
        ("XDG_CONFIG_HOME", xdg_config.as_path()),
        ("XDG_STATE_HOME", xdg_state),
        ("AIRSPACE_STATE_DIR", env),
    ];
    for (name, explicit, vars, expected) in [
        ("explicit", Some("/from/flag"), &all[..], "/from/flag"),
        ("environment", None, &all[..], "/from/env"),
        (
            "pointer under XDG_CONFIG_HOME",
            None,
            &all[..3],
            "/from/xdg-pointer",
        ),
        (
            "pointer under HOME, with empty variables ignored",
            None,
            &[
                ("HOME", home.as_path()),
                ("XDG_CONFIG_HOME", empty),
                ("XDG_STATE_HOME", xdg_state),
                ("AIRSPACE_STATE_DIR", empty),
            ][..],
            "/from/home-pointer",
        ),
    ] {
        assert_eq!(resolve(explicit, vars), Ok(expected.into()), "{name}");
    }

    let bare = dir.path().join("bare");
    assert_eq!(
        resolve(None, &[("HOME", &bare), ("XDG_STATE_HOME", xdg_state)]),
        Ok("/from/xdg-state/airspace".into())
    );
    assert_eq!(
        resolve(None, &[("HOME", &bare)]),
        Ok(bare.join(".local/state/airspace"))
    );
}

#[test]
fn a_pointer_without_a_final_newline_is_read() {
    let dir = Scratch::new();
    pointer(dir.path(), b"/srv/air space");
    assert_eq!(
        resolve(None, &[("XDG_CONFIG_HOME", dir.path())]),
        Ok("/srv/air space".into())
    );
}

#[test]
fn a_bad_pointer_names_its_file_instead_of_using_the_default() {
    let not_utf8 = OsString::from_vec(b"/srv/\xff\n".to_vec()).into_vec();
    for (name, contents) in [
        ("empty", &b""[..]),
        ("newline only", b"\n"),
        ("relative", b"state/airspace\n"),
        ("home shorthand", b"~/state\n"),
        ("two paths", b"/srv/a\n/srv/b\n"),
        ("trailing blank line", b"/srv/a\n\n"),
        ("carriage return", b"/srv/a\r\n"),
        ("not UTF-8", &not_utf8),
    ] {
        let dir = Scratch::new();
        let file = pointer(dir.path(), contents);
        let error = resolve(None, &[("XDG_CONFIG_HOME", dir.path())]).expect_err(name);
        assert!(
            error.starts_with(&format!("{}: ", file.display())),
            "{name}: {error}"
        );
    }

    let dir = Scratch::new();
    let unreadable = dir.path().join("airspace/state-dir");
    fs::create_dir_all(&unreadable).unwrap();
    let error = resolve(None, &[("XDG_CONFIG_HOME", dir.path())]).expect_err("a directory");
    assert!(
        error.starts_with(&format!("{}: ", unreadable.display())),
        "{error}"
    );
}
