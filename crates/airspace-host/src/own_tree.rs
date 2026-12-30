//! Folders with a btrfs tree of their own.

use std::fs::File;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use rustix::fs::Mode;
use rustix::ioctl::{Opcode, Setter};
use rustix::thread::UnshareFlags;

/// `BTRFS_SUPER_MAGIC`, from `linux/magic.h`.
const BTRFS: u64 = 0x9123_683e;
/// `BTRFS_IOC_SUBVOL_CREATE`, from `linux/btrfs.h`.
const SUBVOL_CREATE: Opcode = 0x5000_940e;
const NAME_MAX: usize = 255;

/// `struct btrfs_ioctl_vol_args`.
#[repr(C)]
struct VolArgs {
    fd: i64,
    name: [u8; 4088],
}

/// Makes `dir` a new btrfs subvolume with mode 0700. Returns false, with nothing made, where that
/// cannot be done, such as on another file system.
///
/// Jobs that write to folders of one btrfs tree wait for each other's locks on it. `rmdir` removes
/// a subvolume like any other folder.
pub fn create_own_tree(dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return false;
    };
    let Ok(parent) = File::open(parent) else {
        return false;
    };
    let on_btrfs = rustix::fs::fstatfs(&parent)
        .is_ok_and(|found| u64::try_from(found.f_type).is_ok_and(|kind| kind == BTRFS));
    let name = name.as_bytes();
    if !on_btrfs || name.len() > NAME_MAX {
        return false;
    }
    let mut args = VolArgs {
        fd: 0,
        name: [0; 4088],
    };
    args.name[..name.len()].copy_from_slice(name);
    // The request takes no mode, only the umask, which all threads of a process share. A thread
    // with a umask of its own leaves theirs alone.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("own-tree".into())
            .spawn_scoped(scope, || create_private(&parent, args))
            .is_ok_and(|thread| thread.join().unwrap_or(false))
    })
}

#[allow(unsafe_code)]
fn create_private(parent: &File, args: VolArgs) -> bool {
    // SAFETY: only `UnshareFlags::FILES` can take descriptors away from a thread.
    if unsafe { rustix::thread::unshare_unsafe(UnshareFlags::FS) }.is_err() {
        return false;
    }
    rustix::process::umask(Mode::from_raw_mode(0o077));
    // SAFETY: the kernel defines this request for `VolArgs`, and only reads it.
    unsafe { rustix::ioctl::ioctl(parent, Setter::<SUBVOL_CREATE, VolArgs>::new(args)) }.is_ok()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt as _;

    use super::*;

    #[test]
    fn a_folder_on_btrfs_gets_a_private_tree_that_rmdir_removes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("own");
        if !create_own_tree(&dir) {
            assert!(!dir.exists());
            return;
        }
        let made = fs::metadata(&dir).unwrap();
        assert_ne!(made.dev(), fs::metadata(root.path()).unwrap().dev());
        assert_eq!(made.mode() & 0o7777, 0o700);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/b/file"), "x").unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn the_umask_of_the_process_stays() {
        let root = tempfile::tempdir().unwrap();
        let mode = |name: &str| {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::metadata(dir).unwrap().mode()
        };
        let before = mode("before");
        create_own_tree(&root.path().join("own"));
        assert_eq!(mode("after"), before);
    }

    #[test]
    fn a_folder_that_exists_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("taken");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("file"), "x").unwrap();
        assert!(!create_own_tree(&dir));
        assert_eq!(fs::read(dir.join("file")).unwrap(), b"x");
    }

    #[test]
    fn another_file_system_makes_nothing() {
        let root = tempfile::tempdir_in("/dev/shm").unwrap();
        let dir = root.path().join("own");
        assert!(!create_own_tree(&dir));
        assert!(!dir.exists());
    }
}
