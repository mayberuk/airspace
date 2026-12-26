use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::process::ExitStatusExt as _;
use std::process::Command;

use airspace_host::{ProtectedError, ProtectedFile, Slot, protected_memory};
use rustix::fs::FlockOperation::{self, LockExclusive, LockShared};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

const CHILD: &str = "AIRSPACE_PROTECTED_CHILD";
const MAX_SLOT: usize = 64 * 1024;
const MAX_SLOTS: u32 = 1024;
const MAX_PAYLOAD: usize = 2 * 1024 * 1024 - 64;

// The layout of format 1, written out so that a silent change to it fails here.
const FORMAT_AT: usize = 8;
const COMMIT_AT: usize = 24;
const PAYLOAD_AT: usize = 64;
const SLOT_HEADER: usize = 16;
const STATE_WRITING: u32 = 1;
const STATE_COMPLETE: u32 = 2;

fn first_slot(payload: usize) -> usize {
    (PAYLOAD_AT + payload).next_multiple_of(64)
}

/// Locked memory is counted for the whole account, so the test that holds the most runs while no
/// other test of this file holds secret memory. A file lock also covers separate processes.
fn budget(operation: FlockOperation) -> File {
    let file = File::open(std::env::current_exe().unwrap()).unwrap();
    rustix::fs::flock(&file, operation).unwrap();
    file
}

#[allow(unsafe_code)]
fn memfd_secret() -> io::Result<OwnedFd> {
    // SAFETY: the call takes only a flag word.
    let fd = unsafe { libc::syscall(libc::SYS_memfd_secret, libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor the kernel has just made for this caller.
    Ok(unsafe { OwnedFd::from_raw_fd(i32::try_from(fd).unwrap()) })
}

/// Asked of the kernel directly, so that a fault in the crate cannot skip its own tests.
fn skipped() -> bool {
    match memfd_secret() {
        Ok(_) => false,
        Err(err) => {
            eprintln!("skipped: the kernel gives no secret memory: {err}");
            true
        }
    }
}

#[allow(unsafe_code)]
fn with_map<T>(fd: impl AsFd, f: impl FnOnce(&mut [u8]) -> T) -> T {
    let len = usize::try_from(rustix::fs::fstat(&fd).unwrap().st_size).unwrap();
    // SAFETY: a new shared mapping of the whole file, used only within this call.
    unsafe {
        let base = mmap(
            std::ptr::null_mut(),
            len,
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::SHARED,
            fd,
            0,
        )
        .unwrap();
        let result = f(std::slice::from_raw_parts_mut(base.cast(), len));
        munmap(base, len).unwrap();
        result
    }
}

fn poke(fd: impl AsFd, at: usize, value: u32) {
    with_map(fd, |bytes| {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    });
}

fn copy_of(file: &ProtectedFile) -> ProtectedFile {
    ProtectedFile::from_fd(file.as_fd().try_clone_to_owned().unwrap()).unwrap()
}

fn mapped(inode: u64) -> bool {
    let inode = inode.to_string();
    fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .any(|line| line.split_whitespace().nth(4) == Some(inode.as_str()))
}

fn complete(slot: Slot) -> Vec<u8> {
    match slot {
        Slot::Complete(bytes) => bytes.to_vec(),
        other => panic!("not a complete slot: {other:?}"),
    }
}

#[test]
fn a_payload_is_read_back_from_the_same_file() {
    if skipped() {
        return;
    }
    let _budget = budget(LockShared);
    protected_memory().unwrap();
    for payload in [&b""[..], b"launch inputs", &vec![7; 70_000]] {
        let file = ProtectedFile::create(payload, 2).unwrap();
        let again = copy_of(&file);
        assert_eq!(again.payload().unwrap().to_vec(), payload);
        assert_eq!(again.inode().unwrap(), file.inode().unwrap());
        assert_eq!(
            file.inode().unwrap(),
            rustix::fs::fstat(file.as_fd()).unwrap().st_ino
        );
    }
}

#[test]
fn a_slot_goes_from_empty_to_complete_and_back() {
    if skipped() {
        return;
    }
    let _budget = budget(LockShared);
    let file = ProtectedFile::create(b"p", 3).unwrap();
    for slot in 0..3 {
        assert!(matches!(file.read_slot(slot).unwrap(), Slot::Empty));
    }
    file.write_slot(1, b"a longer first value").unwrap();
    assert_eq!(
        complete(copy_of(&file).read_slot(1).unwrap()),
        b"a longer first value"
    );
    file.write_slot(1, b"second").unwrap();
    assert_eq!(complete(file.read_slot(1).unwrap()), b"second");
    let data = first_slot(1) + (SLOT_HEADER + MAX_SLOT) + SLOT_HEADER;
    with_map(file.as_fd(), |bytes| {
        assert_eq!(&bytes[data..data + 6], b"second");
        assert!(
            bytes[data + 6..data + MAX_SLOT].iter().all(|&b| b == 0),
            "the end of the first value is still there"
        );
    });
    assert!(matches!(file.read_slot(0).unwrap(), Slot::Empty));
    assert!(matches!(file.read_slot(2).unwrap(), Slot::Empty));

    file.clear_slot(1).unwrap();
    assert!(matches!(file.read_slot(1).unwrap(), Slot::Empty));
    with_map(file.as_fd(), |bytes| {
        assert!(bytes[data..data + MAX_SLOT].iter().all(|&b| b == 0));
    });
    assert_eq!(file.payload().unwrap().to_vec(), b"p");
}

#[test]
fn a_partly_written_slot_reads_as_incomplete_and_can_be_written_again() {
    if skipped() {
        return;
    }
    let _budget = budget(LockShared);
    let state = first_slot(1);
    let file = ProtectedFile::create(b"p", 1).unwrap();
    file.write_slot(0, b"whole").unwrap();
    with_map(file.as_fd(), |bytes| {
        assert_eq!(bytes[state..state + 4], STATE_COMPLETE.to_le_bytes());
    });
    let too_long = u32::try_from(MAX_SLOT + 1).unwrap();
    for (state_word, length) in [(STATE_WRITING, 5), (99, 5), (STATE_COMPLETE, too_long)] {
        poke(file.as_fd(), state, state_word);
        poke(file.as_fd(), state + 4, length);
        assert!(
            matches!(file.read_slot(0).unwrap(), Slot::Incomplete),
            "state {state_word} length {length}"
        );
    }
    // Data that no length covers is left behind by a writer that died.
    poke(file.as_fd(), state, STATE_WRITING);
    poke(file.as_fd(), state + 4, 0);
    file.write_slot(0, b"ab").unwrap();
    assert_eq!(complete(file.read_slot(0).unwrap()), b"ab");
    with_map(file.as_fd(), |bytes| {
        let data = state + SLOT_HEADER;
        assert!(bytes[data + 2..data + MAX_SLOT].iter().all(|&b| b == 0));
    });
}

#[test]
fn sizes_and_slot_numbers_are_held_to_their_limits() {
    if skipped() {
        return;
    }
    let _budget = budget(LockShared);
    assert!(matches!(
        ProtectedFile::create(&vec![1; MAX_PAYLOAD + 1], 0),
        Err(ProtectedError::PayloadTooLarge(size)) if size == MAX_PAYLOAD + 1
    ));
    assert!(matches!(
        ProtectedFile::create(b"p", MAX_SLOTS + 1),
        Err(ProtectedError::TooManySlots(count)) if count == MAX_SLOTS + 1
    ));

    let largest = vec![3; MAX_PAYLOAD];
    let file = ProtectedFile::create(&largest, MAX_SLOTS).unwrap();
    let full = vec![5; MAX_SLOT];
    file.write_slot(MAX_SLOTS - 1, &full).unwrap();
    assert_eq!(complete(file.read_slot(MAX_SLOTS - 1).unwrap()), full);
    assert_eq!(copy_of(&file).payload().unwrap().to_vec(), largest);

    file.write_slot(0, b"kept").unwrap();
    assert!(matches!(
        file.write_slot(0, &vec![5; MAX_SLOT + 1]),
        Err(ProtectedError::SlotTooLarge(size)) if size == MAX_SLOT + 1
    ));
    assert_eq!(complete(file.read_slot(0).unwrap()), b"kept");

    for (slots, beyond) in [(0, 0), (2, 2), (2, u32::MAX)] {
        let file = ProtectedFile::create(b"p", slots).unwrap();
        let refused = |result: Result<(), ProtectedError>| {
            assert!(
                matches!(result, Err(ProtectedError::NoSuchSlot(n)) if n == beyond),
                "slot {beyond} of {slots}: {result:?}"
            );
        };
        refused(file.write_slot(beyond, b"x"));
        refused(file.clear_slot(beyond));
        refused(file.read_slot(beyond).map(|_| ()));
        assert_eq!(file.payload().unwrap().to_vec(), b"p");
    }
}

fn refusal(fd: OwnedFd) -> String {
    match ProtectedFile::from_fd(fd) {
        Err(ProtectedError::NotProtected(why)) => why.to_owned(),
        other => panic!("accepted or refused for another reason: {:?}", other.err()),
    }
}

#[test]
fn a_file_that_is_not_a_whole_protected_file_is_refused() {
    if skipped() {
        return;
    }
    let _budget = budget(LockShared);
    let good = || ProtectedFile::create(b"payload", 1).unwrap();
    let dup = |file: &ProtectedFile| file.as_fd().try_clone_to_owned().unwrap();

    for (at, value, why) in [
        (0, 0, "wrong magic"),
        (FORMAT_AT, 2, "unknown format"),
        (COMMIT_AT, 0, "never finished"),
        (12, 9, "size does not match its header"),
        (12, u32::MAX, "header is out of range"),
        (16, u32::MAX, "header is out of range"),
    ] {
        let file = good();
        poke(file.as_fd(), at, value);
        assert_eq!(refusal(dup(&file)), why, "offset {at} set to {value}");
    }

    let bytes = with_map(good().as_fd(), |bytes| bytes.to_vec());
    let truncated = memfd_secret().unwrap();
    rustix::fs::ftruncate(&truncated, 4096).unwrap();
    with_map(&truncated, |to| to.copy_from_slice(&bytes[..4096]));
    assert_eq!(refusal(truncated), "size does not match its header");

    assert_eq!(refusal(memfd_secret().unwrap()), "too short for a header");

    let ordinary = rustix::fs::memfd_create("ordinary", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    rustix::fs::ftruncate(&ordinary, bytes.len() as u64).unwrap();
    with_map(&ordinary, |to| to.copy_from_slice(&bytes));
    assert_eq!(refusal(ordinary), "not secret memory");
}

#[test]
fn no_mapping_outlives_a_call() {
    if skipped() {
        return;
    }
    let _budget = budget(LockShared);
    let file = ProtectedFile::create(b"payload", 2).unwrap();
    let inode = file.inode().unwrap();
    assert!(!mapped(inode), "after create");
    with_map(file.as_fd(), |_| {
        assert!(mapped(inode), "the check is blind");
    });
    let _payload = file.payload().unwrap();
    assert!(!mapped(inode), "after payload");
    file.write_slot(0, b"x").unwrap();
    assert!(!mapped(inode), "after write_slot");
    let _slot = file.read_slot(0).unwrap();
    assert!(!mapped(inode), "after read_slot");
    file.clear_slot(0).unwrap();
    assert!(!mapped(inode), "after clear_slot");
    let again = copy_of(&file);
    assert!(!mapped(inode), "after from_fd");
    poke(file.as_fd(), 0, 0);
    assert!(ProtectedFile::from_fd(again.as_fd().try_clone_to_owned().unwrap()).is_err());
    assert!(!mapped(inode), "after a refused from_fd");
}

/// Runs this test binary again, on `test` alone, under a locked-memory limit of `kib`.
fn under_memlock_limit(test: &str, kib: u32) {
    if rustix::process::getuid().is_root() {
        eprintln!("skipped: root is not held to the locked-memory limit");
        return;
    }
    let mut shell = Command::new("/bin/sh");
    shell
        .args(["-c", r#"ulimit -l "$1" && shift && exec "$@""#, "sh"])
        .arg(kib.to_string())
        .arg(std::env::current_exe().unwrap());
    run_child(shell, test);
}

/// `command` runs this test binary; it is told to run `test` alone, as the child.
fn run_child(mut command: Command, test: &str) {
    let output = command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && printed.contains("child ran"),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Whether the kernel has a page of secret memory for one more file.
#[allow(unsafe_code)]
fn gets_a_page() -> bool {
    let len = rustix::param::page_size();
    let (_read, write) = rustix::pipe::pipe().unwrap();
    let fd = memfd_secret().unwrap();
    rustix::fs::ftruncate(&fd, len as u64).unwrap();
    // SAFETY: a new mapping, read only by the kernel, which reports a page it cannot have.
    unsafe {
        let base = mmap(
            std::ptr::null_mut(),
            len,
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::SHARED,
            &fd,
            0,
        )
        .unwrap();
        let had = libc::write(write.as_raw_fd(), base, 1) == 1;
        munmap(base, len).unwrap();
        had
    }
}

/// The pages the file has been given, which looking does not add to.
#[allow(unsafe_code)]
fn pages_held(fd: impl AsFd) -> usize {
    with_map(fd, |bytes| {
        let mut pages = vec![0_u8; bytes.len().div_ceil(rustix::param::page_size())];
        // SAFETY: the range is one mapping and the vector has a byte for each of its pages.
        let asked =
            unsafe { libc::mincore(bytes.as_mut_ptr().cast(), bytes.len(), pages.as_mut_ptr()) };
        assert_eq!(asked, 0, "{}", io::Error::last_os_error());
        pages.iter().filter(|&&page| page & 1 == 1).count()
    })
}

#[test]
fn a_write_over_the_locked_memory_limit_is_refused_and_leaves_the_slot_as_it_was() {
    const NAME: &str =
        "a_write_over_the_locked_memory_limit_is_refused_and_leaves_the_slot_as_it_was";
    if skipped() {
        return;
    }
    if std::env::var_os(CHILD).is_none() {
        if rustix::process::getuid().is_root() {
            eprintln!("skipped: root is not held to the locked-memory limit");
            return;
        }
        let _budget = budget(LockExclusive);
        run_child(Command::new(std::env::current_exe().unwrap()), NAME);
        return;
    }
    let file = ProtectedFile::create(&vec![9; MAX_PAYLOAD], 8).unwrap();
    for slot in 1..5 {
        assert!(matches!(file.read_slot(slot).unwrap(), Slot::Empty));
    }
    file.write_slot(0, b"old").unwrap();
    // Each read costs the page of its slot's header, not the 64 KiB a slot can hold.
    let payload_pages = (PAYLOAD_AT + MAX_PAYLOAD).div_ceil(rustix::param::page_size());
    assert_eq!(pages_held(file.as_fd()), payload_pages + 5);

    // A limit under what this file alone holds refuses every new page, whatever else the account
    // holds, and is still wide enough to map a slot.
    let usual = getrlimit(Resource::Memlock);
    let under = Rlimit {
        current: Some(1024 * 1024),
        ..usual
    };
    setrlimit(Resource::Memlock, under).unwrap();
    if gets_a_page() {
        eprintln!("skipped: the kernel charges locked memory only while it is mapped");
        println!("child ran");
        return;
    }
    let refused = file.write_slot(0, &vec![1; MAX_SLOT]);
    let second = ProtectedFile::create(b"p", 0);
    setrlimit(Resource::Memlock, usual).unwrap();
    assert!(
        matches!(refused, Err(ProtectedError::NoLockedMemory)),
        "{refused:?}"
    );
    assert!(
        matches!(second, Err(ProtectedError::NoLockedMemory)),
        "{:?}",
        second.err()
    );
    assert_eq!(complete(file.read_slot(0).unwrap()), b"old");
    assert_eq!(file.payload().unwrap().to_vec(), vec![9; MAX_PAYLOAD]);
    println!("child ran");
}

#[test]
fn no_locked_memory_is_said_so() {
    if skipped() {
        return;
    }
    if std::env::var_os(CHILD).is_none() {
        let _budget = budget(LockShared);
        under_memlock_limit("no_locked_memory_is_said_so", 0);
        return;
    }
    for error in [
        protected_memory().unwrap_err(),
        ProtectedFile::create(b"p", 1).err().unwrap(),
    ] {
        assert!(matches!(error, ProtectedError::NoLockedMemory), "{error:?}");
        assert!(error.to_string().contains("no locked memory"), "{error}");
    }
    println!("child ran");
}

/// Writes over the slot of the file on stdin from a buffer whose second page cannot be read.
#[allow(unsafe_code)]
fn die_while_writing() {
    let fd = io::stdin().as_fd().try_clone_to_owned().unwrap();
    let file = ProtectedFile::from_fd(fd).unwrap();
    let page = rustix::param::page_size();
    // SAFETY: a new anonymous mapping; the copy out of its unreadable page ends this process.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0), 0);
        let base = libc::mmap(
            std::ptr::null_mut(),
            2 * page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(base, libc::MAP_FAILED);
        assert_eq!(
            libc::mprotect(base.byte_add(page), page, libc::PROT_NONE),
            0
        );
        let bytes = std::slice::from_raw_parts(base.cast::<u8>(), 2 * page);
        let written = file.write_slot(0, bytes);
        println!("the write returned: {written:?}");
    }
}

#[test]
fn a_writer_that_dies_part_of_the_way_leaves_the_slot_incomplete() {
    if skipped() {
        return;
    }
    if std::env::var_os(CHILD).is_some() {
        die_while_writing();
        return;
    }
    let _budget = budget(LockShared);
    let file = ProtectedFile::create(b"p", 1).unwrap();
    file.write_slot(0, b"old").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "a_writer_that_dies_part_of_the_way_leaves_the_slot_incomplete",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .stdin(file.as_fd().try_clone_to_owned().unwrap())
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGSEGV),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(matches!(file.read_slot(0).unwrap(), Slot::Incomplete));
}

/// Makes `memfd_secret` fail with `errno` for the calling thread, which keeps the filter for the
/// rest of its life.
#[allow(unsafe_code)]
fn refuse_memfd_secret(errno: i32) {
    let statement = |code: u32, jt, jf, k| libc::sock_filter {
        code: u16::try_from(code).unwrap(),
        jt,
        jf,
        k,
    };
    let number = u32::try_from(libc::SYS_memfd_secret).unwrap();
    let mut filter = [
        // The system call's number is the first word of the data a filter sees.
        statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
        statement(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 0, 1, number),
        statement(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | u32::try_from(errno).unwrap(),
        ),
        statement(libc::BPF_RET | libc::BPF_K, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: 4,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the program and the filter it points at outlive both calls, which copy them.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        assert_eq!(
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program
            ),
            0
        );
    }
}

#[test]
fn missing_or_refused_secret_memory_is_said_so_and_nothing_else_is_used() {
    for (errno, words) in [
        (libc::ENOSYS, "not supported"),
        (libc::EPERM, "not allowed"),
        (libc::EACCES, "not allowed"),
    ] {
        std::thread::spawn(move || {
            refuse_memfd_secret(errno);
            assert_eq!(memfd_secret().unwrap_err().raw_os_error(), Some(errno));
            for error in [
                protected_memory().unwrap_err(),
                ProtectedFile::create(b"p", 1).err().unwrap(),
            ] {
                let right = match errno {
                    libc::ENOSYS => matches!(error, ProtectedError::NotSupported),
                    _ => matches!(error, ProtectedError::NotAllowed),
                };
                assert!(right, "errno {errno}: {error:?}");
                assert!(error.to_string().contains(words), "{error}");
            }
        })
        .join()
        .unwrap();
    }
}
