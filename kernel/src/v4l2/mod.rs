//! V4L2 (a child module of `syscall`, kept apart like `syncfile_ioctl`).
//!
//! One kernel port serves every V4L2/media node; the VFS tells the handler
//! which node by `dev_id`:
//!
//!   0  /dev/video0     UVC camera                      (`camera.rs`)
//!   1  /dev/video10    vdec-test, stateful decoder     (`m2m.rs` + `vdectest.rs`)
//!   2  /dev/video11    vdec-test, stateless decoder    (`m2m.rs` + `vdectest.rs`)
//!   3  /dev/media0     media controller of the vdec-test (`media.rs`)
//!   5  /dev/video19    rpi-hevc-dec, Pi 5 HEVC stateless decoder (`hevc.rs`, CONFIG_RPI_HEVC)
//!   6  /dev/media2     media controller of rpi-hevc-dec
//!   7  /dev/video20    rpi-hevc-stateful, Pi 5 HEVC stateful decoder (`hevc_stateful.rs`, CONFIG_RPI_HEVC)
//!   8  /dev/video12    vdec-test through the streaming-decoder hook
//!   9  /dev/video13    vdec-test with asynchronous job completion (`job_done`)
//!  10  /dev/media1    media controller of video10  (11: /dev/media3 of video12, 12: /dev/media4 of video13)
//!   4  request fds     MEDIA_IOC_REQUEST_ALLOC hands out opens of this
//!                      hidden node (`/dev/media-request`), one request each
//!
//! `m2m.rs` is the memory-to-memory framework (two queues per open, MPLANE and
//! single-plane buffer types, REQBUFS/CREATE_BUFS/QBUF/DQBUF/STREAMON/OFF,
//! EXPBUF, decoder commands, controls, selection, poll); `mem.rs` owns the
//! buffer memory (DRM dumb objects, so an exported dma-buf imports through
//! the existing DRM/v3d/virtio PRIME paths); `event.rs` is the per-open event
//! queue; `media.rs` the media controller and the request API. A real decoder
//! plugs into `m2m` by implementing `M2mDriver` and calling `m2m::register`.
//!
//! Structs follow linux/videodev2.h and linux/media.h on LP64 (both arches).

use super::*;

mod camera;
pub(crate) mod event;
pub(crate) mod m2m;
pub(crate) mod media;
pub(crate) mod mem;
mod vdectest;
#[cfg(all(any(feature = "drv-rpi-hevc", feature = "mod-rpi-hevc"), feature = "rpi5", target_arch = "aarch64"))]
pub(crate) mod hevc_core;
#[cfg(all(any(feature = "drv-rpi-hevc", feature = "mod-rpi-hevc"), feature = "rpi5", target_arch = "aarch64"))]
mod hevc;
#[cfg(all(any(feature = "drv-rpi-hevc", feature = "mod-rpi-hevc"), feature = "rpi5", target_arch = "aarch64"))]
mod hevc_stateful;

pub(crate) use camera::*;

use core::sync::atomic::AtomicU32;
use spin::Mutex;

pub const VIDEO_MAJOR: u32 = 81;
pub const MEDIA_MAJOR: u32 = 239;

pub(super) const DEV_CAM: u32 = 0;
pub(super) const DEV_VDEC: u32 = 1;
pub(super) const DEV_VDEC_SL: u32 = 2;
pub(super) const DEV_MEDIA: u32 = 3;
pub(super) const DEV_REQ: u32 = 4;
pub(super) const DEV_HEVC: u32 = 5;
pub(super) const DEV_MEDIA_HEVC: u32 = 6;
/// Node numbers of rpi-hevc-dec, /dev/video19 + /dev/media2 as on Raspberry Pi OS: the single source for the
/// registered paths' minors and for the media controller's topology.
pub(super) const HEVC_VIDEO_MINOR: u32 = 19;
pub(super) const HEVC_MEDIA_MINOR: u32 = 2;
/// /dev/video20, rpi-hevc-stateful decoder front-end (`hevc_stateful.rs`).
pub(super) const DEV_HEVC_SF: u32 = 7;
/// /dev/video12, vdec-test through the streaming-decoder hook.
pub(super) const DEV_VDEC_SS: u32 = 8;
/// /dev/video13, vdec-test whose jobs complete later through `m2m::job_done`.
pub(super) const DEV_VDEC_AS: u32 = 9;
/// Media controllers of the other vdec-test nodes (one per driver, as Linux has one media device per decoder driver):
/// /dev/media1 -> video10, /dev/media3 -> video12, /dev/media4 -> video13 (media0 -> video11, media2 -> rpi-hevc-dec).
pub(super) const DEV_MEDIA_SF: u32 = 10;
pub(super) const DEV_MEDIA_SS: u32 = 11;
pub(super) const DEV_MEDIA_AS: u32 = 12;

pub(super) const VFS_OPEN: u64 = 0x10;
pub(super) const VFS_CLOSE: u64 = 0x13;
pub(super) const VFS_POLL: u64 = 0x2F;

pub(super) const EPERM: isize = -1;
pub(super) const ENOENT: isize = -2;
pub(super) const EINTR: isize = -4;
pub(super) const EIO: isize = -5;
pub(super) const EAGAIN: isize = -11;
pub(super) const ENOMEM: isize = -12;
pub(super) const EACCES: isize = -13;
pub(super) const EFAULT: isize = -14;
pub(super) const EBUSY: isize = -16;
pub(super) const ENODEV: isize = -19;
pub(super) const EINVAL: isize = -22;
pub(super) const ENOTTY: isize = -25;
pub(super) const ENOSPC: isize = -28;
pub(super) const EPIPE: isize = -32;
pub(super) const EBADR: isize = -53;

pub(super) const POLLIN: u32 = 0x1;
pub(super) const POLLPRI: u32 = 0x2;
pub(super) const POLLOUT: u32 = 0x4;
pub(super) const POLLERR: u32 = 0x8;
pub(super) const POLLRDNORM: u32 = 0x40;
pub(super) const POLLWRNORM: u32 = 0x100;

static PORT: AtomicU32 = AtomicU32::new(0);

/// Create the shared port, /dev/video0 and the vdec-test nodes. Called once at boot.
pub(crate) fn init() {
    let Some(port) = ipc::port::create(0) else { return };
    if !ipc::port::register_kernel_handler(port, handle) { return; }
    PORT.store(port, Ordering::Release);
    camera::init(port);
    vdectest::init(port);
    #[cfg(all(any(feature = "drv-rpi-hevc", feature = "mod-rpi-hevc"), feature = "rpi5", target_arch = "aarch64"))]
    hevc::init(port);
    #[cfg(all(any(feature = "drv-rpi-hevc", feature = "mod-rpi-hevc"), feature = "rpi5", target_arch = "aarch64"))]
    hevc_stateful::init(port);
}

/// Register a node of the shared port (media.rs / vdectest.rs).
pub(super) fn register_node(path: &'static str, dev_id: u32, major: u32, minor: u32) {
    let port = PORT.load(Ordering::Acquire);
    if port != 0 { vfs::register_device_notify_open(path, port, dev_id, major, minor); }
    // The hidden request node has no sysfs entry; every other node shows up in
    // /sys/class/{video4linux,media} and /sys/dev/char/<major>:<minor>.
    if dev_id == DEV_REQ { return; }
    sysfs_add(dev_id, major, minor);
}

/// Show a node in /sys/class/{video4linux,media} and /sys/dev/char (the UVC node only while a camera exists).
pub(super) fn sysfs_add(dev_id: u32, major: u32, minor: u32) {
    let mut n = NODES.lock();
    if n.iter().any(|x| x.1 == major && x.2 == minor) { return; }
    n.push((dev_id, major, minor));
    vfs::sysfs_ev::emit(vfs::sysfs_ev::V4L);
    if n.len() == 1 { vfs::sysv4l::set_ops(&SYSV4L_OPS); }
}

/// Drop a node's sysfs entries (its device went away).
pub(super) fn sysfs_del(major: u32, minor: u32) {
    NODES.lock().retain(|x| !(x.1 == major && x.2 == minor));
}

/// (dev_id, major, minor) of the registered nodes, in registration order.
static NODES: Mutex<Vec<(u32, u32, u32)>> = Mutex::new(Vec::new());

static SYSV4L_OPS: vfs::sysv4l::Ops = vfs::sysv4l::Ops { node: sysv4l_node };

fn sysv4l_node(i: usize) -> Option<vfs::sysv4l::Node> {
    let (dev, major, minor) = *NODES.lock().get(i)?;
    let media = major == MEDIA_MAJOR;
    let mut node = vfs::sysv4l::Node { media, minor, name: [0; vfs::sysv4l::NAME_MAX], name_len: 0 };
    if !media {
        let card = if dev == DEV_CAM { camera::card_string().unwrap_or_else(|| alloc::string::String::from("UVC Camera")) }
                   else { alloc::string::String::from(m2m::card_of(dev).unwrap_or("video")) };
        let k = card.len().min(vfs::sysv4l::NAME_MAX - 1);
        node.name[..k].copy_from_slice(&card.as_bytes()[..k]);
        node.name_len = k;
    }
    Some(node)
}

// ── message and user-memory helpers ─────────────────────────────────────────

pub(super) fn msg_arg(msg: &Message, n: usize) -> u64 {
    u64::from_le_bytes(msg.data[n * 8..n * 8 + 8].try_into().unwrap_or([0u8; 8]))
}

pub(super) fn reply(v: i64) -> Message {
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes());
    m
}

pub(super) fn rd<const N: usize>(arg: usize) -> Result<[u8; N], isize> {
    let mut b = [0u8; N];
    if unsafe { ua::copy_from_user(b.as_mut_ptr(), arg, N) } != 0 { Err(EFAULT) } else { Ok(b) }
}
pub(super) fn rd_vec(arg: usize, n: usize) -> Result<Vec<u8>, isize> {
    let mut b = Vec::new();
    if b.try_reserve_exact(n).is_err() { return Err(ENOMEM); }
    b.resize(n, 0);
    if n != 0 && unsafe { ua::copy_from_user(b.as_mut_ptr(), arg, n) } != 0 { Err(EFAULT) } else { Ok(b) }
}
pub(super) fn wr(arg: usize, b: &[u8]) -> isize {
    if unsafe { ua::copy_to_user(arg, b.as_ptr(), b.len()) } != 0 { EFAULT } else { 0 }
}
pub(super) fn g32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap_or([0; 4])) }
pub(super) fn g64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap_or([0; 8])) }
pub(super) fn p32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
pub(super) fn p64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }
pub(super) fn pstr(b: &mut [u8], o: usize, n: usize, s: &str) {
    let k = s.len().min(n - 1);
    b[o..o + k].copy_from_slice(&s.as_bytes()[..k]);
}

/// Poll key of one open of a node (the camera uses index 0).
pub(super) fn open_key(open_id: u32) -> u64 { sched::poll_key(sched::poll_class::VIDEO, open_id) }

static POLL_SEQ: sched::edge::EdgeSeq = sched::edge::EdgeSeq::new(1);
static WAKES: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// Queue a poll wake for `key`; delivered by `flush_wakes` once no V4L2 lock is held.
pub(super) fn note_wake(key: u64) {
    POLL_SEQ.bump();
    let mut w = WAKES.lock();
    if !w.contains(&key) { w.push(key); }
}
pub(super) fn flush_wakes() {
    let keys: Vec<u64> = core::mem::take(&mut *WAKES.lock());
    for k in keys { sched::wake_poll_key(k); }
}

/// A VFS_POLL reply with the events that `ready` finds, keyed on `key`.
pub(super) fn poll_reply(key: u64, ready: impl FnOnce() -> u32) -> Message {
    let (revents, seq) = POLL_SEQ.probe(ready);
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(revents as u64).to_le_bytes());
    m.data[8..16].copy_from_slice(&seq.to_le_bytes());
    m.data[24..32].copy_from_slice(&sched::poll_key_bit(key).to_le_bytes());
    m.data[32] = 1;
    sched::poll_reply_put_keys(&mut m.data, &[key]);
    m
}

// ── the port handler ────────────────────────────────────────────────────────

fn handle(msg: &Message, caller: u32, target: u32) -> Message {
    let dev = msg_arg(msg, 0) as u32;
    match dev {
        DEV_CAM => camera::handle(msg, caller, target),
        DEV_VDEC | DEV_VDEC_SL | DEV_HEVC | DEV_HEVC_SF | DEV_VDEC_SS | DEV_VDEC_AS => m2m::handle(dev, msg),
        DEV_MEDIA | DEV_MEDIA_HEVC | DEV_MEDIA_SF | DEV_MEDIA_SS | DEV_MEDIA_AS => media::handle_media(msg),
        DEV_REQ => media::handle_request(msg),
        _ => reply(-38),
    }
}

/// mmap of a V4L2 node at `off` for `len` bytes (the buffers' frames, each pinned +1).
pub(super) fn mmap_frames(dev_id: u32, open_id: u32, off: usize, len: usize) -> Result<Vec<usize>, isize> {
    match dev_id {
        DEV_CAM => camera::mmap_frames(open_id, off, len),
        DEV_VDEC | DEV_VDEC_SL | DEV_HEVC | DEV_HEVC_SF | DEV_VDEC_SS | DEV_VDEC_AS => m2m::mmap_frames(open_id, off, len),
        _ => Err(EINVAL),
    }
}

/// Answer an ioctl on one of our nodes; `None` = not ours.
pub(super) fn intercept(pid: u32, fd: usize, cmd: usize, arg: usize) -> Option<isize> {
    let ty = (cmd >> 8) & 0xFF;
    if ty != 0x56 && ty != 0x7C { return None; }
    let Some(vfs::VnodeKind::DynamicDevice { port, dev_id, open_id }) = vfs::vfs_get_node_kind(pid, fd) else { return None };
    if port == 0 || port != PORT.load(Ordering::Acquire) { return None; }
    let r = match dev_id {
        DEV_CAM if ty == 0x56 => camera::ioctl(pid, fd, if open_id == 0 { u32::MAX } else { open_id }, cmd, arg),
        DEV_VDEC | DEV_VDEC_SL | DEV_HEVC | DEV_HEVC_SF | DEV_VDEC_SS | DEV_VDEC_AS if ty == 0x56 => m2m::ioctl(pid, fd, dev_id, open_id, cmd, arg),
        DEV_MEDIA | DEV_MEDIA_HEVC | DEV_MEDIA_SF | DEV_MEDIA_SS | DEV_MEDIA_AS if ty == 0x7C => media::ioctl_media(pid, dev_id, cmd, arg),
        DEV_REQ if ty == 0x7C => media::ioctl_request(open_id, cmd),
        _ => return None,
    };
    flush_wakes();
    Some(r)
}
