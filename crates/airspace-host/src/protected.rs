//! Files in secret memory (`memfd_secret`), which never reaches swap. Format 1, little-endian: a
//! 64-byte header (magic, format, slot count, payload length, commit word), the payload, then from
//! the next multiple of 64 the slots (state word, length, 8 spare bytes, 64 KiB of data).
//! A kernel may charge locked memory for a mapping, so none outlives a call and one exists at a
//! time; or per page from first touch until the file closes, with SIGBUS over the limit, so pages
//! are faulted in first by a call that fails instead.

use std::cell::Cell;
use std::fmt;
use std::io;
use std::ops::Deref;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd as _, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering, compiler_fence, fence};
use std::sync::{Mutex, PoisonError};

use rustix::io::Errno;
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};

const MAGIC: [u8; 8] = *b"airspmem";
const FORMAT: u32 = 1;
const COMMITTED: u32 = 1;
const HEADER_LEN: usize = 64;
const FORMAT_AT: usize = 8;
const SLOTS_AT: usize = 12;
const PAYLOAD_LEN_AT: usize = 16;
const COMMIT_AT: usize = 24;

const MAP_LIMIT: usize = 2 * 1024 * 1024;
/// So that the header and payload fit one mapping.
const MAX_PAYLOAD: usize = MAP_LIMIT - HEADER_LEN;
const SLOT_DATA: usize = 64 * 1024;
const SLOT_HEADER: usize = 16;
const SLOT_STRIDE: usize = SLOT_HEADER + SLOT_DATA;
/// Bounds the file, and the locked memory its slots can come to hold, to 64 MiB of slot data.
const MAX_SLOTS: u32 = 1024;

const EMPTY: u32 = 0;
const WRITING: u32 = 1;
const COMPLETE: u32 = 2;

/// `SECRETMEM_MAGIC` of `linux/magic.h`.
const SECRET_FILESYSTEM: i64 = 0x5345_434d;

static MAPPING: Mutex<()> = Mutex::new(());

#[derive(Debug)]
pub enum ProtectedError {
    NotSupported,
    NotAllowed,
    NoLockedMemory,
    PayloadTooLarge(usize),
    SlotTooLarge(usize),
    TooManySlots(u32),
    NoSuchSlot(u32),
    /// Why a descriptor is not a whole file of this format.
    NotProtected(&'static str),
    Io(io::Error),
}

impl fmt::Display for ProtectedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported => f.write_str("secret memory is not supported by this kernel"),
            Self::NotAllowed => f.write_str("secret memory is not allowed here"),
            Self::NoLockedMemory => f.write_str("there is no locked memory for secret memory"),
            Self::PayloadTooLarge(size) => {
                write!(f, "a payload of {size} bytes is over {MAX_PAYLOAD}")
            }
            Self::SlotTooLarge(size) => write!(f, "a slot of {size} bytes is over {SLOT_DATA}"),
            Self::TooManySlots(count) => write!(f, "{count} slots are over {MAX_SLOTS}"),
            Self::NoSuchSlot(slot) => write!(f, "there is no slot {slot}"),
            Self::NotProtected(why) => write!(f, "not a protected file: {why}"),
            Self::Io(err) => write!(f, "secret memory: {err}"),
        }
    }
}

impl std::error::Error for ProtectedError {}

impl From<Errno> for ProtectedError {
    fn from(err: Errno) -> Self {
        Self::Io(err.into())
    }
}

/// Secret bytes copied out of a [`ProtectedFile`], overwritten when dropped.
pub struct Zeroing(Vec<u8>);

impl Deref for Zeroing {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Zeroing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Zeroing({} bytes)", self.0.len())
    }
}

impl Drop for Zeroing {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // SAFETY: a valid, exclusive reference; volatile so the write is not removed.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub enum Slot {
    Empty,
    /// A writer stopped part of the way through.
    Incomplete,
    Complete(Zeroing),
}

/// A payload and numbered slots in secret memory. Writing a slot again replaces it.
#[derive(Debug)]
pub struct ProtectedFile {
    fd: OwnedFd,
    payload_len: usize,
    slots: u32,
}

impl AsFd for ProtectedFile {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl ProtectedFile {
    pub fn create(payload: &[u8], slots: u32) -> Result<Self, ProtectedError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(ProtectedError::PayloadTooLarge(payload.len()));
        }
        if slots > MAX_SLOTS {
            return Err(ProtectedError::TooManySlots(slots));
        }
        let file = Self {
            fd: secret_fd()?,
            payload_len: payload.len(),
            slots,
        };
        // The kernel lets the size be set only once.
        rustix::fs::ftruncate(&file.fd, file_len(payload.len(), slots))?;
        with_mapping(&file.fd, 0, HEADER_LEN + payload.len(), |map| {
            map.reach(HEADER_LEN + payload.len())?;
            map.write(0, &MAGIC);
            map.write(FORMAT_AT, &FORMAT.to_le_bytes());
            map.write(SLOTS_AT, &slots.to_le_bytes());
            map.write(PAYLOAD_LEN_AT, &(payload.len() as u64).to_le_bytes());
            map.write(HEADER_LEN, payload);
            map.word(COMMIT_AT)
                .store(COMMITTED.to_le(), Ordering::Release);
            Ok(())
        })?;
        Ok(file)
    }

    /// Opens a file that [`Self::create`] made, as one returned by systemd's file store.
    pub fn from_fd(fd: OwnedFd) -> Result<Self, ProtectedError> {
        let refuse = ProtectedError::NotProtected;
        // The word's width differs between targets.
        #[allow(clippy::useless_conversion)]
        let filesystem = i64::from(rustix::fs::fstatfs(&fd)?.f_type);
        if filesystem != SECRET_FILESYSTEM {
            return Err(refuse("not secret memory"));
        }
        let size = u64::try_from(rustix::fs::fstat(&fd)?.st_size).unwrap_or_default();
        if size < HEADER_LEN as u64 {
            return Err(refuse("too short for a header"));
        }
        let header = with_mapping(&fd, 0, HEADER_LEN, |map| {
            map.reach(HEADER_LEN)?;
            let committed = u32::from_le(map.word(COMMIT_AT).load(Ordering::Acquire));
            let mut header = [0; HEADER_LEN];
            map.read(0, &mut header);
            Ok((header, committed))
        })?;
        let (header, committed) = header;
        let word = |at: usize| u32::from_le_bytes(std::array::from_fn(|i| header[at + i]));
        if header[..MAGIC.len()] != MAGIC {
            return Err(refuse("wrong magic"));
        }
        if word(FORMAT_AT) != FORMAT {
            return Err(refuse("unknown format"));
        }
        if committed != COMMITTED {
            return Err(refuse("never finished"));
        }
        let slots = word(SLOTS_AT);
        let payload_len = u64::from_le_bytes(std::array::from_fn(|i| header[PAYLOAD_LEN_AT + i]));
        let payload_len = usize::try_from(payload_len)
            .ok()
            .filter(|&len| len <= MAX_PAYLOAD && slots <= MAX_SLOTS)
            .ok_or(refuse("header is out of range"))?;
        if size != file_len(payload_len, slots) {
            return Err(refuse("size does not match its header"));
        }
        Ok(Self {
            fd,
            payload_len,
            slots,
        })
    }

    pub fn payload(&self) -> Result<Zeroing, ProtectedError> {
        let mut payload = Zeroing(vec![0; self.payload_len]);
        with_mapping(&self.fd, 0, HEADER_LEN + self.payload_len, |map| {
            map.reach(HEADER_LEN + self.payload_len)?;
            map.read(HEADER_LEN, &mut payload.0);
            Ok(())
        })?;
        Ok(payload)
    }

    pub fn write_slot(&self, slot: u32, bytes: &[u8]) -> Result<(), ProtectedError> {
        if bytes.len() > SLOT_DATA {
            return Err(ProtectedError::SlotTooLarge(bytes.len()));
        }
        let length = u32::try_from(bytes.len()).unwrap_or_default();
        self.with_slot(slot, |map| {
            let used = map.slot_used()?;
            // Before the first change, so that a refused write leaves the slot as it was.
            map.reach(SLOT_HEADER + used.max(bytes.len()))?;
            map.wipe_slot(used);
            map.write(SLOT_HEADER, bytes);
            map.write(4, &length.to_le_bytes());
            fence(Ordering::Release);
            map.word(0).store(COMPLETE.to_le(), Ordering::Release);
            Ok(())
        })
    }

    pub fn read_slot(&self, slot: u32) -> Result<Slot, ProtectedError> {
        self.with_slot(slot, |map| {
            map.reach(SLOT_HEADER)?;
            Ok(match u32::from_le(map.word(0).load(Ordering::Acquire)) {
                EMPTY => Slot::Empty,
                COMPLETE => match map.slot_length() {
                    Some(length) => {
                        map.reach(SLOT_HEADER + length)?;
                        let mut bytes = Zeroing(vec![0; length]);
                        map.read(SLOT_HEADER, &mut bytes.0);
                        Slot::Complete(bytes)
                    }
                    None => Slot::Incomplete,
                },
                _ => Slot::Incomplete,
            })
        })
    }

    pub fn clear_slot(&self, slot: u32) -> Result<(), ProtectedError> {
        self.with_slot(slot, |map| {
            let used = map.slot_used()?;
            map.reach(SLOT_HEADER + used)?;
            map.wipe_slot(used);
            fence(Ordering::Release);
            map.word(0).store(EMPTY.to_le(), Ordering::Release);
            Ok(())
        })
    }

    pub fn inode(&self) -> Result<u64, ProtectedError> {
        Ok(rustix::fs::fstat(&self.fd)?.st_ino)
    }

    fn with_slot<T>(
        &self,
        slot: u32,
        f: impl FnOnce(&Map) -> Result<T, ProtectedError>,
    ) -> Result<T, ProtectedError> {
        if slot >= self.slots {
            return Err(ProtectedError::NoSuchSlot(slot));
        }
        let at = first_slot(self.payload_len) + slot as usize * SLOT_STRIDE;
        with_mapping(&self.fd, at, SLOT_STRIDE, f)
    }
}

/// Whether secret memory can be created, mapped and used here.
pub fn protected_memory() -> Result<(), ProtectedError> {
    let fd = secret_fd()?;
    let page = rustix::param::page_size();
    rustix::fs::ftruncate(&fd, page as u64)?;
    with_mapping(&fd, 0, page, |map| {
        map.reach(page)?;
        map.write(0, &[1]);
        map.read(0, &mut [0]);
        Ok(())
    })
}

fn first_slot(payload_len: usize) -> usize {
    (HEADER_LEN + payload_len).next_multiple_of(HEADER_LEN)
}

fn file_len(payload_len: usize, slots: u32) -> u64 {
    (first_slot(payload_len) + slots as usize * SLOT_STRIDE) as u64
}

#[allow(unsafe_code)]
fn secret_fd() -> Result<OwnedFd, ProtectedError> {
    // SAFETY: the call takes only a flag word. `rustix` does not wrap it.
    let fd = unsafe { libc::syscall(libc::SYS_memfd_secret, libc::O_CLOEXEC) };
    match i32::try_from(fd) {
        // SAFETY: a descriptor the kernel has just made, which nothing else owns.
        Ok(fd) if fd >= 0 => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
        _ => {
            let err = io::Error::last_os_error();
            Err(match err.raw_os_error() {
                Some(libc::ENOSYS) => ProtectedError::NotSupported,
                Some(libc::EPERM | libc::EACCES) => ProtectedError::NotAllowed,
                _ => ProtectedError::Io(err),
            })
        }
    }
}

/// A range of a file while it is mapped. Every offset is relative to the range's start.
struct Map {
    start: *mut u8,
    len: usize,
    /// The bytes from the start that have been faulted in, and so may be touched.
    ready: Cell<usize>,
}

impl Map {
    #[allow(unsafe_code)]
    fn at(&self, offset: usize, len: usize) -> *mut u8 {
        assert!(
            offset
                .checked_add(len)
                .is_some_and(|end| end <= self.ready.get())
        );
        // SAFETY: the assertion keeps the result inside the mapping.
        unsafe { self.start.add(offset) }
    }

    /// Faults in the first `len` bytes. A private futex wait reports a page that cannot be had as
    /// an error, and only reads its word: a `write` to a pipe would copy secret bytes out.
    #[allow(unsafe_code)]
    fn reach(&self, len: usize) -> Result<(), ProtectedError> {
        assert!(len <= self.len);
        let page = rustix::param::page_size();
        let skew = self.start.addr() % page;
        let first = self.start.wrapping_sub(skew);
        let now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        for offset in (0..skew + len).step_by(page) {
            // SAFETY: an aligned word of a mapped page, which the kernel reads under its own
            // fault handling, and a timeout that lives across the call.
            let waited = unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    first.wrapping_add(offset),
                    libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
                    0_u32,
                    &raw const now,
                )
            };
            if waited < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EFAULT) {
                return Err(ProtectedError::NoLockedMemory);
            }
        }
        self.ready.set(self.ready.get().max(len));
        Ok(())
    }

    #[allow(unsafe_code)]
    fn write(&self, offset: usize, bytes: &[u8]) {
        let to = self.at(offset, bytes.len());
        // SAFETY: `to` is valid for the whole length, and a caller's slice never lies in a
        // mapping, which no caller can name.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len()) };
    }

    #[allow(unsafe_code)]
    fn read(&self, offset: usize, into: &mut [u8]) {
        let from = self.at(offset, into.len());
        // SAFETY: as for `write`.
        unsafe { std::ptr::copy_nonoverlapping(from, into.as_mut_ptr(), into.len()) };
    }

    #[allow(unsafe_code)]
    fn word(&self, offset: usize) -> &AtomicU32 {
        let at = self.at(offset, 4);
        assert!(at.addr().is_multiple_of(4));
        // SAFETY: in bounds and aligned by the assertions, and it cannot outlive the map.
        unsafe { AtomicU32::from_ptr(at.cast()) }
    }

    /// The stored length of a slot, unless it is more than a slot holds.
    fn slot_length(&self) -> Option<usize> {
        let mut length = [0; 4];
        self.read(4, &mut length);
        usize::try_from(u32::from_le_bytes(length))
            .ok()
            .filter(|&length| length <= SLOT_DATA)
    }

    /// How many data bytes of a slot may hold something.
    fn slot_used(&self) -> Result<usize, ProtectedError> {
        self.reach(SLOT_HEADER)?;
        Ok(match u32::from_le(self.word(0).load(Ordering::Acquire)) {
            EMPTY => 0,
            COMPLETE => self.slot_length().unwrap_or(SLOT_DATA),
            _ => SLOT_DATA,
        })
    }

    /// Marks a slot as being written and zeroes what it holds, leaving the mark in place.
    #[allow(unsafe_code)]
    fn wipe_slot(&self, used: usize) {
        self.word(0).store(WRITING.to_le(), Ordering::Relaxed);
        // The mark has to be there before any data changes.
        fence(Ordering::SeqCst);
        let data = self.at(SLOT_HEADER, used);
        // SAFETY: `data` is valid for `used` bytes.
        unsafe { std::ptr::write_bytes(data, 0, used) };
        self.write(4, &0_u32.to_le_bytes());
    }
}

#[allow(unsafe_code)]
fn with_mapping<T>(
    fd: &OwnedFd,
    offset: usize,
    len: usize,
    f: impl FnOnce(&Map) -> Result<T, ProtectedError>,
) -> Result<T, ProtectedError> {
    let _one = MAPPING.lock().unwrap_or_else(PoisonError::into_inner);
    let skew = offset % rustix::param::page_size();
    let mapped = skew + len;
    // SAFETY: a new mapping at an address the kernel chooses, so it aliases no Rust object.
    let base = unsafe {
        mmap(
            std::ptr::null_mut(),
            mapped,
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::SHARED,
            fd,
            (offset - skew) as u64,
        )
    }
    .map_err(|err| match err {
        // A kernel that charges for the mapping reports the locked-memory limit as EAGAIN.
        Errno::AGAIN | Errno::NOMEM => ProtectedError::NoLockedMemory,
        Errno::PERM | Errno::ACCESS => ProtectedError::NotAllowed,
        other => other.into(),
    })?;
    // Unmapped by a guard, so that a panic in `f` leaves no mapping either.
    let _unmap = Unmap { base, len: mapped };
    let map = Map {
        // SAFETY: `skew` is less than the length of the mapping.
        start: unsafe { base.cast::<u8>().add(skew) },
        len,
        ready: Cell::new(0),
    };
    f(&map)
}

struct Unmap {
    base: *mut std::ffi::c_void,
    len: usize,
}

impl Drop for Unmap {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: the mapping made in `with_mapping`, whose only users have gone.
        let _ = unsafe { munmap(self.base, self.len) };
    }
}
