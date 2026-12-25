//! The versioned install: one folder per version under the library folder, and the links that
//! choose between them.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use airspace_proto::ExitCode;
use serde::{Deserialize, Serialize};

use crate::Failure;

pub const FORMAT: u32 = 1;
pub const MANIFEST_FILE: &str = "MANIFEST.json";
const DEFAULT_UNIT: &str = "airspace.service";

pub struct Layout {
    pub lib: PathBuf,
    pub bin: PathBuf,
    pub units: PathBuf,
    /// The daemon's service unit.
    pub unit: String,
    pub machine_toml: PathBuf,
}

// No command switches a version yet.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Current,
    Previous,
    Aspc,
    Airspaced,
}

// No command switches a version yet.
#[allow(dead_code)]
#[derive(Debug)]
pub struct Version {
    pub name: String,
    pub dir: PathBuf,
    pub manifest: Manifest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub commit: String,
    pub version: String,
    /// Path inside the version folder to its SHA-256.
    pub files: BTreeMap<String, String>,
    pub restart_safe: bool,
    pub state_epoch: u32,
    pub shim_proto: u32,
    pub inputs_format: u32,
}

pub fn damaged(message: impl Into<String>) -> Failure {
    Failure::new(ExitCode::DeclInvalid, message)
}

pub fn io_failure(what: &Path, error: &io::Error) -> Failure {
    Failure::new(ExitCode::Internal, format!("{}: {error}", what.display()))
}

impl Layout {
    pub fn from_env(get: impl Fn(&str) -> Option<OsString>) -> Self {
        let set = |name: &str| {
            get(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = set("HOME").unwrap_or_default();
        Self {
            lib: set("AIRSPACE_LIB_DIR").unwrap_or_else(|| home.join(".local/lib/airspace")),
            bin: set("PREFIX")
                .unwrap_or_else(|| home.join(".local"))
                .join("bin"),
            units: set("SYSTEMD_USER_DIR").unwrap_or_else(|| home.join(".config/systemd/user")),
            unit: get("AIRSPACE_UNIT")
                .and_then(|unit| unit.into_string().ok())
                .filter(|unit| !unit.is_empty())
                .unwrap_or_else(|| DEFAULT_UNIT.to_owned()),
            machine_toml: crate::local::config_path(&get),
        }
    }

    pub fn holder_unit(&self) -> String {
        let stem = self.unit.strip_suffix(".service").unwrap_or(&self.unit);
        format!("{stem}-jobs.service")
    }

    // No command switches a version yet.
    #[allow(dead_code)]
    pub fn current(&self) -> Result<Option<Version>, Failure> {
        self.linked(Link::Current)
    }

    // No command switches a version yet.
    #[allow(dead_code)]
    pub fn previous(&self) -> Result<Option<Version>, Failure> {
        self.linked(Link::Previous)
    }

    fn link_path(&self, link: Link) -> PathBuf {
        match link {
            Link::Current => self.lib.join("current"),
            Link::Previous => self.lib.join("previous"),
            Link::Aspc => self.bin.join("aspc"),
            Link::Airspaced => self.bin.join("airspaced"),
        }
    }

    fn linked(&self, link: Link) -> Result<Option<Version>, Failure> {
        let path = self.link_path(link);
        let target = match fs::read_link(&path) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_failure(&path, &error)),
        };
        let name = target
            .to_str()
            .filter(|name| plain_name(name))
            .ok_or_else(|| damaged(format!("{} does not name a version", path.display())))?;
        self.version(name).map(Some)
    }

    pub fn version(&self, name: &str) -> Result<Version, Failure> {
        let dir = self.lib.join(name);
        Ok(Version {
            manifest: read_manifest(&dir)?,
            name: name.to_owned(),
            dir,
        })
    }

    /// Replaces a link by rename, so an interrupted call leaves the old one. `to` is a version
    /// name for `Current` and `Previous`, and the link target for the binaries.
    // No command switches a version yet.
    #[allow(dead_code)]
    pub fn point(&self, link: Link, to: &str) -> Result<(), Failure> {
        if matches!(link, Link::Current | Link::Previous)
            && !(plain_name(to) && self.lib.join(to).join(MANIFEST_FILE).is_file())
        {
            return Err(Failure::usage(format!("{to} is not an imported version")));
        }
        let path = self.link_path(link);
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Failure::usage(format!(
                "{} is not a link path",
                path.display()
            )));
        };
        fs::create_dir_all(parent).map_err(|error| io_failure(parent, &error))?;
        let new = parent.join(format!(".{}.new", name.to_string_lossy()));
        match fs::remove_file(&new) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(io_failure(&new, &error));
            }
            _ => {}
        }
        symlink(to, &new).map_err(|error| io_failure(&new, &error))?;
        fs::rename(&new, &path)
            .and_then(|()| sync_dir(parent))
            .map_err(|error| io_failure(&path, &error))
    }

    /// Saves a plain install, whose binaries are files and not links, as a version that a
    /// rollback can return to. A second call for the same daemon binary keeps the first copy.
    pub fn capture_legacy(&self) -> Result<Option<Version>, Failure> {
        let daemon = self.bin.join("airspaced");
        if !plain_file(&daemon) {
            return Ok(None);
        }
        let name = format!("legacy-{}", &sha256(&daemon)?[..8]);
        let dir = self.lib.join(&name);
        if dir.join(MANIFEST_FILE).exists() {
            return self.version(&name).map(Some);
        }
        let staging = self
            .lib
            .join(format!(".capture-{name}-{}", std::process::id()));
        let saved = self
            .stage_legacy(&staging)
            .and_then(|()| publish(&staging, &dir).map_err(|error| io_failure(&dir, &error)));
        if let Err(failure) = saved {
            // The staging folder is ours and holds nothing a user made.
            let _ = fs::remove_dir_all(&staging);
            return Err(failure);
        }
        self.version(&name).map(Some)
    }

    fn stage_legacy(&self, staging: &Path) -> Result<(), Failure> {
        let mut wanted = Vec::new();
        for binary in ["aspc", "airspaced"] {
            let source = self.bin.join(binary);
            if plain_file(&source) {
                wanted.push((source, format!("bin/{binary}"), 0o755));
            }
        }
        let unit = self.units.join(&self.unit);
        if let Ok(source) = unit.canonicalize() {
            wanted.push((source.clone(), format!("units/{DEFAULT_UNIT}"), 0o644));
            wanted.push((source, format!("saved/{}", self.unit), 0o600));
        }
        for (source, name) in self.drop_ins()? {
            wanted.push((source, format!("saved/{}.d/{name}", self.unit), 0o600));
        }
        if let Ok(source) = self.machine_toml.canonicalize() {
            wanted.push((source, "saved/machine.toml".to_owned(), 0o600));
        }

        let mut files = BTreeMap::new();
        for (source, name, mode) in wanted {
            let target = staging.join(&name);
            let parent = target.parent().unwrap_or(staging);
            fs::create_dir_all(parent)
                .and_then(|()| copy_file(&source, &target, mode))
                .and_then(|()| sync_dir(parent))
                .map_err(|error| io_failure(&source, &error))?;
            files.insert(name, sha256(&target)?);
        }
        let manifest = Manifest {
            format: FORMAT,
            commit: String::new(),
            version: "legacy".to_owned(),
            files,
            restart_safe: false,
            state_epoch: 1,
            shim_proto: 0,
            inputs_format: 0,
        };
        let path = staging.join(MANIFEST_FILE);
        let text =
            serde_json::to_vec(&manifest).map_err(|error| io_failure(&path, &error.into()))?;
        File::create(&path)
            .and_then(|mut file| {
                file.write_all(&text)?;
                file.sync_all()
            })
            .and_then(|()| sync_dir(staging))
            .map_err(|error| io_failure(&path, &error))
    }

    /// The unit's `.conf` drop-ins that resolve inside the unit folder.
    fn drop_ins(&self) -> Result<Vec<(PathBuf, String)>, Failure> {
        let folder = self.units.join(format!("{}.d", self.unit));
        if folder.symlink_metadata().is_err() {
            return Ok(Vec::new());
        }
        let root = self
            .units
            .canonicalize()
            .map_err(|error| io_failure(&self.units, &error))?;
        let inside = |path: &Path| {
            let real = path
                .canonicalize()
                .ok()
                .filter(|real| real.starts_with(&root));
            if real.is_none() {
                eprintln!(
                    "aspc: not saved, it leads out of the unit folder: {}",
                    path.display()
                );
            }
            real
        };
        let mut found = Vec::new();
        if inside(&folder).is_none() {
            return Ok(found);
        }
        for entry in fs::read_dir(&folder).map_err(|error| io_failure(&folder, &error))? {
            let entry = entry.map_err(|error| io_failure(&folder, &error))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if Path::new(&name).extension().is_none_or(|ext| ext != "conf") {
                continue;
            }
            if let Some(real) = inside(&entry.path())
                && real.is_file()
            {
                found.push((real, name));
            }
        }
        Ok(found)
    }
}

fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains('/')
}

fn plain_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
}

fn open_no_follow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Users check a bundle with `sha256sum`, so the system's tool computes the sum.
pub fn sha256(path: &Path) -> Result<String, Failure> {
    let file = open_no_follow(path).map_err(|error| io_failure(path, &error))?;
    let output = Command::new("sha256sum")
        .stdin(file)
        .stderr(Stdio::null())
        .output()
        .map_err(|error| io_failure(Path::new("sha256sum"), &error))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let sum = text.split_whitespace().next().unwrap_or_default();
    if !output.status.success() || sum.len() != 64 || !sum.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Failure::new(
            ExitCode::Internal,
            format!("sha256sum failed for {}", path.display()),
        ));
    }
    Ok(sum.to_owned())
}

pub fn read_manifest(dir: &Path) -> Result<Manifest, Failure> {
    let path = dir.join(MANIFEST_FILE);
    if !plain_file(&path) {
        return Err(damaged(format!("{} is not a regular file", path.display())));
    }
    let bytes = fs::read(&path).map_err(|error| io_failure(&path, &error))?;
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|error| damaged(format!("{}: {error}", path.display())))?;
    if manifest.format != FORMAT {
        return Err(damaged(format!(
            "{}: format {} is not supported",
            path.display(),
            manifest.format
        )));
    }
    Ok(manifest)
}

/// Copies to a new file, sets its mode whatever the umask is, and syncs it.
pub fn copy_file(from: &Path, to: &Path, mode: u32) -> io::Result<()> {
    let mut source = open_no_follow(from)?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(to)?;
    io::copy(&mut source, &mut target)?;
    target.set_permissions(fs::Permissions::from_mode(mode))?;
    target.sync_all()
}

pub fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Renames a finished folder to its version name. Uninstalling removes files only, so the
/// name may still hold empty folders.
pub fn publish(staging: &Path, target: &Path) -> io::Result<()> {
    if target.is_dir() && !target.join(MANIFEST_FILE).exists() {
        remove_empty_tree(target)?;
    }
    fs::rename(staging, target)?;
    target.parent().map_or(Ok(()), sync_dir)
}

fn remove_empty_tree(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_tree(&entry.path())?;
        }
    }
    fs::remove_dir(dir)
}
