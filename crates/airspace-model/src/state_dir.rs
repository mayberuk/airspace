use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

#[derive(Debug)]
pub struct StateDirError {
    file: PathBuf,
    detail: String,
}

impl fmt::Display for StateDirError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.file.display(), self.detail)
    }
}

impl std::error::Error for StateDirError {}

/// The state folder, first match wins: `explicit`, `AIRSPACE_STATE_DIR`, the path in
/// `<config home>/airspace/state-dir`, then `<state home>/airspace`.
pub fn resolve_state_dir(
    explicit: Option<PathBuf>,
    get: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, StateDirError> {
    let set = |name: &str| {
        get(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = explicit.or_else(|| set("AIRSPACE_STATE_DIR")) {
        return Ok(dir);
    }
    let home = set("HOME");
    // With neither variable, a relative pointer path would let the working folder choose.
    let config = set("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|home| home.join(".config")));
    if let Some(config) = config
        && let Some(dir) = read_pointer(&config.join("airspace/state-dir"))?
    {
        return Ok(dir);
    }
    Ok(set("XDG_STATE_HOME")
        .unwrap_or_else(|| home.unwrap_or_default().join(".local/state"))
        .join("airspace"))
}

fn read_pointer(file: &Path) -> Result<Option<PathBuf>, StateDirError> {
    let error = |detail: String| StateDirError {
        file: file.to_path_buf(),
        detail,
    };
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(error(cause.to_string())),
    };
    let text = String::from_utf8(bytes).map_err(|_| error("is not UTF-8".into()))?;
    let line = text.strip_suffix('\n').unwrap_or(&text);
    if line.contains(['\n', '\r', '\0']) {
        return Err(error("holds more than one line".into()));
    }
    if !Path::new(line).is_absolute() {
        return Err(error("does not hold an absolute path".into()));
    }
    Ok(Some(line.into()))
}
