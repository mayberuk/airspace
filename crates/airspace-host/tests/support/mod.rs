use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};

/// `path` named through its open folder, because a socket address holds at most 107 bytes and
/// `TMPDIR` can be longer. The name works only while the folder stays open.
pub fn socket_path(path: &Path) -> (File, PathBuf) {
    let folder = File::open(path.parent().unwrap()).unwrap();
    let short = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()))
        .join(path.file_name().unwrap());
    (folder, short)
}
