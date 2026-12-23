//! What the shim needs from "the kernel": a stream of netctl events, a handful
//! of commands, and the profile slots. Two implementations talk to something
//! real or simulated (netctl.rs, mock.rs); a third (here) reports nothing,
//! for a kernel without /dev/netctl.
//!
//! Both real and mock speak the netctl-abi types, so the engine and model are
//! exercised identically by either.

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use netctl_abi::profiles::{self, Profile, Slot};
use netctl_abi::{Event, NcConnect, NcReload, NcSnapshotInfo};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub type EventTx = UnboundedSender<Event>;
pub type EventRx = UnboundedReceiver<Event>;

/// The kernel side, as the engine drives it. Every command is synchronous and
/// cheap (an ioctl, or a timer armed in the mock); outcomes arrive as events.
pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    /// This open may issue mutating commands (root or group netdev).
    fn writable(&self) -> bool;
    /// `netctl_abi::features` bits.
    fn features(&self) -> u32;
    fn scan(&mut self, ifindex: u32) -> io::Result<()>;
    /// Start a connect (Wi-Fi) or admin-up (wired); returns the attempt id.
    fn connect(&mut self, req: &mut NcConnect) -> io::Result<u32>;
    /// Wi-Fi: leave the network. Wired: admin down.
    fn disconnect(&mut self, ifindex: u32) -> io::Result<()>;
    fn set_radio(&mut self, ifindex: u32, on: bool) -> io::Result<()>;
    /// Make the kernel re-read the profile slots (synchronous).
    fn reload_profiles(&mut self) -> io::Result<NcReload>;
    fn store(&self) -> &dyn ProfileStore;
}

/// The two A/B slot files.
pub trait ProfileStore: Send + Sync {
    /// Ok(None) when the slot does not exist; Err when it exists but cannot be
    /// read (a writer must then not guess at the sequence number).
    fn read(&self, slot: Slot) -> io::Result<Option<Vec<u8>>>;
    fn write(&self, slot: Slot, data: &[u8]) -> io::Result<()>;
    /// Exclusive inter-process lock over the pair for one read-modify-write
    /// (flock on slot A; the netctl CLI takes the same lock). None: nothing
    /// to lock (no slot A yet, e.g. a fresh mock directory).
    fn lock(&self) -> io::Result<Option<SlotLock>> {
        Ok(None)
    }
}

/// Held flock on slot A; unlocked and closed on drop.
pub struct SlotLock(std::fs::File);

impl Drop for SlotLock {
    fn drop(&mut self) {
        // SAFETY: plain syscall on an fd this struct owns.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Slots as files in a directory. The real one is /etc/leandros/network,
/// root:netdev 0770 from mkfs; the mock's directory is its own. Every access is
/// relative to the opened directory, and a write puts a new file in place of the
/// slot (the same protocol as the netctl CLI, userland/netctl/src/common.rs).
pub struct DirStore {
    pub dir: PathBuf,
}

/// The opened directory with its owner and group.
struct Dir {
    fd: OwnedFd,
    uid: u32,
    gid: u32,
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn denied(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("{what}: unexpected owner or mode"))
}

impl Dir {
    fn openat(&self, name: &CStr, flags: libc::c_int, mode: libc::c_uint) -> io::Result<File> {
        // SAFETY: valid NUL-terminated name; the new fd is owned by the File.
        unsafe {
            let fd = cvt(libc::openat(self.fd.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode))?;
            Ok(File::from_raw_fd(fd))
        }
    }

    /// None: no such slot. Some(None): the name is there but is not a plain file of
    /// its own; an invalid slot, which the next write replaces.
    fn open_slot(&self, slot: Slot) -> io::Result<Option<Option<File>>> {
        let f = match self.openat(slot_name(slot), libc::O_RDONLY | libc::O_NONBLOCK, 0) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(Some(None)),
            Err(e) => return Err(e),
        };
        let md = f.metadata()?;
        if !md.is_file() || md.nlink() != 1 {
            return Ok(Some(None));
        }
        if (md.uid() != 0 && md.uid() != self.uid && md.gid() != self.gid) || md.mode() & 0o002 != 0 {
            return Err(denied(slot.path()));
        }
        Ok(Some(Some(f)))
    }

    fn unlink(&self, name: &CStr) -> io::Result<()> {
        // SAFETY: plain syscall with a valid NUL-terminated name.
        match cvt(unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), 0) }) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn write_new(&self, slot: Slot, data: &[u8]) -> io::Result<()> {
        let new = slot_new_name(slot);
        let mut f = self.openat(new, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        // The shared directory's slots are for the whole group; the mock's stay private.
        if self.uid == 0 {
            std::os::unix::fs::fchown(&f, None, Some(self.gid))?;
            f.set_permissions(std::fs::Permissions::from_mode(0o660))?;
        }
        f.write_all(data)?;
        f.sync_all()?;
        let d = self.fd.as_raw_fd();
        // SAFETY: plain syscalls with valid NUL-terminated names on an fd we own.
        unsafe {
            cvt(libc::renameat(d, new.as_ptr(), d, slot_name(slot).as_ptr()))?;
            // Makes the rename durable; if it is lost, the other slot still rules.
            libc::fsync(d);
        }
        Ok(())
    }
}

fn slot_name(slot: Slot) -> &'static CStr {
    match slot { Slot::A => c"profiles.a", Slot::B => c"profiles.b" }
}

fn slot_new_name(slot: Slot) -> &'static CStr {
    match slot { Slot::A => c"profiles.a.new", Slot::B => c"profiles.b.new" }
}

impl DirStore {
    fn open(&self) -> io::Result<Dir> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.dir)?;
        let md = f.metadata()?;
        // SAFETY: geteuid has no failure mode.
        if (md.uid() != 0 && md.uid() != unsafe { libc::geteuid() }) || md.mode() & 0o002 != 0 {
            return Err(denied(&self.dir.display().to_string()));
        }
        Ok(Dir { fd: f.into(), uid: md.uid(), gid: md.gid() })
    }
}

impl ProfileStore for DirStore {
    fn read(&self, slot: Slot) -> io::Result<Option<Vec<u8>>> {
        let d = match self.open() {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(match d.open_slot(slot)? {
            None => None,
            Some(None) => Some(Vec::new()),
            Some(Some(f)) => {
                let mut v = Vec::new();
                f.take(profiles::FILE_READ_MAX as u64).read_to_end(&mut v)?;
                Some(v)
            }
        })
    }
    fn write(&self, slot: Slot, data: &[u8]) -> io::Result<()> {
        let d = self.open()?;
        // Left by a writer that died.
        d.unlink(slot_new_name(slot))?;
        let r = d.write_new(slot, data);
        if r.is_err() {
            let _ = d.unlink(slot_new_name(slot));
        }
        r
    }
    fn lock(&self) -> io::Result<Option<SlotLock>> {
        let d = match self.open() {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        for _ in 0..64 {
            // Read-only open: never creates slot A (an empty slot would no longer
            // read as "absent").
            let Some(Some(f)) = d.open_slot(Slot::A)? else { return Ok(None) };
            // SAFETY: plain syscall on an fd we own.
            while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EINTR) {
                    return Err(e);
                }
            }
            let locked = f.metadata()?;
            let l = SlotLock(f);
            // A writer replaces the file, so the lock counts only while the name
            // still means the locked file.
            if let Some(Some(now)) = d.open_slot(Slot::A)? {
                let now = now.metadata()?;
                if (now.dev(), now.ino()) == (locked.dev(), locked.ino()) {
                    return Ok(Some(l));
                }
            }
        }
        Err(io::Error::from_raw_os_error(libc::EAGAIN))
    }
}

/// The loaded image: profiles of the winning slot and its global flags.
pub struct Loaded {
    pub profiles: Vec<Profile>,
    pub global_flags: u32,
}

/// Read both slots and decode the winner (empty when neither is valid).
pub fn load(store: &dyn ProfileStore) -> io::Result<Loaded> {
    let a = store.read(Slot::A)?;
    let b = store.read(Slot::B)?;
    Ok(match profiles::select(a.as_deref(), b.as_deref()) {
        Some((_, v)) => Loaded { profiles: v.profiles().collect(), global_flags: v.global_flags },
        None => Loaded { profiles: Vec::new(), global_flags: 0 },
    })
}

/// Read-modify-write the profiles: decode the winning slot, let `f` edit the
/// list, write the result into the other slot with seq+1. The kernel picks it
/// up on the next RELOAD_PROFILES. A torn write leaves the old slot in charge.
/// When `f` fails nothing is written. Runs under the slot lock.
pub fn edit<R, E>(
    store: &dyn ProfileStore,
    f: impl FnOnce(&mut Vec<Profile>, &mut u32) -> Result<R, E>,
) -> io::Result<Result<R, E>> {
    // Held across read, edit and write: two writers that both read seq N
    // would both write N+1 and one edit would be lost.
    let _lock = store.lock()?;
    let a = store.read(Slot::A)?;
    let b = store.read(Slot::B)?;
    let (mut list, mut flags) = match profiles::select(a.as_deref(), b.as_deref()) {
        Some((_, v)) => (v.profiles().collect::<Vec<_>>(), v.global_flags),
        None => (Vec::new(), 0),
    };
    let r = match f(&mut list, &mut flags) {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let (slot, seq) = profiles::write_target(a.as_deref(), b.as_deref());
    let mut buf = vec![0u8; profiles::serialized_len(list.len())];
    let n = profiles::serialize(seq, flags, &list, &mut buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("profile image: {e:?}")))?;
    let res = store.write(slot, &buf[..n]);
    // The image holds secrets; do not leave it in freed memory.
    for b in buf.iter_mut() {
        // SAFETY: plain byte store; volatile so it is not elided.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    res.map(|()| Ok(r))
}

/// No /dev/netctl (a kernel before the netctl lanes): one snapshot with no
/// interfaces, read-only. The applet then shows no devices instead of an error.
pub struct NullBackend {
    store: DirStore,
}

impl Backend for NullBackend {
    fn name(&self) -> &'static str {
        "none (no /dev/netctl)"
    }
    fn writable(&self) -> bool {
        false
    }
    fn features(&self) -> u32 {
        0
    }
    fn scan(&mut self, _: u32) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENODEV))
    }
    fn connect(&mut self, _: &mut NcConnect) -> io::Result<u32> {
        Err(io::Error::from_raw_os_error(libc::ENODEV))
    }
    fn disconnect(&mut self, _: u32) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENODEV))
    }
    fn set_radio(&mut self, _: u32, _: bool) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENODEV))
    }
    fn reload_profiles(&mut self) -> io::Result<NcReload> {
        Err(io::Error::from_raw_os_error(libc::ENODEV))
    }
    fn store(&self) -> &dyn ProfileStore {
        &self.store
    }
}

/// Which backend: LEANDROS_NM_BACKEND=mock|netctl|none wins; otherwise the
/// mock when asked for (LEANDROS_NM_MOCK=<scenario|1>, the file
/// /etc/leandros/nm-mock, or `nmshim.mock` on the kernel command line), else
/// /dev/netctl, else the null backend.
pub fn open() -> (Box<dyn Backend>, EventRx) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let forced = std::env::var("LEANDROS_NM_BACKEND").unwrap_or_default();
    let mock_scenario = mock_requested();
    if forced == "mock" || (forced.is_empty() && mock_scenario.is_some()) {
        return (Box::new(super::mock::MockBackend::start(mock_scenario.flatten(), tx)), rx);
    }
    if forced != "none" {
        match super::netctl::NetctlBackend::open(tx.clone()) {
            Ok(b) => return (Box::new(b), rx),
            Err(e) => super::log(format_args!("{}: {e}; reporting no devices", netctl_abi::NETCTL_PATH)),
        }
    }
    let empty = NcSnapshotInfo { reason: netctl_abi::snapshot_reason::OPEN, abi_version: 1, ..Default::default() };
    let _ = tx.send(Event::SnapshotBegin(empty));
    let _ = tx.send(Event::SnapshotEnd(empty));
    (Box::new(NullBackend { store: DirStore { dir: netctl_abi::PROFILES_DIR.into() } }), rx)
}

/// Some(Some(path)) = mock with a scenario file; Some(None) = built-in scenario.
fn mock_requested() -> Option<Option<PathBuf>> {
    if let Ok(v) = std::env::var("LEANDROS_NM_MOCK") {
        if !v.is_empty() && v != "0" {
            return Some(if v == "1" { None } else { Some(v.into()) });
        }
    }
    const FLAG: &str = "/etc/leandros/nm-mock";
    if let Ok(md) = std::fs::metadata(FLAG) {
        return Some(if md.len() > 0 { Some(FLAG.into()) } else { None });
    }
    if let Ok(c) = std::fs::read_to_string("/proc/cmdline") {
        if c.split_whitespace().any(|w| w == "nmshim.mock" || w == "nmshim.mock=1") {
            return Some(None);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> DirStore {
        let dir = std::env::temp_dir().join(format!("nm-slots-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        DirStore { dir }
    }

    #[test]
    fn slots_round_trip() {
        let s = store("rt");
        assert!(s.read(Slot::A).unwrap().is_none());
        assert!(s.lock().unwrap().is_none());
        s.write(Slot::A, b"one").unwrap();
        s.write(Slot::A, b"two").unwrap();
        assert_eq!(s.read(Slot::A).unwrap().unwrap(), b"two");
        assert!(s.lock().unwrap().is_some());
        assert_eq!(std::fs::read_dir(&s.dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    /// A write puts a new file in place; whatever else the name stood for is left as it was.
    #[test]
    fn a_slot_is_a_file_of_its_own() {
        let s = store("own");
        let other = s.dir.join("other");
        std::fs::write(&other, b"text").unwrap();
        std::os::unix::fs::symlink(&other, s.dir.join("profiles.a")).unwrap();
        std::fs::hard_link(&other, s.dir.join("profiles.b")).unwrap();
        for slot in [Slot::A, Slot::B] {
            assert_eq!(s.read(slot).unwrap().unwrap(), b"");
            s.write(slot, b"new").unwrap();
            assert_eq!(s.read(slot).unwrap().unwrap(), b"new");
        }
        assert_eq!(std::fs::read(&other).unwrap(), b"text");
        std::fs::remove_dir_all(&s.dir).unwrap();
    }
}
