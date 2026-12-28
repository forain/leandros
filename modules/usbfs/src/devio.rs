//! usbfs core (docs/design lapfprint 4.1): one `/dev/bus/usb/BBB/DDD` node per device the class
//! registry hands to this catch-all driver, the USBDEVFS ioctls over `kapi_usb_*`, URBs run on a
//! kernel thread each. Shared by modules/usbfs (=m) and the kernel (=y); `crate::kenv` and
//! `crate::ulog!` are the seam.
use alloc::collections::VecDeque;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use kmod_abi::{KUsbDevInfo, KUsbIf, KUsbSetup, KmodDevId, BUS_USB};
use kmod_fs::abi::{KChrOps, CHR_KEYED_POLL};
use spin::Mutex;

use super::kenv::{sched::kthread, sys_common as sc, sys_fsk, usb};

const USB_MAJOR: u32 = 189;
const ENOENT: i64 = -2;
const ENODEV: i64 = -19;
const EINTR: i64 = -4;
const EINVAL: i64 = -22;
const EBUSY: i64 = -16;
const EAGAIN: i64 = -11;
const ENOMEM: i64 = -12;
const ENOTTY: i64 = -25;
const ENODATA: i64 = -61;
const MAX_XFER: usize = 1 << 20;
/// Per-description cap on URB memory (Linux usbfs_memory_mb = 16): data plus a fixed overhead per URB.
const MEM_CAP: usize = 16 << 20;
const URB_OVERHEAD: usize = 256;
/// Most endpoint workers alive at once (one per active endpoint queue).
const MAX_WORKERS: usize = 32;
/// OUT transfers go in pieces of this many bytes (a multiple of every bulk max packet size).
const OUT_CHUNK: usize = 16 * 1024;
/// Longest wait for one piece once data flows, and the bound on an unbounded OUT piece.
const PIECE_MS: u32 = 10_000;

// ioctl numbers (linux/usbdevice_fs.h, LP64)
const U_CONTROL: u32 = 0xC018_5500;
const U_BULK: u32 = 0xC018_5502;
const U_RESETEP: u32 = 0x8004_5503;
const U_SETINTERFACE: u32 = 0x8008_5504;
const U_SETCONFIGURATION: u32 = 0x8004_5505;
const U_GETDRIVER: u32 = 0x4104_5508;
const U_SUBMITURB: u32 = 0x8038_550A;
const U_DISCARDURB: u32 = 0x0000_550B;
const U_REAPURB: u32 = 0x4008_550C;
const U_REAPURBNDELAY: u32 = 0x4008_550D;
const U_CLAIMINTERFACE: u32 = 0x8004_550F;
const U_RELEASEINTERFACE: u32 = 0x8004_5510;
const U_CONNECTINFO: u32 = 0x4008_5511;
const U_IOCTL: u32 = 0xC010_5512;
const U_RESET: u32 = 0x0000_5514;
const U_CLEAR_HALT: u32 = 0x8004_5515;
const U_DISCONNECT: u32 = 0x0000_5516;
const U_CONNECT: u32 = 0x0000_5517;
const U_GET_CAPABILITIES: u32 = 0x8004_551A;
const U_DISCONNECT_CLAIM: u32 = 0x8108_551B;
const U_DROP_PRIVILEGES: u32 = 0x4004_551E;
const U_GET_SPEED: u32 = 0x0000_551F;

const CAP_NO_PACKET_SIZE_LIM: u32 = 0x08;
const CAP_REAP_AFTER_DISCONNECT: u32 = 0x20;

const URB_INTERRUPT: u8 = 1;
const URB_CONTROL: u8 = 2;
const URB_BULK: u8 = 3;

const POLLOUT: u32 = 0x4;
const POLLERR: u32 = 0x8;
const POLLHUP: u32 = 0x10;
const POLLWRNORM: u32 = 0x100;

/// One URB: submitted by SUBMITURB, run by its own kernel thread, handed back by REAPURB.
struct Urb {
    uptr: usize,
    kind: u8,
    ep: u8,
    /// Control: 8 setup bytes then the data stage. Others: the data.
    buf: Mutex<Vec<u8>>,
    /// Not 0: end the URB with this status (discarded, or its alternate setting is replaced).
    stop: AtomicI32,
    done: AtomicBool,
    status: AtomicI32,
    actual: AtomicUsize,
    /// Memory charged to the description until the URB is reaped.
    cost: usize,
}

/// FIFO of URBs for one endpoint (control URBs share endpoint 0), run in submission order by one worker.
struct EpQ {
    ep: u8,
    q: Mutex<VecDeque<(Arc<Open>, Arc<Urb>)>>,
    running: AtomicBool,
}

struct OpenState {
    pos: usize,
    claimed: Vec<(u8, u8)>, // (interface, current alternate setting)
    pending: Vec<Arc<Urb>>,
    completed: VecDeque<Arc<Urb>>,
    /// How many were ever completed: the edge counter of the poll.
    done: u64,
    /// Bytes charged by pending + completed-unreaped URBs.
    mem: usize,
}

struct Open { id: u32, st: Mutex<OpenState> }

struct Dev {
    handle: u64,
    chr: AtomicI64,
    info: KUsbDevInfo,
    /// Device descriptor followed by the active configuration descriptor (what `read()` returns).
    desc: Vec<u8>,
    cfg: Vec<u8>,
    gone: AtomicBool,
    /// Set after `gone`, once every URB pending at the unplug has completed: poll says HUP and reaping ENODEV only then.
    /// A program that sees the HUP finds its URBs, as on Linux.
    flushed: AtomicBool,
    opens: Mutex<Vec<Arc<Open>>>,
    /// Endpoints with a transfer in flight (bit = number | 16 for IN): one transfer per endpoint.
    ep_busy: Mutex<u32>,
    /// Endpoints whose alternate setting is being replaced: a transfer in flight ends.
    ep_reset: AtomicU32,
    epq: Mutex<Vec<Arc<EpQ>>>,
}

static DEVS: Mutex<Vec<Arc<Dev>>> = Mutex::new(Vec::new());
static REG: AtomicBool = AtomicBool::new(false);
/// Endpoint workers alive; unload waits for zero so no thread runs in freed module code.
static LIVE: AtomicUsize = AtomicUsize::new(0);

fn dev_of(ctx: usize) -> &'static Dev { unsafe { &*(ctx as *const Dev) } }

fn open_of(d: &Dev, id: u32) -> Option<Arc<Open>> { d.opens.lock().iter().find(|o| o.id == id).cloned() }

fn ep_bit(ep: u8) -> u32 { 1 << ((ep & 0x0f) as u32 | if ep & 0x80 != 0 { 16 } else { 0 }) }

fn ep_lock(d: &Dev, ep: u8) -> bool {
    let b = ep_bit(ep);
    loop {
        if d.gone.load(Ordering::Acquire) { return false; }
        { let mut m = d.ep_busy.lock(); if *m & b == 0 { *m |= b; return true; } }
        kthread::msleep(1);
    }
}
/// [`ep_lock`] for a system call that may give up: a URB on the endpoint can hold it for ever, and only the
/// close in the process's exit ends that one. `Err` = the errno.
fn ep_lock_user(d: &Dev, ep: u8) -> Result<(), i64> {
    let b = ep_bit(ep);
    loop {
        if d.gone.load(Ordering::Acquire) { return Err(ENODEV); }
        { let mut m = d.ep_busy.lock(); if *m & b == 0 { *m |= b; return Ok(()); } }
        if killed() { return Err(EINTR); }
        kthread::msleep(1);
    }
}
/// The calling process is ending.
fn killed() -> bool { unsafe { sys_fsk::kapi_fs_dying() != 0 } }
fn ep_unlock(d: &Dev, ep: u8) { *d.ep_busy.lock() &= !ep_bit(ep); }

/// Whether `ep` belongs to an interface `o` claimed (in its current alternate setting).
fn ep_claimed(d: &Dev, o: &Open, ep: u8) -> bool {
    let st = o.st.lock();
    st.claimed.iter().any(|&(i, a)| eps_of(&d.cfg, i, a).iter().any(|&(e, _)| e == ep))
}

/// (address, attributes) of every endpoint of interface `iface` alternate `alt`.
fn eps_of(cfg: &[u8], iface: u8, alt: u8) -> Vec<(u8, u8)> {
    let mut out = Vec::new();
    let (mut i, mut inside) = (0usize, false);
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { break; }
        let b = &cfg[i..i + len];
        match b[1] {
            0x04 if len >= 9 => inside = b[2] == iface && b[3] == alt,
            0x05 if inside && len >= 7 => out.push((b[2], b[3])),
            _ => {}
        }
        i += len;
    }
    out
}

/// The address of every endpoint descriptor, in all interfaces and alternate settings.
fn each_ep(cfg: &[u8], mut f: impl FnMut(u8)) {
    let mut i = 0usize;
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { break; }
        if cfg[i + 1] == 0x05 && len >= 7 { f(cfg[i + 2]); }
        i += len;
    }
}

fn has_iface(cfg: &[u8], iface: u8) -> bool {
    let mut i = 0usize;
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { break; }
        if cfg[i + 1] == 4 && len >= 9 && cfg[i + 2] == iface { return true; }
        i += len;
    }
    false
}

fn wake(o: &Open) { unsafe { sys_fsk::kapi_chrdev_wake(o.id) } }

// ── class driver ────────────────────────────────────────────────────────────────────────────

const IDS: [KmodDevId; 1] = [KmodDevId { bus: BUS_USB, a: 0xffff, b: 0xffff, c: 0, class: 0, class_mask: 0 }];

static CHR_OPS: KChrOps = KChrOps {
    size: core::mem::size_of::<KChrOps>() as u32, flags: CHR_KEYED_POLL,
    open: Some(c_open), read: Some(c_read), write: None, poll: Some(c_poll), close: Some(c_close),
    ioctl: Some(c_ioctl),
};

extern "C" fn probe(intf: *const KUsbIf, _ctx: usize) -> i32 {
    let i = unsafe { &*intf };
    let h = i.handle;
    let Ok(info) = usb::dev_info(h) else { return -19 };
    let mut dd = [0u8; 18];
    let setup = KUsbSetup { request_type: 0x80, request: 6, value: 0x0100, index: 0, length: 18 };
    match usb::ctrl(h, &setup, &mut dd, 1000) { Ok(18) => {} _ => return -5 }
    let Ok(cfg) = usb::config_descriptor(h) else { return -5 };
    let mut desc = dd.to_vec();
    desc[17] = 1; // only the active configuration is exposed
    let devnum = if info.devnum != 0 { info.devnum } else { info.slot };
    let info = KUsbDevInfo { devnum, ..info };
    let dev = Arc::new(Dev {
        handle: h, chr: AtomicI64::new(0), info, desc, cfg, gone: AtomicBool::new(false), flushed: AtomicBool::new(false),
        opens: Mutex::new(Vec::new()), ep_busy: Mutex::new(0), ep_reset: AtomicU32::new(0), epq: Mutex::new(Vec::new()),
    });
    let name = format!("bus/usb/{:03}/{:03}", info.bus, devnum);
    let minor = (info.bus.max(1) as u32 - 1) * 128 + (devnum.max(1) as u32 - 1);
    let ctx = Arc::as_ptr(&dev) as usize;
    DEVS.lock().push(dev.clone());
    let r = unsafe { sys_fsk::kapi_chrdev_register(super::kenv::owner(), USB_MAJOR, minor, name.as_ptr(), name.len(), &CHR_OPS, ctx) };
    if r <= 0 {
        DEVS.lock().retain(|d| !Arc::ptr_eq(d, &dev));
        ulog!("usbfs: /dev/{} register failed {}", name, r);
        return if r < 0 { r as i32 } else { -5 };
    }
    dev.chr.store(r, Ordering::Release);
    ulog!("usbfs: {:04x}:{:04x} at /dev/{}", i.vid, i.pid, name);
    0
}

extern "C" fn detach(handle: u64, _ctx: usize) {
    let Some(d) = DEVS.lock().iter().find(|d| d.handle == handle).cloned() else { return };
    d.gone.store(true, Ordering::Release);
    let chr = d.chr.load(Ordering::Acquire);
    // The workers may take a while to notice (a pending IN sleeps up to 40 ms between two tries): complete their URBs here.
    for o in d.opens.lock().iter() {
        let mut st = o.st.lock();
        for u in core::mem::take(&mut st.pending) {
            u.stop.store(ENODEV as i32, Ordering::Release);
            complete(&mut st, u, ENODEV as i32, 0);
        }
    }
    d.flushed.store(true, Ordering::Release);
    for o in d.opens.lock().iter() { wake(o); }
    if chr > 0 {
        unsafe { sys_fsk::kapi_chrdev_hide(chr); }
        retire(&d);
    }
}

/// Mark every pending URB of every description cancelled (workers notice within a slice).
fn cancel_all(d: &Dev) {
    for o in d.opens.lock().iter() {
        for u in o.st.lock().pending.iter() { u.stop.store(-2, Ordering::Release); }
    }
}

/// Unregister a gone device once no description is open; the last close calls it again.
fn retire(d: &Arc<Dev>) {
    if !d.gone.load(Ordering::Acquire) || !d.opens.lock().is_empty() { return; }
    let chr = d.chr.swap(0, Ordering::AcqRel);
    if chr > 0 && unsafe { sys_fsk::kapi_chrdev_unregister(chr) } == 0 {
        DEVS.lock().retain(|x| !Arc::ptr_eq(x, d));
    } else if chr > 0 {
        d.chr.store(chr, Ordering::Release);
    }
}

pub fn init() -> i32 {
    if let Err(e) = usb::class_register(&IDS, probe, Some(detach), 0) { return e; }
    REG.store(true, Ordering::Release);
    0
}

#[allow(dead_code)] // unload: only the =m build has one
pub fn exit() {
    // Unload runs with no open description (the character devices keep the module busy). The class
    // teardown has already detached every claimed function; drop what is left of their nodes.
    let devs: Vec<Arc<Dev>> = core::mem::take(&mut *DEVS.lock());
    for d in devs {
        d.gone.store(true, Ordering::Release);
        cancel_all(&d);
        let chr = d.chr.swap(0, Ordering::AcqRel);
        if chr > 0 { unsafe { sys_fsk::kapi_chrdev_unregister(chr); } }
    }
    // URB workers of descriptions closed earlier may still be unwinding: wait for every one to leave
    // this code before the module is freed (they all end within a slice once cancelled or gone).
    let mut waited = 0u32;
    while LIVE.load(Ordering::Acquire) != 0 && waited < 6000 { kthread::msleep(5); waited += 5; }
    if LIVE.load(Ordering::Acquire) != 0 { ulog!("usbfs: {} URB workers still live at unload", LIVE.load(Ordering::Acquire)); }
    kthread::msleep(20); // let the last worker return through its trampoline
}

// ── file operations ─────────────────────────────────────────────────────────────────────────

extern "C" fn c_open(ctx: usize, id: u32, _pid: u32) -> i32 {
    let d = dev_of(ctx);
    if d.gone.load(Ordering::Acquire) { return ENODEV as i32; }
    d.opens.lock().push(Arc::new(Open { id, st: Mutex::new(OpenState {
        pos: 0, claimed: Vec::new(), pending: Vec::new(), completed: VecDeque::new(), done: 0, mem: 0 }) }));
    0
}

extern "C" fn c_close(ctx: usize, id: u32) {
    let d = dev_of(ctx);
    if let Some(o) = open_of(d, id) {
        let ifaces: Vec<u8> = {
            let mut st = o.st.lock();
            for u in st.pending.iter() { u.stop.store(-2, Ordering::Release); }
            st.completed.clear();
            st.claimed.iter().map(|c| c.0).collect()
        };
        for i in ifaces { release(d, &o, i); }
        d.opens.lock().retain(|x| x.id != id);
    }
    let me = DEVS.lock().iter().find(|x| core::ptr::eq(Arc::as_ptr(x), d)).cloned();
    if let Some(me) = me { retire(&me); }
}

extern "C" fn c_read(ctx: usize, id: u32, buf: *mut u8, count: usize) -> i64 {
    let d = dev_of(ctx);
    let Some(o) = open_of(d, id) else { return ENODEV };
    let mut st = o.st.lock();
    let total = d.desc.len() + d.cfg.len();
    if st.pos >= total { return 0; }
    let n = count.min(total - st.pos);
    let mut tmp = Vec::with_capacity(n);
    for k in st.pos..st.pos + n { tmp.push(if k < d.desc.len() { d.desc[k] } else { d.cfg[k - d.desc.len()] }); }
    if sc::copy_to_user(buf as usize, &tmp).is_err() { return -14; }
    st.pos += n;
    n as i64
}

extern "C" fn c_poll(ctx: usize, id: u32, seq: *mut u64) -> u32 {
    let d = dev_of(ctx);
    // Before the list: with the HUP, everything that was pending is in it.
    let hup = d.flushed.load(Ordering::Acquire);
    let mut ev = 0;
    if let Some(o) = open_of(d, id) {
        let st = o.st.lock();
        if !st.completed.is_empty() { ev |= POLLOUT | POLLWRNORM; }
        unsafe { *seq = st.done << 1 | hup as u64; }
    }
    if hup { ev |= POLLERR | POLLHUP; }
    ev
}

fn user_u32(a: usize) -> Result<u32, i64> {
    let mut b = [0u8; 4];
    sc::copy_from_user(&mut b, a).map_err(|e| e as i64)?;
    Ok(u32::from_le_bytes(b))
}
fn rd<const N: usize>(a: usize) -> Result<[u8; N], i64> {
    let mut b = [0u8; N];
    sc::copy_from_user(&mut b, a).map_err(|e| e as i64)?;
    Ok(b)
}
fn g32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn g16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn g64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }
fn put(a: usize, b: &[u8]) -> i64 { if sc::copy_to_user(a, b).is_err() { -14 } else { 0 } }

fn linux_speed(x: u8) -> i64 { match x { 1 => 2, 2 => 1, 3 => 3, 4 => 5, 5 => 6, _ => 0 } }

extern "C" fn c_ioctl(ctx: usize, id: u32, cmd: u32, arg: usize, _pid: u32) -> i64 {
    let d = dev_of(ctx);
    let Some(o) = open_of(d, id) else { return ENODEV };
    // Capabilities and connect info answer even after unplug (libusb asks late); everything else is ENODEV.
    if d.gone.load(Ordering::Acquire) && !matches!(cmd, U_GET_CAPABILITIES | U_REAPURB | U_REAPURBNDELAY | U_DISCARDURB) {
        return ENODEV;
    }
    match cmd {
        U_GET_CAPABILITIES => put(arg, &(CAP_NO_PACKET_SIZE_LIM | CAP_REAP_AFTER_DISCONNECT).to_le_bytes()),
        U_GET_SPEED => linux_speed(d.info.speed),
        U_CONNECTINFO => {
            let mut b = [0u8; 8];
            b[..4].copy_from_slice(&(d.info.devnum as u32).to_le_bytes());
            b[4] = (d.info.speed == 2) as u8;
            put(arg, &b)
        }
        U_CLAIMINTERFACE => match user_u32(arg) { Ok(i) => claim(d, &o, i as u8), Err(e) => e },
        U_DISCONNECT_CLAIM => match rd::<8>(arg) { Ok(b) => claim(d, &o, g32(&b, 0) as u8), Err(e) => e },
        U_RELEASEINTERFACE => match user_u32(arg) { Ok(i) => release(d, &o, i as u8), Err(e) => e },
        U_SETINTERFACE => match rd::<8>(arg) {
            Ok(b) => {
                let (i, a) = (g32(&b, 0) as u8, g32(&b, 4) as u8);
                if claimed_alt(&o, i).is_none() { return EINVAL; }
                if eps_of(&d.cfg, i, a).is_empty() && !alt_exists(&d.cfg, i, a) { return EINVAL; }
                set_iface(d, &o, i, a)
            }
            Err(e) => e,
        },
        U_SETCONFIGURATION => match user_u32(arg) { Ok(v) => if v as u8 == d.info.config_value { 0 } else { EINVAL }, Err(e) => e },
        U_GETDRIVER => ENODATA,
        U_IOCTL => match rd::<16>(arg) {
            Ok(b) => match g32(&b, 4) { U_DISCONNECT => ENODATA, U_CONNECT => ENODATA, _ => ENOTTY },
            Err(e) => e,
        },
        U_RESET => reset(d),
        U_DROP_PRIVILEGES => 0,
        U_RESETEP | U_CLEAR_HALT => match user_u32(arg) {
            Ok(e) => {
                let ep = e as u8;
                if !ep_claimed(d, &o, ep) { return EINVAL; }
                if let Err(e) = ep_lock_user(d, 0) { return e; }
                let r = usb::ep_clear_halt(d.handle, ep);
                ep_unlock(d, 0);
                match r { Ok(()) => 0, Err(e) => e as i64 }
            }
            Err(e) => e,
        },
        U_CONTROL => ioctl_control(d, &o, arg),
        U_BULK => ioctl_bulk(d, &o, arg),
        U_SUBMITURB => submit(d, &o, arg),
        U_DISCARDURB => {
            let st = o.st.lock();
            match st.pending.iter().find(|u| u.uptr == arg) {
                Some(u) => { u.stop.store(-2, Ordering::Release); 0 }
                None => EINVAL,
            }
        }
        U_REAPURB | U_REAPURBNDELAY => reap(d, &o, arg, cmd == U_REAPURB),
        _ => ENOTTY,
    }
}

fn alt_exists(cfg: &[u8], iface: u8, alt: u8) -> bool {
    let mut i = 0usize;
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { break; }
        if cfg[i + 1] == 4 && len >= 9 && cfg[i + 2] == iface && cfg[i + 3] == alt { return true; }
        i += len;
    }
    false
}

/// The bit of `Dev::ep_busy` that no endpoint has (0x80 is none): changes of claims and alternate settings
/// run one at a time.
const SETTINGS: u8 = 0x80;

/// SETINTERFACE of an interface that `o` claimed.
fn set_iface(d: &Dev, o: &Open, iface: u8, alt: u8) -> i64 {
    if !ep_lock(d, SETTINGS) { return ENODEV; }
    // Another thread of the caller may have released it while this one waited.
    let r = if claimed_alt(o, iface).is_none() { EINVAL } else { change_alt(d, o, iface, alt) };
    ep_unlock(d, SETTINGS);
    r
}

/// Give `iface` up. The next owner starts with setting 0, so the claim lasts until the device has it.
fn release(d: &Dev, o: &Open, iface: u8) -> i64 {
    let there = ep_lock(d, SETTINGS);
    let had = claimed_alt(o, iface);
    if there && had.is_some_and(|a| a != 0) { change_alt(d, o, iface, 0); }
    o.st.lock().claimed.retain(|c| c.0 != iface);
    if there { ep_unlock(d, SETTINGS); }
    if had.is_some() { 0 } else { EINVAL }
}

fn claimed_alt(o: &Open, iface: u8) -> Option<u8> { o.st.lock().claimed.iter().find(|c| c.0 == iface).map(|c| c.1) }

/// End the transfers on every endpoint of the interface and replace the endpoints of the old alternate setting
/// with those of `alt`. `SETTINGS` is held.
fn change_alt(d: &Dev, o: &Open, iface: u8, alt: u8) -> i64 {
    let mut eps: Vec<u8> = Vec::new();
    for a in 0..=255u8 {
        for (e, _) in eps_of(&d.cfg, iface, a) { if e & 0x0f != 0 && !eps.contains(&e) { eps.push(e); } }
    }
    eps.sort_unstable();
    let mask = eps.iter().fold(0u32, |m, &e| m | ep_bit(e));
    for p in d.opens.lock().iter() {
        for u in p.st.lock().pending.iter() {
            if u.kind != URB_CONTROL && mask & ep_bit(u.ep) != 0 {
                let _ = u.stop.compare_exchange(0, -108, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }
    d.ep_reset.store(mask, Ordering::Release);
    let n = eps.iter().take_while(|&&e| ep_lock(d, e)).count();
    d.ep_reset.store(0, Ordering::Release);
    // Endpoint 0 last: whoever holds it waits for no other endpoint.
    let r = if n < eps.len() || !ep_lock(d, 0) { ENODEV } else {
        let r = usb::ep_config(d.handle, iface, alt, true);
        ep_unlock(d, 0);
        match r {
            // Before the endpoints are free again: a transfer goes by the setting it finds here (`ep_mps`).
            Ok(()) => { for c in o.st.lock().claimed.iter_mut() { if c.0 == iface { c.1 = alt; } } 0 }
            Err(e) => e as i64,
        }
    };
    for &e in &eps[..n] { ep_unlock(d, e); }
    r
}

/// USBDEVFS_RESET. Every URB of every description ends, with the status Linux gives it: ENOENT when it is on an endpoint of
/// an interface (`usb_kill_urb`), ESHUTDOWN on endpoint 0. Claims and alternate settings stay, node and device number too.
fn reset(d: &Dev) -> i64 {
    if let Err(e) = ep_lock_user(d, SETTINGS) { return e; }
    let mut eps: Vec<u8> = Vec::new();
    each_ep(&d.cfg, |e| if e & 0x0f != 0 && !eps.contains(&e) { eps.push(e); });
    eps.sort_unstable();
    for p in d.opens.lock().iter() {
        for u in p.st.lock().pending.iter() {
            let s = if u.kind == URB_CONTROL { -108 } else { -2 };
            let _ = u.stop.compare_exchange(0, s, Ordering::AcqRel, Ordering::Acquire);
        }
    }
    d.ep_reset.store(eps.iter().fold(0u32, |m, &e| m | ep_bit(e)), Ordering::Release);
    let n = eps.iter().take_while(|&&e| ep_lock(d, e)).count();
    d.ep_reset.store(0, Ordering::Release);
    // Endpoint 0 last, as in `change_alt`. It is held until the endpoints are back: nobody meets a half configured device.
    let r = if n < eps.len() || !ep_lock(d, 0) { ENODEV } else {
        let r = usb::reset(d.handle).and_then(|()| {
            let claims: Vec<(u8, u8)> = d.opens.lock().iter().flat_map(|o| o.st.lock().claimed.clone()).collect();
            // The device is back in setting 0: this also sends SET_INTERFACE for another one.
            claims.iter().try_for_each(|&(i, a)| usb::ep_config(d.handle, i, a, false))
        });
        ep_unlock(d, 0);
        match r { Ok(()) => 0, Err(e) => e as i64 }
    };
    for &e in &eps[..n] { ep_unlock(d, e); }
    ep_unlock(d, SETTINGS);
    r
}

fn claim(d: &Dev, o: &Open, iface: u8) -> i64 {
    if !has_iface(&d.cfg, iface) { return ENOENT; }
    if !ep_lock(d, SETTINGS) { return ENODEV; }
    let r = claim_locked(d, o, iface);
    ep_unlock(d, SETTINGS);
    r
}

fn claim_locked(d: &Dev, o: &Open, iface: u8) -> i64 {
    for p in d.opens.lock().iter() {
        if claimed_alt(p, iface).is_some() { return if p.id == o.id { 0 } else { EBUSY }; }
    }
    if let Err(e) = usb::ep_config(d.handle, iface, 0, false) { return e as i64; }
    o.st.lock().claimed.push((iface, 0));
    0
}

fn errno_of(e: i32) -> i64 { e as i64 }

fn ioctl_control(d: &Dev, _o: &Open, arg: usize) -> i64 {
    let Ok(b) = rd::<24>(arg) else { return -14 };
    let (rt, rq, v, ix, len, to, data) = (b[0], b[1], g16(&b, 2), g16(&b, 4), g16(&b, 6) as usize, g32(&b, 8), g64(&b, 16) as usize);
    let mut buf = vec![0u8; len];
    if rt & 0x80 == 0 && len != 0 { if let Err(e) = sc::copy_from_user(&mut buf, data) { return e as i64; } }
    let setup = KUsbSetup { request_type: rt, request: rq, value: v, index: ix, length: len as u16 };
    if let Err(e) = ep_lock_user(d, 0) { return e; }
    let r = usb::ctrl(d.handle, &setup, &mut buf, if to == 0 { 5000 } else { to.min(PIECE_MS * 3) });
    ep_unlock(d, 0);
    match r {
        Ok(n) => {
            if rt & 0x80 != 0 && n != 0 { let r = put(data, &buf[..n.min(len)]); if r != 0 { return r; } }
            n as i64
        }
        Err(e) => errno_of(e),
    }
}

fn ioctl_bulk(d: &Dev, o: &Open, arg: usize) -> i64 {
    let Ok(b) = rd::<24>(arg) else { return -14 };
    let (ep, len, to, data) = (g32(&b, 0) as u8, g32(&b, 4) as usize, g32(&b, 8), g64(&b, 16) as usize);
    if len > MAX_XFER || !ep_claimed(d, o, ep) { return EINVAL; }
    let mut buf = vec![0u8; len];
    if ep & 0x80 == 0 && len != 0 { if let Err(e) = sc::copy_from_user(&mut buf, data) { return e as i64; } }
    if let Err(e) = ep_lock_user(d, ep) { return e; }
    let r = run_xfer(d, ep, &mut buf, if to == 0 { u32::MAX } else { to }, None);
    ep_unlock(d, ep);
    match r {
        Ok(n) => {
            if ep & 0x80 != 0 && n != 0 { let r = put(data, &buf[..n]); if r != 0 { return r; } }
            n as i64
        }
        Err(e) => e as i64,
    }
}

/// Max packet size of endpoint `ep` in the setting the device has now (the caller holds `ep`, so that stays):
/// the one its interface was claimed with, else setting 0. 64 when unknown.
fn ep_mps(d: &Dev, ep: u8) -> usize {
    let claims: Vec<(u8, u8)> = d.opens.lock().iter().flat_map(|o| o.st.lock().claimed.clone()).collect();
    let alt = |iface: u8| claims.iter().find(|c| c.0 == iface).map_or(0, |c| c.1);
    let (mut i, mut inside) = (0usize, false);
    while i + 2 <= d.cfg.len() {
        let len = d.cfg[i] as usize;
        if len < 2 || i + len > d.cfg.len() { break; }
        let b = &d.cfg[i..i + len];
        match b[1] {
            0x04 if len >= 9 => inside = b[3] == alt(b[2]),
            0x05 if inside && len >= 7 && b[2] == ep => match (g16(b, 4) & 0x7ff) as usize { 0 => {} n => return n },
            _ => {}
        }
        i += len;
    }
    64
}

fn xfer_stop(d: &Dev, ep: u8, stop: Option<&AtomicI32>) -> Option<i32> {
    if d.gone.load(Ordering::Acquire) { return Some(-19); }
    if stop.is_none() && killed() { return Some(EINTR as i32); }
    let s = stop.map_or(0, |c| c.load(Ordering::Acquire));
    if s != 0 { return Some(s); }
    if d.ep_reset.load(Ordering::Acquire) & ep_bit(ep) != 0 { return Some(-108); }
    if kthread::should_stop() { return Some(-108); }
    None
}

/// One transfer with a total timeout in ms (`u32::MAX` = none). An unplug, a cancel, a module unload or the
/// kill of the caller (`stop` = None: a system call) ends it promptly, with nothing left on the controller. IN: the controller code waits by spinning, so the wait for the first packet is
/// 1 ms slices with a growing sleep between (a pending IN is NAKed by the device meanwhile; one packet
/// is atomic, so nothing is lost across slices); once a packet arrives the rest is read in larger
/// pieces into the same buffer, so partial data is kept. OUT goes in `OUT_CHUNK` pieces.
fn run_xfer(d: &Dev, ep: u8, buf: &mut [u8], total_ms: u32, stop: Option<&AtomicI32>) -> Result<usize, i32> {
    let len = buf.len();
    let mut done = 0usize;
    if ep & 0x80 == 0 {
        loop {
            if let Some(e) = xfer_stop(d, ep, stop) { return Err(e); }
            let n = (len - done).min(OUT_CHUNK);
            let to = if total_ms == u32::MAX { PIECE_MS } else { total_ms.max(1) };
            let k = usb::xfer(d.handle, ep, &mut buf[done..done + n], to)?;
            done += k;
            if k < n || done >= len { return Ok(done); }
        }
    }
    let mps = ep_mps(d, ep);
    let mut waited = 0u64; // ms spent waiting without data
    let mut nap = 2u64;
    loop {
        if let Some(e) = xfer_stop(d, ep, stop) { return Err(e); }
        let flowing = done > 0;
        let want = if flowing { (len - done).min(OUT_CHUNK) } else { len.min(mps) };
        let slice = if flowing { if total_ms == u32::MAX { PIECE_MS } else { total_ms.max(1) } } else { 1 };
        match usb::xfer(d.handle, ep, &mut buf[done..done + want], slice) {
            Ok(n) => {
                done += n; waited = 0; nap = 2;
                if n < want || done >= len { return Ok(done); }
            }
            Err(-110) if !flowing => {
                if total_ms != u32::MAX && waited >= total_ms as u64 { return Err(-110); }
                kthread::msleep(nap);
                waited += 1 + nap;
                nap = (nap * 2).min(40);
            }
            Err(e) => return Err(e),
        }
    }
}

// ── URBs ────────────────────────────────────────────────────────────────────────────────────

fn submit(d: &Dev, o: &Arc<Open>, arg: usize) -> i64 {
    let Ok(b) = rd::<56>(arg) else { return -14 };
    let (kind, ep, blen, ubuf) = (b[0], b[1], g32(&b, 24) as usize, g64(&b, 16) as usize);
    if blen > MAX_XFER { return EINVAL; }
    let mut buf = vec![0u8; blen];
    match kind {
        URB_CONTROL => {
            if blen < 8 { return EINVAL; }
            if let Err(e) = sc::copy_from_user(&mut buf, ubuf) { return e as i64; }
            let l = g16(&buf, 6) as usize;
            if l != blen - 8 { return EINVAL; }
        }
        URB_BULK | URB_INTERRUPT => {
            if !ep_claimed(d, o, ep) { return ENOENT; }
            if ep & 0x80 == 0 && blen != 0 { if let Err(e) = sc::copy_from_user(&mut buf, ubuf) { return e as i64; } }
        }
        _ => return EINVAL, // isochronous: not supported here
    }
    let cost = blen + URB_OVERHEAD;
    let u = Arc::new(Urb { uptr: arg, kind, ep, buf: Mutex::new(buf), stop: AtomicI32::new(0),
                           done: AtomicBool::new(false), status: AtomicI32::new(0), actual: AtomicUsize::new(0), cost });
    let Some(dd) = find_dev(d) else { return ENODEV };
    {
        let mut st = o.st.lock();
        // Under the lock: `detach` has not gone through this list yet, or the device counts as gone here.
        if d.gone.load(Ordering::Acquire) { return ENODEV; }
        if st.pending.iter().any(|p| p.uptr == arg) || st.completed.iter().any(|p| p.uptr == arg) { return EINVAL; }
        if st.mem + cost > MEM_CAP { return ENOMEM; }
        st.mem += cost;
        st.pending.push(u.clone());
    }
    let key = if kind == URB_CONTROL { 0 } else { ep };
    let q = {
        let mut v = dd.epq.lock();
        match v.iter().find(|q| q.ep == key) {
            Some(q) => q.clone(),
            None => { let q = Arc::new(EpQ { ep: key, q: Mutex::new(VecDeque::new()), running: AtomicBool::new(false) }); v.push(q.clone()); q }
        }
    };
    q.q.lock().push_back((o.clone(), u.clone()));
    if q.running.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        let ok = LIVE.fetch_add(1, Ordering::AcqRel) < MAX_WORKERS && {
            let (d2, q2) = (dd.clone(), q.clone());
            kthread::spawn("usbfs-urb", move || worker(d2, q2)).is_some()
        };
        if !ok {
            LIVE.fetch_sub(1, Ordering::AcqRel);
            q.running.store(false, Ordering::Release);
            q.q.lock().retain(|(_, x)| !Arc::ptr_eq(x, &u));
            let mut st = o.st.lock();
            // Not there any more: an unplug completed it.
            let Some(i) = st.pending.iter().position(|p| Arc::ptr_eq(p, &u)) else { return 0 };
            st.pending.remove(i);
            st.mem -= cost;
            return ENOMEM;
        }
    }
    0
}

fn find_dev(d: &Dev) -> Option<Arc<Dev>> { DEVS.lock().iter().find(|x| core::ptr::eq(Arc::as_ptr(x), d)).cloned() }

/// The endpoint's worker: runs its queue front to back (completion order = submission order), exits
/// when the queue is empty. Drops its references before the `LIVE` count falls, so unload sees it gone.
fn worker(d: Arc<Dev>, q: Arc<EpQ>) {
    loop {
        let item = q.q.lock().pop_front();
        match item {
            Some((o, u)) => finish(&d, &o, &u),
            None => {
                q.running.store(false, Ordering::SeqCst);
                if q.q.lock().is_empty() { break; }
                if q.running.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() { break; }
            }
        }
    }
    drop(q);
    drop(d);
    LIVE.fetch_sub(1, Ordering::AcqRel);
}

fn finish(d: &Arc<Dev>, o: &Arc<Open>, u: &Arc<Urb>) {
    let (status, actual) = run_urb(d, u);
    {
        let mut st = o.st.lock();
        // Not there any more: an unplug completed it, or the description is closed.
        if let Some(i) = st.pending.iter().position(|p| Arc::ptr_eq(p, u)) {
            let p = st.pending.remove(i);
            complete(&mut st, p, status, actual);
        }
    }
    wake(o);
}

/// `u`, already off the pending list, can be reaped.
fn complete(st: &mut OpenState, u: Arc<Urb>, status: i32, actual: usize) {
    u.status.store(status, Ordering::Release);
    u.actual.store(actual, Ordering::Release);
    u.done.store(true, Ordering::Release);
    st.completed.push_back(u);
    st.done += 1;
}

fn run_urb(d: &Dev, u: &Urb) -> (i32, usize) {
    if d.gone.load(Ordering::Acquire) { return (-19, 0); }
    let stop = u.stop.load(Ordering::Acquire);
    if stop != 0 { return (stop, 0); }
    let mut buf = core::mem::take(&mut *u.buf.lock());
    let r: Result<usize, i32> = if u.kind == URB_CONTROL {
        let (rt, rq, v, ix, l) = (buf[0], buf[1], g16(&buf, 2), g16(&buf, 4), g16(&buf, 6));
        let setup = KUsbSetup { request_type: rt, request: rq, value: v, index: ix, length: l };
        if !ep_lock(d, 0) { Err(-19) } else {
            // A reset may have ended it while it waited.
            let r = match u.stop.load(Ordering::Acquire) {
                0 => usb::ctrl(d.handle, &setup, &mut buf[8..], 5000),
                s => Err(s),
            };
            ep_unlock(d, 0);
            r
        }
    } else if !ep_lock(d, u.ep) {
        Err(-19)
    } else {
        let r = run_xfer(d, u.ep, &mut buf, u32::MAX, Some(&u.stop));
        ep_unlock(d, u.ep);
        r
    };
    let out = match r {
        Ok(n) => (0, n),
        Err(-32) => (-32, 0),
        Err(-110) => (-110, 0),
        Err(e) => (e, 0),
    };
    *u.buf.lock() = buf;
    out
}

fn reap(d: &Dev, o: &Arc<Open>, arg: usize, block: bool) -> i64 {
    loop {
        let flushed = d.flushed.load(Ordering::Acquire); // before the list, as in `c_poll`
        let u = o.st.lock().completed.pop_front();
        if let Some(u) = u {
            { let mut st = o.st.lock(); st.mem = st.mem.saturating_sub(u.cost); }
            let status = u.status.load(Ordering::Acquire);
            let actual = u.actual.load(Ordering::Acquire);
            let b = u.buf.lock();
            let mut hdr = [0u8; 56];
            if let Ok(h) = rd::<56>(u.uptr) { hdr = h; }
            let ubuf = g64(&hdr, 16) as usize;
            if status == 0 && (u.ep & 0x80 != 0 || u.kind == URB_CONTROL) && actual != 0 {
                // IN data (control: after the 8 setup bytes) goes back to the caller's buffer now
                let (off, k) = if u.kind == URB_CONTROL { (8, actual.min(b.len().saturating_sub(8))) } else { (0, actual.min(b.len())) };
                let dst = ubuf + off;
                let r = put(dst, &b[off..off + k]);
                if r != 0 { return r; }
            }
            // status @4, actual_length @28 (data bytes only, also for control)
            let r1 = put(u.uptr + 4, &status.to_le_bytes());
            let r2 = put(u.uptr + 28, &(actual as i32).to_le_bytes());
            if r1 != 0 || r2 != 0 { return -14; }
            return put(arg, &(u.uptr as u64).to_le_bytes());
        }
        if flushed { return ENODEV; }
        if !block { return EAGAIN; }
        if unsafe { sys_fsk::kapi_has_signal() } != 0 { return -4; }
        kthread::msleep(2);
    }
}
