//! Character-device table keyed by `(major, minor)` and the single device open entry point.
//!
//! One growable table replaces the 32-slot `DYNAMIC_DEVICES` array. An entry is a built-in
//! device (null, zero, tty, ...), a device served by an IPC port (drm, evdev, fuse, ...), or a
//! `Pending` number whose driver is not loaded yet (a module is autoloaded on the first open).
//! `register_device*` / `unregister_device` in lib.rs stay as thin wrappers over [`add_port`] /
//! [`remove_port`], so drivers are unchanged.
//!
//! [`dev_open`] reaches a driver by `(type, major, minor)` from ANY node (a /dev name, a node
//! made by mknod on f2fs or a tmpfs): the device cgroup check, the one-shot autoload of a
//! `Pending` number, and the open bodies live here, not in `handle_open`.

use super::*;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bi { Mem, Null, Zero, Full, Random, Urandom, Watchdog, Tty, Console, Ptmx, Vt(u8), Fb0, LoopControl }

#[derive(Clone, Copy)]
pub enum Ops {
    Builtin(Bi),
    /// Served by IPC port `port`; `notify_open` sends VFS_OPEN to it on every open.
    Port { port: u32, dev_id: u32, notify_open: bool },
    /// A declared number whose driver is not loaded.
    Pending,
}

#[derive(Clone, Copy)]
pub struct Cdev {
    /// Canonical /dev path (`/dev/input/event3`).
    pub path: &'static str,
    pub ops: Ops,
    /// Registration order (stable `getdents`).
    seq: u64,
}

struct Tab {
    inited: bool,
    next_seq: u64,
    by_num: BTreeMap<(u32, u32), Cdev>,
    /// Boot-declared `Pending` numbers (module `devnode` aliases): `remove_port` restores them.
    boot: Vec<(&'static str, u32, u32)>,
}

static CDEV: Mutex<Tab> = Mutex::new(Tab { inited: false, next_seq: 0, by_num: BTreeMap::new(), boot: Vec::new() });

const BUILTINS: &[(u32, u32, &str, Bi)] = &[
    (1, 1, "/dev/mem", Bi::Mem), (1, 3, "/dev/null", Bi::Null), (1, 5, "/dev/zero", Bi::Zero),
    (1, 7, "/dev/full", Bi::Full), (1, 8, "/dev/random", Bi::Random), (1, 9, "/dev/urandom", Bi::Urandom),
    (5, 0, "/dev/tty", Bi::Tty), (5, 1, "/dev/console", Bi::Console), (5, 2, "/dev/ptmx", Bi::Ptmx),
    (4, 0, "/dev/tty0", Bi::Vt(0)), (4, 1, "/dev/tty1", Bi::Vt(1)), (4, 2, "/dev/tty2", Bi::Vt(2)),
    (4, 3, "/dev/tty3", Bi::Vt(3)), (4, 4, "/dev/tty4", Bi::Vt(4)), (4, 5, "/dev/tty5", Bi::Vt(5)),
    (4, 6, "/dev/tty6", Bi::Vt(6)),
    (29, 0, "/dev/fb0", Bi::Fb0), (10, 130, "/dev/watchdog", Bi::Watchdog), (10, 237, "/dev/loop-control", Bi::LoopControl),
];

fn tab() -> spin::MutexGuard<'static, Tab> {
    let mut t = CDEV.lock();
    if !t.inited {
        t.inited = true;
        for &(ma, mi, path, b) in BUILTINS {
            let seq = t.next_seq; t.next_seq += 1;
            t.by_num.insert((ma, mi), Cdev { path, ops: Ops::Builtin(b), seq });
        }
    }
    t
}

/// A free dynamic char number (Linux's dynamic range 234..=254).
fn alloc_dynamic(t: &Tab) -> Option<(u32, u32)> {
    for ma in 234..=254u32 {
        for mi in 0..256u32 {
            if !t.by_num.contains_key(&(ma, mi)) { return Some((ma, mi)); }
        }
    }
    None
}

/// Insert a port-backed device. `(0, 0)` gets a dynamic number. Replaces an entry of the same
/// number (a `Pending` one, or a re-registration) and one of the same path.
pub fn add_port(path: &'static str, port: u32, dev_id: u32, major: u32, minor: u32, notify_open: bool) {
    let mut t = tab();
    let (maj, min) = if (major, minor) == (0, 0) {
        match alloc_dynamic(&t) { Some(n) => n, None => return }
    } else { (major, minor) };
    // Same path under another number: the new registration wins.
    let stale: Option<(u32, u32)> = t.by_num.iter()
        .find(|(k, e)| **k != (maj, min) && e.path == path && matches!(e.ops, Ops::Port { .. })).map(|(k, _)| *k);
    if let Some(k) = stale { t.by_num.remove(&k); }
    let seq = t.next_seq; t.next_seq += 1;
    t.by_num.insert((maj, min), Cdev { path, ops: Ops::Port { port, dev_id, notify_open }, seq });
    drop(t);
    crate::devtmpfs::changed();
}

/// Remove the port-backed device `(port, dev_id)`. Returns whether one was removed.
pub fn remove_port(port: u32, dev_id: u32) -> bool {
    let mut t = tab();
    let k = t.by_num.iter()
        .find(|(_, e)| matches!(e.ops, Ops::Port { port: p, dev_id: d, .. } if p == port && d == dev_id))
        .map(|(k, _)| *k);
    match k {
        Some(k) => {
            t.by_num.remove(&k);
            // A boot `devnode` goes back to `Pending`: the next open loads the module again.
            if let Some(&(path, ma, mi)) = t.boot.iter().find(|b| (b.1, b.2) == k) {
                let seq = t.next_seq; t.next_seq += 1;
                t.by_num.insert((ma, mi), Cdev { path, ops: Ops::Pending, seq });
            }
            drop(t);
            crate::devtmpfs::changed();
            true
        }
        None => false,
    }
}

/// Declare `(major, minor)` as a char device whose driver loads on first open (a boot `devnode`
/// placeholder; it survives `remove_port`). 0, -EEXIST if the number or path is taken.
pub fn add_pending(path: &'static str, major: u32, minor: u32) -> i32 {
    let mut t = tab();
    if t.by_num.contains_key(&(major, minor)) || t.by_num.values().any(|e| e.path == path) { return -17; }
    let seq = t.next_seq; t.next_seq += 1;
    t.by_num.insert((major, minor), Cdev { path, ops: Ops::Pending, seq });
    t.boot.push((path, major, minor));
    drop(t);
    crate::devtmpfs::changed();
    0
}

fn port_match(port: u32, dev_id: u32) -> impl Fn(&(&(u32, u32), &Cdev)) -> bool {
    move |(_, e)| matches!(e.ops, Ops::Port { port: p, dev_id: d, .. } if p == port && d == dev_id)
}

/// `(major, minor)` of the port-backed device `(port, dev_id)`.
pub fn number_of_port(port: u32, dev_id: u32) -> Option<(u32, u32)> {
    tab().by_num.iter().find(port_match(port, dev_id)).map(|(k, _)| *k)
}

/// The /dev path the port-backed device `(port, dev_id)` is registered under.
pub fn path_of_port(port: u32, dev_id: u32) -> Option<&'static str> {
    tab().by_num.iter().find(port_match(port, dev_id)).map(|(_, e)| e.path)
}

/// Port-backed entry registered under `path`: `(major, minor, notify_open)`.
pub fn port_by_path(path: &[u8]) -> Option<(u32, u32, bool)> {
    tab().by_num.iter().find_map(|(k, e)| match e.ops {
        Ops::Port { notify_open, .. } if e.path.as_bytes() == path => Some((k.0, k.1, notify_open)),
        Ops::Pending if e.path.as_bytes() == path => Some((k.0, k.1, false)),
        _ => None,
    })
}

/// The canonical /dev path a port-backed device is registered under.
pub fn path_of(major: u32, minor: u32) -> Option<&'static str> {
    tab().by_num.get(&(major, minor)).and_then(|e| match e.ops { Ops::Port { .. } | Ops::Pending => Some(e.path), _ => None })
}

/// Paths of every port-backed device in registration order (enumerating `/dev`).
pub fn port_paths() -> Vec<&'static str> {
    let t = tab();
    let mut v: Vec<(u64, &'static str)> = t.by_num.values()
        .filter(|e| matches!(e.ops, Ops::Port { .. } | Ops::Pending)).map(|e| (e.seq, e.path)).collect();
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|x| x.1).collect()
}

/// Every entry as `(major, minor, canonical /dev path, ops)` in registration order (devtmpfs population).
pub fn snapshot() -> Vec<(u32, u32, &'static str, Ops)> {
    let t = tab();
    let mut v: Vec<(u64, u32, u32, &'static str, Ops)> = t.by_num.iter().map(|(k, e)| (e.seq, k.0, k.1, e.path, e.ops)).collect();
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|x| (x.1, x.2, x.3, x.4)).collect()
}

/// Number of table entries (tests and diagnostics).
pub fn count() -> usize { tab().by_num.len() }

/// Built-in device named by a canonical `/dev` path: `(major, minor)`. `/dev/ptmx` is not
/// matched (it is dispatched with its devpts instance by the caller).
pub fn builtin_by_path(path: &[u8]) -> Option<(u32, u32)> {
    match path {
        b"/dev/null" => Some((1, 3)), b"/dev/zero" => Some((1, 5)), b"/dev/full" => Some((1, 7)),
        b"/dev/mem" => Some((1, 1)), b"/dev/random" => Some((1, 8)), b"/dev/urandom" => Some((1, 9)),
        b"/dev/watchdog" | b"/dev/watchdog0" => Some((10, 130)),
        b"/dev/tty" => Some((5, 0)), b"/dev/console" => Some((5, 1)), b"/dev/fb0" => Some((29, 0)),
        _ => vt_number(path).map(|v| (4, v as u32)),
    }
}

/// One-shot module autoload for a number nobody serves (set by the kernel's kmod layer).
static AUTOLOAD: AtomicUsize = AtomicUsize::new(0);

/// Install the autoload hook `f(major, minor)`: load the module that declares this char number.
pub fn set_char_autoload(f: Option<fn(u32, u32) -> bool>) { AUTOLOAD.store(f.map_or(0, |f| f as usize), Ordering::Release); }

fn char_autoload(maj: u32, min: u32) -> bool {
    let p = AUTOLOAD.load(Ordering::Acquire);
    if p == 0 { return false; }
    let f: fn(u32, u32) -> bool = unsafe { core::mem::transmute(p) };
    f(maj, min)
}

/// Open the device `(is_blk, maj, min)` for `pid`, whichever node it was reached through:
/// device cgroup check by number, then the driver's open. No permission check here: the
/// filesystem that owns the node checked its mode.
pub fn dev_open(pid: u32, is_blk: bool, maj: u32, min: u32, flags: u32, via: Option<&[u8]>) -> Result<VnodeKind, i32> {
    if flags & O_PATH == 0 && sched::bpfcg::ATTACHED.load(Ordering::Acquire) != 0 {
        let acc = match flags & 3 { 0 => 2, 1 => 4, _ => 6 };
        if sched::bpfcg::dev_check(pid, is_blk, maj, min, acc).is_err() { return Err(-1); } // EPERM
    }
    dev_open_nocg(pid, is_blk, maj, min, flags, via)
}

/// [`dev_open`] when the caller already ran the device cgroup check (the path-based /dev
/// open does it before its own permission checks).
pub fn dev_open_nocg(pid: u32, is_blk: bool, maj: u32, min: u32, flags: u32, via: Option<&[u8]>) -> Result<VnodeKind, i32> {
    if is_blk {
        return match block::dev_for_rdev(maj, min) {
            Some(dev) => block_open(dev, flags, || block::dev_for_rdev(maj, min)),
            None => Err(-6), // ENXIO
        };
    }
    let mut retried = false;
    loop {
        let ops = tab().by_num.get(&(maj, min)).map(|e| e.ops);
        match ops {
            Some(Ops::Builtin(b)) => return builtin_open(b, pid, flags, via),
            Some(Ops::Port { port, dev_id, notify_open }) => return port_open(pid, port, dev_id, notify_open, flags),
            Some(Ops::Pending) | None => {
                if retried || !char_autoload(maj, min) { return Err(-6); }
                retried = true;
            }
        }
    }
}

/// A raw block device node (or `/dev/loop-control`); `lookup` is what found it (see `block::open_node`).
pub fn block_open(dev: u16, flags: u32, lookup: impl Fn() -> Option<u16>) -> Result<VnodeKind, i32> {
    block::open_node(dev, flags, lookup).ok_or(-6) // ENXIO
}

/// Every open of the multiplexor is a new pair; a devpts instance's ptmx allocates in that
/// instance's number space (`inst`).
pub fn ptmx_open(pid: u32, inst: u32, flags: u32) -> Result<VnodeKind, i32> {
    if inst != 0 && !xattr::may_access(&ptmx_meta(inst), &cred_of(pid), None, open_mask(flags)) {
        return Err(-13); // EACCES
    }
    match tty_server::pty::alloc_in(inst) {
        Ok(pair) => { pts_meta_init(pair, pid); Ok(VnodeKind::Pty { pair: pair as u16, is_master: true }) }
        // ENOSPC, as Linux's devpts answers at its pty limit.
        Err(e) => {
            if e == sched::share::Refused::Full { report_pool_full("pty", tty_server::pty::MAX_PTYS); }
            Err(-28)
        }
    }
}

fn builtin_open(b: Bi, pid: u32, flags: u32, via: Option<&[u8]>) -> Result<VnodeKind, i32> {
    Ok(match b {
        Bi::Null => VnodeKind::DevNull,
        Bi::Zero => VnodeKind::DevZero,
        Bi::Full => VnodeKind::DevFull,
        Bi::Mem => {
            // Linux open_port(): CAP_SYS_RAWIO in the initial namespace, else EPERM.
            if !sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_RAWIO) { return Err(-1); }
            VnodeKind::DevMem { pos: 0 }
        }
        Bi::Random | Bi::Urandom => VnodeKind::DevUrandom,
        Bi::Watchdog => {
            // Linux: root-only (0600). One opener (EBUSY); opening starts the watchdog.
            if !sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_ADMIN) { return Err(-13); }
            if let Err(e) = sched::wdtdev::open() { return Err(-e); }
            VnodeKind::DevWatchdog
        }
        Bi::Tty => {
            // The caller's controlling terminal: its pty slave under a terminal emulator,
            // the console object for a session whose ctty is the console. A daemon or
            // `setsid` child has none: ENXIO. O_PATH only names the node and succeeds.
            let sid = sched::current_sid();
            match tty_server::pty::ctty_for_sid(sid) {
                _ if flags & O_PATH != 0 => VnodeKind::DevStdio { target_fd: TTY_NODE_FD },
                Some(n) => {
                    if let Err(e) = tty_server::pty::slave_open(n) { return Err(e); }
                    VnodeKind::Pty { pair: n as u16, is_master: false }
                }
                None if tty_server::console_is_ctty_of(sid) => VnodeKind::DevStdio { target_fd: 0 },
                None => return Err(-6), // ENXIO
            }
        }
        // Always the machine console, never a pty.
        Bi::Console => VnodeKind::DevStdio { target_fd: 0 },
        Bi::Vt(vt) if vt >= 2 => {
            // VT 2..6 carries a text session of its own: the fd is that pty pair's slave.
            match tty_server::vt::session_open(vt as usize) {
                Ok(pair) => VnodeKind::Pty { pair: pair as u16, is_master: false },
                Err(e) => return Err(e),
            }
        }
        // A virtual console; `seen` is snapshotted at open so a fresh /dev/tty0 is not
        // immediately notification-readable.
        Bi::Vt(vt) => VnodeKind::DevVt { vt, seen: tty_server::vt::active() as u8 },
        Bi::Fb0 => VnodeKind::DevFb { pos: 0 },
        Bi::Ptmx => {
            let inst = via.and_then(ptmx_inst).unwrap_or(0);
            return ptmx_open(pid, inst, flags);
        }
        Bi::LoopControl => match block::dev_for_rdev(10, 237) {
            Some(dev) => block_open(dev, flags, || Some(dev))?,
            None => return Err(-6),
        },
    })
}

/// A port-backed device: claim the open identity, and for `notify_open` servers send the
/// driver's `->open` (VFS_OPEN {dev_id, flags, _, pid, open_id}), which may refuse (EBUSY).
/// A refused open never existed, so its identity is released without a VFS_CLOSE.
fn port_open(pid: u32, port: u32, dev_id: u32, notify_open: bool, flags: u32) -> Result<VnodeKind, i32> {
    let open_id = device_open_alloc();
    if open_id == 0 { return Err(-23); } // ENFILE
    if notify_open {
        let mut m = Message::empty();
        m.tag = VFS_OPEN;
        m.data[0..8].copy_from_slice(&(dev_id as u64).to_le_bytes());
        m.data[8..16].copy_from_slice(&(flags as u64).to_le_bytes());
        m.data[24..32].copy_from_slice(&(pid as u64).to_le_bytes());
        m.data[32..40].copy_from_slice(&(open_id as u64).to_le_bytes());
        let r = call_port(port, m);
        let rv = i64::from_le_bytes(r.data[0..8].try_into().unwrap_or([0u8; 8]));
        if rv < 0 {
            if let Some(i) = device_open_idx(open_id) { DEVICE_OPEN_REFS.lock()[i] = 0; }
            return Err(rv as i32);
        }
    }
    Ok(VnodeKind::DynamicDevice { port, dev_id, open_id })
}

/// `cdev.selftest=1`: register `n` dummy port devices `/dev/cdevself<i>` numbered 240:i, to prove
/// the table holds more than the 32 slots the old registry had (cdevtest `cdev_many`).
pub fn selftest_register(n: u32) {
    SELFTEST.store(true, Ordering::Release);
    for i in 0..n {
        let name: &'static str = alloc::boxed::Box::leak(alloc::format!("/dev/cdevself{}", i).into_boxed_str());
        add_port(name, 0, i, 240, i, false);
    }
}

/// Set by `selftest_register` (`cdev.selftest=1`): `/proc/sys/kernel/cdev_selftest` exists.
pub static SELFTEST: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Write to `/proc/sys/kernel/cdev_selftest` (`cdev.selftest=1` only): `+<path> <minor>` registers the port device
/// `<path>` as 241:<minor> (a device that appears on demand, like a hot-plugged input node), `-<minor>` unregisters it.
pub fn selftest_ctl(cmd: &[u8]) -> Result<(), i32> {
    let s = core::str::from_utf8(cmd).map_err(|_| -22)?.trim();
    let num = |t: &str| t.parse::<u32>().map_err(|_| -22);
    if let Some(r) = s.strip_prefix('+') {
        let (path, min) = r.rsplit_once(' ').ok_or(-22)?;
        if !path.starts_with("/dev/") { return Err(-22); }
        let name: &'static str = alloc::boxed::Box::leak(alloc::string::String::from(path).into_boxed_str());
        add_port(name, 0, num(min)?, 241, num(min)?, false);
        Ok(())
    } else if let Some(r) = s.strip_prefix('-') {
        if remove_port(0, num(r)?) { Ok(()) } else { Err(-2) }
    } else { Err(-22) }
}
