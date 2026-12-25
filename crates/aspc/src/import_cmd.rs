//! `aspc import`: verify a bundle and copy it into the versioned layout. Nothing that is active
//! changes.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use airspace_proto::ExitCode;

use crate::client::{self, Connect};
use crate::layout::{
    Layout, MANIFEST_FILE, Manifest, copy_file, damaged, io_failure, publish, read_manifest,
    sha256, sync_dir,
};
use crate::output::print_out;
use crate::{Ctx, Done, Failure, env_var};

const HOLDER_FILE: &str = "units/airspace-jobs.service";
/// Every file of a bundle, with the mode it is installed with.
const FILES: [(&str, u32); 6] = [
    ("bin/aspc", 0o755),
    ("bin/airspaced", 0o755),
    ("units/airspace.service", 0o644),
    (HOLDER_FILE, 0o644),
    ("install.sh", 0o755),
    ("uninstall.sh", 0o755),
];
const FOLDERS: [&str; 2] = ["bin", "units"];

pub fn import(ctx: &Ctx, dir: &Path) -> Done {
    let bundle = ctx
        .cwd
        .join(dir)
        .canonicalize()
        .map_err(|error| Failure::usage(format!("bundle {}: {error}", dir.display())))?;
    let layout = Layout::from_env(env_var);
    let manifest = check_bundle(&bundle)?;
    let installed = install_version(&layout, &bundle, &manifest)?;
    if let Some(legacy) = layout.capture_legacy()? {
        eprintln!("aspc: the plain install is saved as {}", legacy.name);
    }
    note_holder(&layout, &installed)?;
    write_pointer(ctx, &layout)?;
    if ctx.json {
        ctx.print_json(&serde_json::json!({ "name": manifest.commit, "dir": installed }))?;
    } else {
        print_out(&manifest.commit)?;
    }
    Ok(ExitCode::Success)
}

fn check_bundle(bundle: &Path) -> Result<Manifest, Failure> {
    let manifest = read_manifest(bundle)?;
    let hash = manifest
        .commit
        .strip_suffix("-dirty")
        .unwrap_or(&manifest.commit);
    if hash.len() != 40 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(damaged("the manifest does not name a full commit"));
    }
    let listed: BTreeSet<&str> = manifest.files.keys().map(String::as_str).collect();
    let required: BTreeSet<&str> = FILES.iter().map(|&(name, _)| name).collect();
    if let Some(name) = required.difference(&listed).next() {
        return Err(damaged(format!("the manifest does not list {name}")));
    }
    if let Some(name) = listed.difference(&required).next() {
        return Err(damaged(format!(
            "the manifest lists an unknown file: {name}"
        )));
    }
    check_entries(bundle, bundle)?;
    check_sums(bundle, &manifest)?;
    Ok(manifest)
}

/// Refuses links and anything a bundle does not hold.
fn check_entries(root: &Path, dir: &Path) -> Result<(), Failure> {
    for entry in fs::read_dir(dir).map_err(|error| io_failure(dir, &error))? {
        let path = entry.map_err(|error| io_failure(dir, &error))?.path();
        let kind = path
            .symlink_metadata()
            .map_err(|error| io_failure(&path, &error))?
            .file_type();
        let name = path.strip_prefix(root).ok().and_then(Path::to_str);
        if kind.is_symlink() {
            return Err(damaged(format!("{} is a link", path.display())));
        }
        if kind.is_dir() && name.is_some_and(|name| FOLDERS.contains(&name)) {
            check_entries(root, &path)?;
        } else if !(kind.is_file()
            && name.is_some_and(|name| {
                name == MANIFEST_FILE || FILES.iter().any(|&(file, _)| file == name)
            }))
        {
            return Err(damaged(format!(
                "{} does not belong in a bundle",
                path.display()
            )));
        }
    }
    Ok(())
}

fn check_sums(dir: &Path, manifest: &Manifest) -> Result<(), Failure> {
    for (name, expected) in &manifest.files {
        let path = dir.join(name);
        if !path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file())
        {
            return Err(damaged(format!(
                "{} is missing or not a file",
                path.display()
            )));
        }
        if sha256(&path)? != *expected {
            return Err(damaged(format!(
                "{} does not match its checksum",
                path.display()
            )));
        }
    }
    Ok(())
}

fn install_version(
    layout: &Layout,
    bundle: &Path,
    manifest: &Manifest,
) -> Result<PathBuf, Failure> {
    let target = layout.lib.join(&manifest.commit);
    let created = !target.join(MANIFEST_FILE).exists();
    if created {
        fs::create_dir_all(&layout.lib).map_err(|error| io_failure(&layout.lib, &error))?;
        let staging = layout.lib.join(format!(
            ".import-{}-{}",
            manifest.commit,
            std::process::id()
        ));
        if let Err(error) = stage(bundle, &staging).and_then(|()| publish(&staging, &target)) {
            // The staging folder is ours and holds only copies.
            let _ = fs::remove_dir_all(&staging);
            return Err(io_failure(&target, &error));
        }
    }
    if read_manifest(&target)? != *manifest {
        return Err(damaged(format!(
            "{} already holds a different build of this commit",
            target.display()
        )));
    }
    if let Err(failure) = check_sums(&target, manifest) {
        // A folder from an earlier import may be the running one, so only a new one goes.
        if created {
            let _ = fs::remove_dir_all(&target);
        }
        return Err(failure);
    }
    Ok(target)
}

fn stage(bundle: &Path, staging: &Path) -> io::Result<()> {
    let folders: Vec<PathBuf> = std::iter::once(staging.to_path_buf())
        .chain(FOLDERS.iter().map(|name| staging.join(name)))
        .collect();
    for folder in &folders {
        fs::create_dir(folder)?;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o755))?;
    }
    for (name, mode) in FILES.into_iter().chain([(MANIFEST_FILE, 0o644)]) {
        copy_file(&bundle.join(name), &staging.join(name), mode)?;
    }
    folders.iter().rev().try_for_each(|folder| sync_dir(folder))
}

fn note_holder(layout: &Layout, version: &Path) -> Result<(), Failure> {
    let installed = layout.units.join(layout.holder_unit());
    let Ok(held) = fs::read(&installed) else {
        return Ok(());
    };
    let bundled = version.join(HOLDER_FILE);
    if fs::read(&bundled).map_err(|error| io_failure(&bundled, &error))? != held {
        eprintln!(
            "aspc: {} differs from this version's file; the installed one is kept, \
             since a change would take effect only at the next boot",
            installed.display()
        );
    }
    Ok(())
}

/// Records where the running daemon keeps its state, when that is not the default, so that a
/// later client finds the same folder.
fn write_pointer(ctx: &Ctx, layout: &Layout) -> Result<(), Failure> {
    let set = |name| {
        env_var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = set("HOME");
    let under_home = |tail: &str| home.as_ref().map(|home| home.join(tail));
    let Some(config) = set("XDG_CONFIG_HOME").or_else(|| under_home(".config")) else {
        return Ok(());
    };
    let pointer = config.join("airspace/state-dir");
    if pointer.symlink_metadata().is_ok() {
        return Ok(());
    }
    let folder = match client::connect(&ctx.socket) {
        Ok(Connect::Absent) => return Ok(()),
        Ok(Connect::Ready(conn)) => conn
            .server
            .state_dir
            .map(PathBuf::from)
            .or_else(|| folder_from_systemd(&layout.unit)),
        // A daemon too old for the handshake is still running and still has a folder.
        Err(_) => folder_from_systemd(&layout.unit),
    };
    let default = set("XDG_STATE_HOME")
        .or_else(|| under_home(".local/state"))
        .map(|state| state.join("airspace"));
    let Some(folder) = folder.filter(|folder| Some(folder) != default.as_ref()) else {
        return Ok(());
    };
    let Some(line) = folder
        .to_str()
        .filter(|line| folder.is_absolute() && !line.contains(['\n', '\r', '\0']))
    else {
        eprintln!("aspc: the daemon's state folder is not a path that can be recorded");
        return Ok(());
    };
    create_once(&pointer, &format!("{line}\n")).map_err(|error| io_failure(&pointer, &error))
}

/// Writes a whole file or none, and never replaces one.
fn create_once(path: &Path, text: &str) -> io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let new = parent.join(format!(".state-dir-{}", std::process::id()));
    let linked = fs::File::create(&new)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| match fs::hard_link(&new, path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        });
    let removed = fs::remove_file(&new);
    linked.and(removed).and_then(|()| sync_dir(parent))
}

/// `AIRSPACE_STATE_DIR` as the daemon's unit, or else the user manager, sets it. The output also
/// holds other variables, which can be secrets, so none of it is ever printed.
fn folder_from_systemd(unit: &str) -> Option<PathBuf> {
    for target in [Some(unit), None] {
        let output = Command::new("systemctl")
            .args(["--user", "show", "-p", "Environment"])
            .args(target)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(output) = output.as_ref().map_err(drop).and_then(|output| {
            if output.status.success() {
                Ok(output)
            } else {
                Err(())
            }
        }) else {
            eprintln!(
                "aspc: systemctl could not be asked for the daemon's state folder; \
                 no pointer file was written"
            );
            return None;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let found = text
            .lines()
            .filter_map(|line| line.strip_prefix("Environment="))
            .flat_map(words)
            .find_map(|word| {
                word.strip_prefix("AIRSPACE_STATE_DIR=")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            });
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Splits systemd's quoting of a list: `"…"` or `$'…'` around a word, `\` before a character.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.extend(chars.next()),
            '$' if quote.is_none() && chars.peek() == Some(&'\'') => {
                chars.next();
                quote = Some('\'');
            }
            '"' | '\'' if quote.is_none() => quote = Some(c),
            _ if quote == Some(c) => quote = None,
            ' ' if quote.is_none() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}
