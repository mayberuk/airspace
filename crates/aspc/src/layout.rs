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
const DEFAULT_HOLDER: &str = "airspace-jobs.service";
const HOLDER_FILE: &str = "units/airspace-jobs.service";
const DAEMON_FILE: &str = "bin/airspaced";
const LEGACY: &str = "legacy-";
/// Rewritten each time the version is replaced, so its sums say nothing about the import.
const SAVED: &str = "saved/";

pub struct Layout {
    pub lib: PathBuf,
    pub bin: PathBuf,
    pub units: PathBuf,
    /// The daemon's service unit.
    pub unit: String,
    pub machine_toml: PathBuf,
    pub fence_dir: PathBuf,
    pub home: PathBuf,
    /// Where a daemon keeps its state when nothing names another folder.
    pub default_state: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Current,
    Previous,
    Aspc,
    Airspaced,
}

#[derive(Clone, Debug)]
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
            fence_dir: set("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("airspace/upgrade.d"),
            default_state: set("XDG_STATE_HOME")
                .unwrap_or_else(|| home.join(".local/state"))
                .join("airspace"),
            home,
        }
    }

    pub fn holder_unit(&self) -> String {
        let stem = self.unit.strip_suffix(".service").unwrap_or(&self.unit);
        format!("{stem}-jobs.service")
    }

    pub fn current(&self) -> Result<Option<Version>, Failure> {
        self.linked(Link::Current)
    }

    /// The version the unit starts: a plain install that replaced the links counts before them.
    pub fn installed(&self) -> Result<Option<Version>, Failure> {
        match self.capture_legacy()? {
            None => self.current(),
            legacy => Ok(legacy),
        }
    }

    /// The version imported last. Only an import sets the time of the manifest, while the folder's
    /// own time changes with `saved/`.
    pub fn newest_import(&self) -> Result<Option<Version>, Failure> {
        let entries = match fs::read_dir(&self.lib) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_failure(&self.lib, &error)),
        };
        let newest = entries
            .filter_map(|entry| {
                let entry = entry
                    .ok()
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))?;
                let name = entry.file_name().into_string().ok()?;
                let manifest = entry.path().join(MANIFEST_FILE).symlink_metadata().ok()?;
                (plain_name(&name) && !name.starts_with(LEGACY))
                    .then_some((manifest.modified().ok()?, name))
            })
            .max();
        newest.map(|(_, name)| self.version(&name)).transpose()
    }

    /// An imported version by its folder name.
    pub fn imported(&self, name: &str) -> Result<Version, Failure> {
        if !(plain_name(name) && self.lib.join(name).join(MANIFEST_FILE).is_file()) {
            return Err(Failure::usage(format!("{name} is not an imported version")));
        }
        self.version(name)
    }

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
    pub fn point(&self, link: Link, to: &str) -> Result<(), Failure> {
        if matches!(link, Link::Current | Link::Previous) {
            self.imported(to)?;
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

    /// Points every link at `version`, with `previous` as the way back.
    pub fn activate(&self, version: &str, previous: Option<&str>) -> Result<(), Failure> {
        if let Some(name) = previous {
            self.point(Link::Previous, name)?;
        } else {
            let path = self.link_path(Link::Previous);
            match fs::remove_file(&path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(io_failure(&path, &error));
                }
                _ => {}
            }
        }
        self.point(Link::Current, version)?;
        for (link, name) in [(Link::Aspc, "aspc"), (Link::Airspaced, "airspaced")] {
            let target = self.link_path(Link::Current).join("bin").join(name);
            if fs::read_link(self.link_path(link)).ok().as_ref() != Some(&target) {
                self.point(link, &target.to_string_lossy())?;
            }
        }
        Ok(())
    }

    /// Installs the service unit of `version`, and its holder unit only where none is installed:
    /// running jobs live in that one, so its file is never replaced.
    pub fn install_units(&self, version: &Version) -> Result<(), Failure> {
        self.write_unit(&version.dir.join("units").join(DEFAULT_UNIT), &self.unit)?;
        let holder = self.holder_unit();
        if version.has_holder() && self.units.join(&holder).symlink_metadata().is_err() {
            self.write_unit(&version.dir.join(HOLDER_FILE), &holder)?;
        }
        Ok(())
    }

    /// Installs the service unit that was active when `version` was last replaced.
    pub fn restore_unit(&self, version: &Version) -> Result<(), Failure> {
        let saved = version.dir.join(SAVED).join(&self.unit);
        self.write_unit(&saved, &self.unit)
    }

    pub fn has_daemon_files(&self, version: &Version) -> bool {
        let daemon = self.bin.join("airspaced").canonicalize();
        let expected = version.dir.join(DAEMON_FILE).canonicalize();
        if !matches!((daemon, expected), (Ok(daemon), Ok(expected)) if daemon == expected) {
            return false;
        }
        let unit = fs::read_to_string(self.units.join(&self.unit));
        let source = version.dir.join("units").join(DEFAULT_UNIT);
        matches!((unit, self.render_unit(&source)), (Ok(unit), Ok(expected)) if unit == expected)
    }

    fn render_unit(&self, from: &Path) -> Result<String, Failure> {
        fs::read_to_string(from)
            .map(|text| text.replace(DEFAULT_HOLDER, &self.holder_unit()))
            .map_err(|error| io_failure(from, &error))
    }

    fn write_unit(&self, from: &Path, name: &str) -> Result<(), Failure> {
        let text = self.render_unit(from)?;
        let path = self.units.join(name);
        fs::create_dir_all(&self.units)
            .and_then(|()| replace_file(&path, text.as_bytes(), 0o644))
            .map_err(|error| io_failure(&path, &error))
    }

    /// Copies the active unit, drop-ins and machine settings into `version`.
    pub fn save_active(&self, version: &Version) -> Result<(), Failure> {
        let saved = version.dir.join(SAVED);
        let drop_ins = saved.join(format!("{}.d", self.unit));
        let mut wanted = vec![(self.units.join(&self.unit), saved.join(&self.unit))];
        if self.machine_toml.exists() {
            wanted.push((self.machine_toml.clone(), saved.join("machine.toml")));
        }
        for (source, name) in self.drop_ins()? {
            wanted.push((source, drop_ins.join(name)));
        }
        fs::create_dir_all(&drop_ins).map_err(|error| io_failure(&drop_ins, &error))?;
        for (source, target) in &wanted {
            fs::read(source)
                .and_then(|bytes| replace_file(target, &bytes, 0o600))
                .map_err(|error| io_failure(source, &error))?;
        }
        for stale in conf_files(&drop_ins) {
            if !wanted.iter().any(|(_, target)| *target == stale) {
                fs::remove_file(&stale).map_err(|error| io_failure(&stale, &error))?;
            }
        }
        Ok(())
    }

    /// The text of the installed service unit followed by its drop-ins, in systemd's order.
    pub fn active_unit_text(&self) -> String {
        unit_text(&self.units, &self.unit)
    }

    /// The same of the unit that was captured or saved with `version`.
    pub fn saved_unit_text(&self, version: &Version) -> String {
        unit_text(&version.dir.join(SAVED), &self.unit)
    }

    /// Saves a plain install, whose binaries are files and not links, as a version that a
    /// rollback can return to. A second call for the same daemon binary keeps the first copy.
    pub fn capture_legacy(&self) -> Result<Option<Version>, Failure> {
        let daemon = self.bin.join("airspaced");
        if !plain_file(&daemon) {
            return Ok(None);
        }
        let name = format!("{LEGACY}{}", &sha256(&daemon)?[..8]);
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
                // `eprintln` would end a switch half-way once the terminal is gone.
                let _ = writeln!(
                    io::stderr(),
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

impl Version {
    /// Captured from an install made before versions existed: it reports no commit and no state
    /// folder, and it cannot be blocked.
    pub fn is_legacy(&self) -> bool {
        self.name.starts_with(LEGACY)
    }

    /// Checks every file of an import against its manifest once more.
    pub fn verify(&self) -> Result<(), Failure> {
        let unit = format!("units/{DEFAULT_UNIT}");
        for needed in [DAEMON_FILE, &unit] {
            if !self.manifest.files.contains_key(needed) {
                return Err(damaged(format!("{} has no {needed}", self.dir.display())));
            }
        }
        for (name, expected) in &self.manifest.files {
            if name.starts_with(SAVED) {
                continue;
            }
            let path = self.dir.join(name);
            if !plain_file(&path) || sha256(&path)? != *expected {
                return Err(damaged(format!(
                    "{} is missing or does not match its checksum",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub fn has_holder(&self) -> bool {
        self.manifest.files.contains_key(HOLDER_FILE)
    }

    pub fn daemon_sum(&self) -> Option<&str> {
        self.manifest.files.get(DAEMON_FILE).map(String::as_str)
    }
}

fn conf_files(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "conf"))
        .collect();
    files.sort();
    files
}

fn unit_text(folder: &Path, unit: &str) -> String {
    std::iter::once(folder.join(unit))
        .chain(conf_files(&folder.join(format!("{unit}.d"))))
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Writes a whole file or none.
pub fn replace_file(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let new = parent.join(format!(".{}.new", name.to_string_lossy()));
    match fs::remove_file(&new) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&new)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    fs::rename(&new, path)?;
    sync_dir(parent)
}

/// Splits a value the way systemd does in a unit file and in what `systemctl show` prints:
/// quotes, `$'…'` too, around a word and `\` before a character.
pub fn systemd_words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = None::<String>;
    let mut quote = None;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.get_or_insert_default().extend(chars.next()),
            '$' if quote.is_none() && chars.peek() == Some(&'\'') => {}
            '"' | '\'' if quote.is_none() => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            _ if quote == Some(c) => quote = None,
            ' ' | '\t' if quote.is_none() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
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
    sha256_of(file, path)
}

pub fn sha256_of(file: File, path: &Path) -> Result<String, Failure> {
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
