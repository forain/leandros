//! Shared by `netctl` and `netctltest`: raw syscalls, a stdout formatter,
//! a thin `/dev/netctl` client over `netctl-abi`, and the profile-slot
//! writer protocol (docs/servers/netctl.md, "Profiles file").

#![allow(dead_code)]

use core::fmt::{self, Write};
use leandros_libc::syscall::{nr, syscall2, syscall3, syscall4, syscall5};
use netctl_abi::profiles::{self as pf, Profile};
use netctl_abi::*;

// ── syscalls (raw: negative errno, never the libc errno global) ────────────

#[cfg(target_arch = "aarch64")] pub const SYS_PPOLL: usize = 73;
#[cfg(target_arch = "x86_64")]  pub const SYS_PPOLL: usize = 271;
#[cfg(target_arch = "aarch64")] pub const SYS_FSYNC: usize = 82;
#[cfg(target_arch = "x86_64")]  pub const SYS_FSYNC: usize = 74;
#[cfg(target_arch = "aarch64")] pub const SYS_FLOCK: usize = 32;
#[cfg(target_arch = "x86_64")]  pub const SYS_FLOCK: usize = 73;
#[cfg(target_arch = "aarch64")] pub const SYS_GETRANDOM: usize = 278;
#[cfg(target_arch = "x86_64")]  pub const SYS_GETRANDOM: usize = 318;

pub const O_RDONLY: i32 = 0;
pub const O_WRONLY: i32 = 1;
pub const O_RDWR: i32 = 2;
pub const O_TRUNC: i32 = 0o1000;
pub const O_NONBLOCK: i32 = 0o4000;
pub const O_CLOEXEC: i32 = 0o2000000;
pub const O_CREAT: i32 = 0o100;
pub const O_EXCL: i32 = 0o200;
#[cfg(target_arch = "aarch64")] pub const O_DIRECTORY: i32 = 0o40000;
#[cfg(target_arch = "x86_64")]  pub const O_DIRECTORY: i32 = 0o200000;
#[cfg(target_arch = "aarch64")] pub const O_NOFOLLOW: i32 = 0o100000;
#[cfg(target_arch = "x86_64")]  pub const O_NOFOLLOW: i32 = 0o400000;
pub const AT_FDCWD: isize = -100;

pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EAGAIN: i32 = 11;
pub const EACCES: i32 = 13;
pub const ENODEV: i32 = 19;
pub const EINVAL: i32 = 22;
pub const ELOOP: i32 = 40;
pub const ENOTTY: i32 = 25;
pub const EOPNOTSUPP: i32 = 95;

fn res(r: isize) -> Result<usize, i32> { if r < 0 { Err((-r) as i32) } else { Ok(r as usize) } }

/// `path` must end with a NUL.
pub fn sys_open(path: &[u8], flags: i32) -> Result<i32, i32> {
    debug_assert!(path.last() == Some(&0));
    res(unsafe { syscall4(nr::OPENAT, AT_FDCWD as usize, path.as_ptr() as usize, flags as usize, 0) }).map(|v| v as i32)
}
/// `openat` relative to `dir`; `name` must end with a NUL.
pub fn sys_openat(dir: i32, name: &[u8], flags: i32, mode: u32) -> Result<i32, i32> {
    debug_assert!(name.last() == Some(&0));
    res(unsafe { syscall4(nr::OPENAT, dir as usize, name.as_ptr() as usize, flags as usize, mode as usize) }).map(|v| v as i32)
}

/// The fields of `struct stat` the slot code looks at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stat { pub dev: u64, pub ino: u64, pub mode: u32, pub nlink: u64, pub uid: u32, pub gid: u32 }

impl Stat {
    fn parse(b: &[u8; 144]) -> Stat {
        let w = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let q = |o: usize| w(o) as u64 | (w(o + 4) as u64) << 32;
        #[cfg(target_arch = "x86_64")]
        return Stat { dev: q(0), ino: q(8), nlink: q(16), mode: w(24), uid: w(28), gid: w(32) };
        #[cfg(not(target_arch = "x86_64"))]
        return Stat { dev: q(0), ino: q(8), mode: w(16), nlink: w(20) as u64, uid: w(24), gid: w(28) };
    }
    pub fn is_reg(&self) -> bool { self.mode & 0o170000 == 0o100000 }
}

pub fn sys_fstat(fd: i32) -> Result<Stat, i32> {
    let mut b = [0u8; 144];
    res(unsafe { syscall2(nr::FSTAT, fd as usize, b.as_mut_ptr() as usize) })?;
    Ok(Stat::parse(&b))
}
/// lstat of `name` relative to `dir`.
pub fn sys_lstatat(dir: i32, name: &[u8]) -> Result<Stat, i32> {
    debug_assert!(name.last() == Some(&0));
    let mut b = [0u8; 144];
    res(unsafe { syscall4(nr::NEWFSTATAT, dir as usize, name.as_ptr() as usize, b.as_mut_ptr() as usize, 0x100 /* AT_SYMLINK_NOFOLLOW */) })?;
    Ok(Stat::parse(&b))
}
pub fn sys_unlinkat(dir: i32, name: &[u8]) -> Result<usize, i32> {
    debug_assert!(name.last() == Some(&0));
    res(unsafe { syscall3(nr::UNLINKAT, dir as usize, name.as_ptr() as usize, 0) })
}

pub fn sys_close(fd: i32) { unsafe { syscall3(nr::CLOSE, fd as usize, 0, 0); } }
pub fn sys_read(fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
    res(unsafe { syscall3(nr::READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) })
}
pub fn sys_write(fd: i32, buf: &[u8]) -> Result<usize, i32> {
    res(unsafe { syscall3(nr::WRITE, fd as usize, buf.as_ptr() as usize, buf.len()) })
}
pub fn sys_fsync(fd: i32) -> Result<usize, i32> { res(unsafe { syscall3(SYS_FSYNC, fd as usize, 0, 0) }) }
pub fn sys_ioctl(fd: i32, cmd: u32, arg: usize) -> Result<usize, i32> {
    res(unsafe { syscall3(nr::IOCTL, fd as usize, cmd as usize, arg) })
}

#[repr(C)]
pub struct PollFd { pub fd: i32, pub events: i16, pub revents: i16 }
pub const POLLIN: i16 = 1;

/// poll(2) on one fd; `timeout_ms` < 0 waits forever. Returns revents.
pub fn poll1(fd: i32, timeout_ms: i64) -> Result<i16, i32> {
    let mut p = PollFd { fd, events: POLLIN, revents: 0 };
    let ts = [timeout_ms.max(0) / 1000, (timeout_ms.max(0) % 1000) * 1_000_000];
    let tsp = if timeout_ms < 0 { 0 } else { ts.as_ptr() as usize };
    let r = res(unsafe { syscall5(SYS_PPOLL, &mut p as *mut PollFd as usize, 1, tsp, 0, 8) })?;
    Ok(if r == 0 { 0 } else { p.revents })
}

pub fn getrandom(buf: &mut [u8]) -> bool {
    unsafe { syscall3(SYS_GETRANDOM, buf.as_mut_ptr() as usize, buf.len(), 0) == buf.len() as isize }
}

pub fn now_ms() -> u64 {
    let mut ts = leandros_libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { leandros_libc::clock_gettime(1, &mut ts); }
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

pub fn sleep_ms(ms: u32) { unsafe { leandros_libc::usleep(ms.saturating_mul(1000)); } }

// ── output ──────────────────────────────────────────────────────────────────

pub struct Out;
impl Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut b = s.as_bytes();
        while !b.is_empty() {
            match sys_write(1, b) { Ok(n) if n > 0 => b = &b[n..], _ => return Err(fmt::Error) }
        }
        Ok(())
    }
}
/// One line with one write(2): formatting straight to the descriptor writes piece by piece, and
/// the lines of two daemons on one console mix.
pub fn line(fd: i32, a: fmt::Arguments) {
    let mut s = alloc::string::String::new();
    let _ = s.write_fmt(a);
    s.push('\n');
    let mut b = s.as_bytes();
    while !b.is_empty() {
        match sys_write(fd, b) { Ok(n) if n > 0 => b = &b[n..], _ => return }
    }
}

#[macro_export]
macro_rules! say { ($($t:tt)*) => {{ use core::fmt::Write; let _ = write!($crate::common::Out, $($t)*); }} }
#[macro_export]
macro_rules! sayln { ($($t:tt)*) => {{ $crate::common::line(1, format_args!($($t)*)); }} }
#[macro_export]
macro_rules! eprintln { ($($t:tt)*) => {{ $crate::common::line(2, format_args!($($t)*)); }} }

pub fn errname(e: i32) -> &'static str {
    match e {
        1 => "EPERM", 2 => "ENOENT", 5 => "EIO", 9 => "EBADF", 11 => "EAGAIN", 13 => "EACCES",
        14 => "EFAULT", 16 => "EBUSY", 19 => "ENODEV", 22 => "EINVAL", 23 => "ENFILE",
        25 => "ENOTTY", 95 => "EOPNOTSUPP", 100 => "ENETDOWN", _ => "E?",
    }
}

pub struct Mac(pub [u8; 6]);
impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let m = self.0;
        write!(f, "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
    }
}
pub struct Ip(pub [u8; 4]);
impl fmt::Display for Ip {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, "{}.{}.{}.{}", self.0[0], self.0[1], self.0[2], self.0[3]) }
}
/// Bytes as text: printable ASCII as is, everything else `\xNN`.
pub struct Esc<'a>(pub &'a [u8]);
impl fmt::Display for Esc<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for &c in self.0 {
            if (0x20..0x7f).contains(&c) && c != b'\\' { f.write_char(c as char)?; } else { write!(f, "\\x{:02x}", c)?; }
        }
        Ok(())
    }
}
pub struct Uuid(pub [u8; 16]);
impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = util::uuid_to_str(&self.0);
        f.write_str(core::str::from_utf8(&s).unwrap_or("?"))
    }
}

pub fn kind_name(k: u8) -> &'static str {
    match k { if_kind::LOOPBACK => "loopback", if_kind::ETHERNET => "ethernet", if_kind::WIFI => "wifi", _ => "unknown" }
}
pub fn oper_name(o: u8) -> &'static str {
    match o { oper::DOWN => "down", oper::LOWER_DOWN => "lower-down", oper::DORMANT => "dormant", oper::UP => "up", _ => "unknown" }
}
pub fn ip_state_name(s: u8) -> &'static str {
    match s { ip_state::NONE => "none", ip_state::REQUESTING => "requesting", ip_state::BOUND => "bound", ip_state::STATIC => "static", _ => "?" }
}
pub fn wifi_state_name(s: u8) -> &'static str {
    use wifi_state::*;
    match s {
        UNAVAILABLE => "unavailable", RADIO_OFF => "radio-off", DISCONNECTED => "disconnected",
        CONNECTING => "connecting", AUTHENTICATING => "authenticating", ASSOCIATING => "associating",
        HANDSHAKE => "handshake", CONNECTED => "connected", DISCONNECTING => "disconnecting", FAILED => "failed",
        _ => "?",
    }
}
pub fn reason_name(r: u8) -> &'static str {
    use reason::*;
    match r {
        NONE => "none", WRONG_KEY => "wrong-key", NO_SECRET => "no-secret", NO_AP => "no-ap",
        AUTH_REJECTED => "auth-rejected", ASSOC_REJECTED => "assoc-rejected", TIMEOUT => "timeout",
        FW_ERROR => "fw-error", UNSUPPORTED_SECURITY => "unsupported-security", DEAUTH_BY_AP => "deauth-by-ap",
        BEACON_LOSS => "beacon-loss", USER => "user", RADIO_OFF => "radio-off", RFKILL => "rfkill",
        SUPERSEDED => "superseded", _ => "?",
    }
}
pub fn akm_name(a: u8) -> &'static str {
    match a { akm::AUTO => "auto", akm::NONE => "none", akm::PSK => "psk", akm::PSK_SHA256 => "psk-sha256", akm::SAE => "sae", _ => "?" }
}
pub fn kind_ev_name(k: u8) -> &'static str {
    use netctl_abi::event::kind::*;
    match k {
        SNAPSHOT_BEGIN => "SNAPSHOT_BEGIN", SNAPSHOT_END => "SNAPSHOT_END", RESYNC => "RESYNC",
        IFACE_ADDED => "IFACE_ADDED", IFACE_CHANGED => "IFACE_CHANGED", IFACE_REMOVED => "IFACE_REMOVED",
        IPV4 => "IPV4", WIFI_STATE => "WIFI_STATE", WIFI_SIGNAL => "WIFI_SIGNAL",
        SCAN_STARTED => "SCAN_STARTED", SCAN_DONE => "SCAN_DONE", BSS => "BSS", BSS_GONE => "BSS_GONE",
        PROFILE => "PROFILE", PROFILES_END => "PROFILES_END", _ => "UNKNOWN",
    }
}

pub fn name_of(i: &NcIface) -> &str { core::str::from_utf8(i.name()).unwrap_or("?") }

// ── /dev/netctl client ─────────────────────────────────────────────────────

pub struct Netctl { pub fd: i32 }

impl Drop for Netctl {
    fn drop(&mut self) { sys_close(self.fd); }
}

impl Netctl {
    pub fn open(flags: i32) -> Result<Netctl, i32> {
        sys_open(b"/dev/netctl\0", flags | O_CLOEXEC).map(|fd| Netctl { fd })
    }

    pub fn ioctl<T: Pod>(&self, cmd: u32, v: &mut T) -> Result<usize, i32> {
        sys_ioctl(self.fd, cmd, v as *mut T as usize)
    }

    pub fn version(&self) -> Result<NcVersion, i32> {
        let mut v = NcVersion::new();
        self.ioctl(NETCTL_GET_VERSION, &mut v)?;
        Ok(v)
    }

    /// A list query into `out`; returns (written, count, gen).
    pub fn query<T: Pod>(&self, cmd: u32, ifindex: u32, out: &mut [T]) -> Result<(usize, u32, u32), i32> {
        let mut q = NcQuery::new();
        q.ifindex = ifindex;
        q.elem_size = core::mem::size_of::<T>() as u32;
        q.cap = out.len() as u32;
        q.buf = out.as_mut_ptr() as u64;
        let n = self.ioctl(cmd, &mut q)?;
        Ok((n, q.count, q.gen))
    }

    pub fn ifaces(&self, out: &mut [NcIface; MAX_IFACES]) -> Result<usize, i32> {
        self.query(NETCTL_GET_IFACES, 0, &mut out[..]).map(|r| r.0)
    }

    pub fn reload(&self) -> Result<NcReload, i32> {
        let mut r = NcReload::new();
        self.ioctl(NETCTL_RELOAD_PROFILES, &mut r)?;
        Ok(r)
    }

    /// Resolve an interface argument: a name ("wifi0") or a number.
    pub fn resolve_if(&self, arg: &[u8]) -> Result<u32, i32> {
        if !arg.is_empty() && arg.iter().all(|c| c.is_ascii_digit()) {
            let mut v = 0u32;
            for c in arg { v = v * 10 + (c - b'0') as u32; }
            return Ok(v);
        }
        let mut l = [NcIface::default(); MAX_IFACES];
        let n = self.ifaces(&mut l)?;
        l[..n].iter().find(|i| i.name() == arg).map(|i| i.ifindex).ok_or(ENODEV)
    }

    /// Read records (blocking unless the fd is O_NONBLOCK).
    pub fn read_records(&self, buf: &mut [u8]) -> Result<usize, i32> {
        sys_read(self.fd, buf).map(|n| n / EVENT_RECORD_SIZE)
    }
}

/// Feed every record of `buf[..n*64]` to `r`, calling `f` per completed event.
pub fn for_events(r: &mut Reassembler, buf: &[u8], n: usize, mut f: impl FnMut(EventMeta, Event)) -> u32 {
    let mut errs = 0;
    for rec in records(&buf[..n * EVENT_RECORD_SIZE]) {
        match r.push(&rec) {
            Ok(Some((m, e))) => f(m, e),
            Ok(None) => {}
            Err(_) => errs += 1,
        }
    }
    errs
}

// ── Profile slots (writer protocol) ─────────────────────────────────────────

static mut SLOT_A: [u8; pf::FILE_READ_MAX] = [0; pf::FILE_READ_MAX];
static mut SLOT_B: [u8; pf::FILE_READ_MAX] = [0; pf::FILE_READ_MAX];
static mut SLOT_OUT: [u8; pf::FILE_MAX] = [0; pf::FILE_MAX];

/// The slot directory, opened once per operation; every slot access is relative to it.
/// It must be root's and not writable by others.
struct SlotDir { fd: i32, gid: u32 }

impl Drop for SlotDir {
    fn drop(&mut self) { sys_close(self.fd); }
}

impl SlotDir {
    fn open() -> Result<SlotDir, i32> {
        let fd = sys_open(b"/etc/leandros/network\0", O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)?;
        let mut d = SlotDir { fd, gid: 0 };
        let st = sys_fstat(fd)?;
        if st.uid != 0 || st.mode & 0o002 != 0 { return Err(EPERM); }
        d.gid = st.gid;
        Ok(d)
    }
}

fn slot_name(s: pf::Slot) -> &'static [u8] {
    match s { pf::Slot::A => b"profiles.a\0", pf::Slot::B => b"profiles.b\0" }
}
fn slot_new_name(s: pf::Slot) -> &'static [u8] {
    match s { pf::Slot::A => b"profiles.a.new\0", pf::Slot::B => b"profiles.b.new\0" }
}

/// Open a slot for reading. `Ok(None)`: it does not exist. `Ok(Some(None))`: the name is there
/// but is not a plain file of its own; it counts as an invalid slot, which the next write replaces.
/// A plain file must belong to root or to the directory's group and not be writable by others.
fn open_slot(d: &SlotDir, s: pf::Slot) -> Result<Option<Option<i32>>, i32> {
    let fd = match sys_openat(d.fd, slot_name(s), O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC, 0) {
        Ok(fd) => fd,
        Err(ENOENT) => return Ok(None),
        Err(ELOOP) => return Ok(Some(None)),
        Err(e) => return Err(e),
    };
    let r = match sys_fstat(fd) {
        Ok(st) if !st.is_reg() || st.nlink != 1 => Ok(Some(None)),
        Ok(st) if (st.uid != 0 && st.gid != d.gid) || st.mode & 0o002 != 0 => Err(EPERM),
        Ok(_) => return Ok(Some(Some(fd))),
        Err(e) => Err(e),
    };
    sys_close(fd);
    r
}

fn read_slot(d: &SlotDir, s: pf::Slot, buf: &mut [u8]) -> Result<Option<usize>, i32> {
    let fd = match open_slot(d, s)? {
        Some(Some(fd)) => fd,
        Some(None) => return Ok(Some(0)),
        None => return Ok(None),
    };
    let mut n = 0;
    loop {
        if n == buf.len() { break; }
        match sys_read(fd, &mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => { sys_close(fd); return Err(e); }
        }
    }
    sys_close(fd);
    Ok(Some(n))
}

/// flock(LOCK_EX) on slot A for one read-modify-write; the NM shim takes the
/// same lock. No slot A: no lock (nothing to race on). A writer replaces the
/// file, so the lock counts only while the name still means the locked file.
struct SlotLock(Option<i32>);

impl SlotLock {
    fn take(d: &SlotDir) -> SlotLock {
        for _ in 0..64 {
            let fd = match open_slot(d, pf::Slot::A) {
                Ok(Some(Some(fd))) => fd,
                _ => return SlotLock(None),
            };
            loop {
                match res(unsafe { syscall3(SYS_FLOCK, fd as usize, 2 /* LOCK_EX */, 0) }) {
                    Ok(_) => break,
                    Err(4) => continue, // EINTR
                    Err(_) => { sys_close(fd); return SlotLock(None); }
                }
            }
            let l = SlotLock(Some(fd));
            if let (Ok(a), Ok(b)) = (sys_fstat(fd), sys_lstatat(d.fd, slot_name(pf::Slot::A))) {
                if (a.dev, a.ino) == (b.dev, b.ino) { return l; }
            }
            // Replaced while waiting: `l` unlocks the old file, try the new one.
        }
        SlotLock(None)
    }
}

impl Drop for SlotLock {
    fn drop(&mut self) {
        if let Some(fd) = self.0 {
            unsafe { syscall3(SYS_FLOCK, fd as usize, 8 /* LOCK_UN */, 0) };
            sys_close(fd);
        }
    }
}

/// Run `f` on the currently loaded (winning) slot's profiles; returns the
/// winner's global flags. Ok(()) with an empty list when there is none.
pub fn with_current<R>(f: impl FnOnce(&mut alloc::vec::Vec<Profile>, u32) -> R) -> Result<R, i32> {
    let d = SlotDir::open()?;
    let _lock = SlotLock::take(&d);
    let (a, b) = unsafe { (&mut *core::ptr::addr_of_mut!(SLOT_A), &mut *core::ptr::addr_of_mut!(SLOT_B)) };
    let na = read_slot(&d, pf::Slot::A, a)?;
    let nb = read_slot(&d, pf::Slot::B, b)?;
    let da = na.map(|n| &a[..n]);
    let db = nb.map(|n| &b[..n]);
    let mut list = alloc::vec::Vec::new();
    let mut gflags = 0;
    if let Some((_, v)) = pf::select(da, db) {
        gflags = v.global_flags;
        for p in v.profiles() { list.push(p); }
    }
    let r = f(&mut list, gflags);
    wipe(a); wipe(b);
    Ok(r)
}

fn wipe(b: &mut [u8]) { for x in b.iter_mut() { unsafe { core::ptr::write_volatile(x, 0) }; } }

/// Writer protocol: read both slots, seq = winner + 1, write the loser slot
/// (new file, fsync, rename: `write_slot`). Returns the slot written and its seq.
/// The caller then issues `NETCTL_RELOAD_PROFILES`.
pub fn write_profiles(list: &[Profile], global_flags: u32) -> Result<(pf::Slot, u64), i32> {
    let d = SlotDir::open()?;
    let (a, b, out) = unsafe {
        (&mut *core::ptr::addr_of_mut!(SLOT_A), &mut *core::ptr::addr_of_mut!(SLOT_B), &mut *core::ptr::addr_of_mut!(SLOT_OUT))
    };
    let na = read_slot(&d, pf::Slot::A, a)?;
    let nb = read_slot(&d, pf::Slot::B, b)?;
    let (slot, seq) = pf::write_target(na.map(|n| &a[..n]), nb.map(|n| &b[..n]));
    wipe(a); wipe(b);
    let len = pf::serialize(seq, global_flags, list, out).map_err(|_| EINVAL)?;
    let r = write_slot_in(&d, slot, &out[..len]);
    wipe(out);
    r.map(|_| (slot, seq))
}

/// Replace a slot with a file holding `data` (may be empty).
pub fn write_slot(s: pf::Slot, data: &[u8]) -> Result<(), i32> { write_slot_in(&SlotDir::open()?, s, data) }

/// A new file next to the slot, created exclusively, gets the directory's group and mode 0660,
/// is synced and renamed over the slot. No existing file is ever opened for writing.
fn write_slot_in(d: &SlotDir, s: pf::Slot, data: &[u8]) -> Result<(), i32> {
    let new = slot_new_name(s);
    // Left by a writer that died.
    match sys_unlinkat(d.fd, new) { Ok(_) | Err(ENOENT) => {} Err(e) => return Err(e) }
    let fd = sys_openat(d.fd, new, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)?;
    let r = fill_slot(d, fd, data);
    sys_close(fd);
    let r = r.and_then(|_| res(unsafe {
        syscall4(nr::RENAMEAT, d.fd as usize, new.as_ptr() as usize, d.fd as usize, slot_name(s).as_ptr() as usize)
    }));
    match r {
        // The rename is durable after this; if it is lost, the other slot still rules.
        Ok(_) => { let _ = sys_fsync(d.fd); Ok(()) }
        Err(e) => { let _ = sys_unlinkat(d.fd, new); Err(e) }
    }
}

fn fill_slot(d: &SlotDir, fd: i32, data: &[u8]) -> Result<(), i32> {
    res(unsafe { syscall3(nr::FCHOWN, fd as usize, u32::MAX as usize, d.gid as usize) })?;
    res(unsafe { syscall2(nr::FCHMOD, fd as usize, 0o660) })?;
    let mut off = 0;
    while off < data.len() {
        match sys_write(fd, &data[off..])? {
            0 => return Err(5),
            n => off += n,
        }
    }
    sys_fsync(fd).map(|_| ())
}

/// A random (version 4) UUID.
pub fn new_uuid() -> [u8; 16] {
    let mut u = [0u8; 16];
    if !getrandom(&mut u) {
        let t = now_ms();
        for (i, b) in u.iter_mut().enumerate() { *b = (t >> ((i % 8) * 8)) as u8 ^ (i as u8).wrapping_mul(37); }
    }
    u[6] = (u[6] & 0x0F) | 0x40;
    u[8] = (u[8] & 0x3F) | 0x80;
    u
}

/// NUL-terminated argv[i] as a slice.
pub unsafe fn arg<'a>(argv: *const *const u8, i: usize) -> &'a [u8] {
    let p = *argv.add(i);
    let mut n = 0;
    while *p.add(n) != 0 { n += 1; }
    core::slice::from_raw_parts(p, n)
}
