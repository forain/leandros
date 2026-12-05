//! Media controller (/dev/media0) and the request API.
//!
//! MEDIA_IOC_DEVICE_INFO, MEDIA_IOC_G_TOPOLOGY (source -> decoder -> sink
//! entities of the stateless vdec-test node, one video interface) and
//! MEDIA_IOC_REQUEST_ALLOC. A request is an open of the hidden node
//! `/dev/media-request` (device 4), created by the alloc ioctl and handed
//! back as an fd: MEDIA_REQUEST_IOC_QUEUE / MEDIA_REQUEST_IOC_REINIT, and
//! POLLPRI once the request has completed. V4L2 buffers and controls bind to
//! a request through `request_fd` (see m2m.rs).

use super::*;
use core::sync::atomic::AtomicBool;

pub(crate) const MEDIA_IOC_DEVICE_INFO: usize = 0xC100_7C00;
pub(crate) const MEDIA_IOC_G_TOPOLOGY: usize = 0xC048_7C04;
pub(crate) const MEDIA_IOC_REQUEST_ALLOC: usize = 0x8004_7C05;
pub(crate) const MEDIA_REQUEST_IOC_QUEUE: usize = 0x7C80;
pub(crate) const MEDIA_REQUEST_IOC_REINIT: usize = 0x7C81;

const LINUX_VERSION: u32 = (6 << 16) | (12 << 8);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReqState { Idle, Queued, Completed }

pub(crate) struct Request {
    pub id: u32,
    pub state: ReqState,
    /// Open id of the video node whose buffers are bound (0 = none yet).
    pub ctx: u32,
    /// OUTPUT buffer indices bound to the request.
    pub bufs: Vec<u32>,
    /// Controls set against the request.
    pub ctrls: Vec<(u32, Vec<u8>)>,
}

pub(crate) static REQS: Mutex<Vec<Request>> = Mutex::new(Vec::new());
static ALLOCATING: AtomicBool = AtomicBool::new(false);

/// The request behind `fd` of `pid`, if `fd` is a request fd.
pub(crate) fn request_of_fd(pid: u32, fd: i32) -> Option<u32> {
    if fd < 0 { return None; }
    match vfs::vfs_get_node_kind(pid, fd as usize) {
        Some(vfs::VnodeKind::DynamicDevice { port, dev_id, open_id }) if dev_id == DEV_REQ && port != 0 => {
            if REQS.lock().iter().any(|r| r.id == open_id) { Some(open_id) } else { None }
        }
        _ => None,
    }
}

// ── /dev/media0 ─────────────────────────────────────────────────────────────

pub(super) fn handle_media(msg: &Message) -> Message {
    match msg.tag {
        VFS_OPEN | VFS_CLOSE => reply(0),
        VFS_POLL => poll_reply(0, open_key(msg_arg(msg, 4) as u32)),
        _ => reply(-38),
    }
}

/// (driver, bus_info, entity prefix, video node minor) of the media node `dev`.
fn media_desc(dev: u32) -> (&'static str, &'static str, &'static str, u32) {
    // bus_info equals the video node's, which is how v4l2-compliance pairs a video node with its media device.
    match dev {
        DEV_MEDIA_HEVC => ("rpi-hevc-dec", "platform:rpi-hevc-dec", "rpi-hevc-dec", HEVC_VIDEO_MINOR),
        DEV_MEDIA_SF => ("vdec-test", "platform:vdec-test", "vdec-test-stateful", 10),
        DEV_MEDIA_SS => ("vdec-test", "platform:vdec-test-stream", "vdec-test-stream", 12),
        DEV_MEDIA_AS => ("vdec-test", "platform:vdec-test-async", "vdec-test-async", 13),
        _ => ("vdec-test", "platform:vdec-test-stateless", "vdec-test", 11),
    }
}

pub(super) fn ioctl_media(pid: u32, dev: u32, cmd: usize, arg: usize) -> isize {
    let (drvname, bus, _, _) = media_desc(dev);
    match cmd {
        MEDIA_IOC_DEVICE_INFO => {
            let mut b = [0u8; 256];
            pstr(&mut b, 0, 16, drvname);
            pstr(&mut b, 16, 32, drvname);
            pstr(&mut b, 88, 32, bus);
            p32(&mut b, 120, LINUX_VERSION);
            p32(&mut b, 128, LINUX_VERSION);
            wr(arg, &b)
        }
        MEDIA_IOC_G_TOPOLOGY => topology(arg, dev),
        MEDIA_IOC_REQUEST_ALLOC => {
            ALLOCATING.store(true, Ordering::Release);
            let name = b"/dev/media-request\0";
            // O_RDWR | O_CLOEXEC
            let m = make_vfs_msg(vfs::VFS_OPEN, &[name.as_ptr() as u64, 0x2 | 0x8_0000, 0]);
            let fd = vfs_reply_val(&vfs::handle(&m, pid));
            ALLOCATING.store(false, Ordering::Release);
            if fd < 0 { return fd; }
            let r = wr(arg, &(fd as i32).to_le_bytes());
            if r != 0 {
                let _ = vfs::handle(&make_vfs_msg(vfs::VFS_CLOSE, &[fd as u64]), pid);
            }
            r
        }
        _ => ENOTTY,
    }
}

// Object ids, typed in the top byte as the kernel's media_gobj_gen_id does.
const ID_ENT: u32 = 0;
const ID_PAD: u32 = 1 << 24;
const ID_LINK: u32 = 2 << 24;
const ID_INTF: u32 = 3 << 24;

fn topology(arg: usize, dev: u32) -> isize {
    let (_, _, pre, minor) = media_desc(dev);
    let (n_src, n_proc, n_sink) = (alloc::format!("{}-source", pre), alloc::format!("{}-proc", pre), alloc::format!("{}-sink", pre));
    let mut t = match rd::<72>(arg) { Ok(b) => b, Err(e) => return e };
    // Entities: 1 source (OUTPUT video node), 2 decoder, 3 sink (CAPTURE video node).
    let ents: [(u32, &str, u32); 3] = [
        (ID_ENT | 1, &n_src, 0x0001_0001),
        (ID_ENT | 2, &n_proc, 0x4008),
        (ID_ENT | 3, &n_sink, 0x0001_0001),
    ];
    // Pads: source.src, proc.sink, proc.src, sink.sink.
    let pads: [(u32, u32, u32, u32); 4] = [
        (ID_PAD | 1, ID_ENT | 1, 2, 0),
        (ID_PAD | 2, ID_ENT | 2, 1, 0),
        (ID_PAD | 3, ID_ENT | 2, 2, 1),
        (ID_PAD | 4, ID_ENT | 3, 1, 0),
    ];
    // Links: two immutable data links, then the interface links.
    let links: [(u32, u32, u32, u32); 4] = [
        (ID_LINK | 1, ID_PAD | 1, ID_PAD | 2, 0x3),
        (ID_LINK | 2, ID_PAD | 3, ID_PAD | 4, 0x3),
        (ID_LINK | 3, ID_INTF | 1, ID_ENT | 1, 0x1000_0003),
        (ID_LINK | 4, ID_INTF | 1, ID_ENT | 3, 0x1000_0003),
    ];
    let (ne, ni, np, nl) = (g32(&t, 8), g32(&t, 24), g32(&t, 40), g32(&t, 56));
    let (pe, pi, pp, pl) = (g64(&t, 16) as usize, g64(&t, 32) as usize, g64(&t, 48) as usize, g64(&t, 64) as usize);
    p64(&mut t, 0, 1);
    p32(&mut t, 8, 3);
    p32(&mut t, 24, 1);
    p32(&mut t, 40, 4);
    p32(&mut t, 56, 4);
    if pe != 0 {
        for (i, e) in ents.iter().enumerate().take(ne as usize) {
            let mut b = [0u8; 96];
            p32(&mut b, 0, e.0);
            pstr(&mut b, 4, 64, e.1);
            p32(&mut b, 68, e.2);
            let r = wr(pe + i * 96, &b);
            if r != 0 { return r; }
        }
    }
    if pi != 0 && ni >= 1 {
        let mut b = [0u8; 112];
        p32(&mut b, 0, ID_INTF | 1);
        p32(&mut b, 4, 0x200); // MEDIA_INTF_T_V4L_VIDEO
        p32(&mut b, 48, VIDEO_MAJOR);
        p32(&mut b, 52, minor);
        let r = wr(pi, &b);
        if r != 0 { return r; }
    }
    if pp != 0 {
        for (i, p) in pads.iter().enumerate().take(np as usize) {
            let mut b = [0u8; 32];
            p32(&mut b, 0, p.0);
            p32(&mut b, 4, p.1);
            p32(&mut b, 8, p.2);
            p32(&mut b, 12, p.3);
            let r = wr(pp + i * 32, &b);
            if r != 0 { return r; }
        }
    }
    if pl != 0 {
        for (i, l) in links.iter().enumerate().take(nl as usize) {
            let mut b = [0u8; 40];
            p32(&mut b, 0, l.0);
            p32(&mut b, 4, l.1);
            p32(&mut b, 8, l.2);
            p32(&mut b, 12, l.3);
            let r = wr(pl + i * 40, &b);
            if r != 0 { return r; }
        }
    }
    wr(arg, &t)
}

// ── request fds ─────────────────────────────────────────────────────────────

pub(super) fn handle_request(msg: &Message) -> Message {
    match msg.tag {
        VFS_OPEN => {
            if !ALLOCATING.load(Ordering::Acquire) { return reply(ENODEV as i64); }
            let id = msg_arg(msg, 4) as u32;
            REQS.lock().push(Request { id, state: ReqState::Idle, ctx: 0, bufs: Vec::new(), ctrls: Vec::new() });
            reply(0)
        }
        VFS_POLL => {
            let id = msg_arg(msg, 4) as u32;
            let done = REQS.lock().iter().any(|r| r.id == id && r.state == ReqState::Completed);
            poll_reply(if done { POLLPRI } else { 0 }, open_key(id))
        }
        VFS_CLOSE => {
            let id = msg_arg(msg, 1) as u32;
            let gone = {
                let mut q = REQS.lock();
                q.iter().position(|r| r.id == id).map(|i| q.remove(i))
            };
            if let Some(r) = gone { m2m::request_gone(r.ctx, &r.bufs); }
            flush_wakes();
            reply(0)
        }
        _ => reply(-38),
    }
}

pub(super) fn ioctl_request(rid: u32, cmd: usize) -> isize {
    match cmd {
        MEDIA_REQUEST_IOC_QUEUE => {
            let (ctx, bufs) = {
                let mut q = REQS.lock();
                let Some(r) = q.iter_mut().find(|r| r.id == rid) else { return ENODEV };
                if r.state != ReqState::Idle { return EBUSY; }
                if r.bufs.is_empty() { return ENOENT; }
                r.state = ReqState::Queued;
                (r.ctx, r.bufs.clone())
            };
            let e = m2m::request_queued(ctx, rid, &bufs);
            if e != 0 {
                if let Some(r) = REQS.lock().iter_mut().find(|r| r.id == rid) { r.state = ReqState::Idle; }
            }
            e
        }
        MEDIA_REQUEST_IOC_REINIT => {
            let (ctx, bufs) = {
                let mut q = REQS.lock();
                let Some(r) = q.iter_mut().find(|r| r.id == rid) else { return ENODEV };
                if r.state == ReqState::Queued { return EBUSY; }
                let b = core::mem::take(&mut r.bufs);
                r.ctrls.clear();
                r.state = ReqState::Idle;
                (r.ctx, b)
            };
            m2m::request_gone(ctx, &bufs);
            0
        }
        _ => ENOTTY,
    }
}
