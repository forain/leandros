//! DRM server for hardware-accelerated graphics
//!
//! This server implements the DRM (Direct Rendering Manager) interface,
//! providing userspace applications like DOOM access to hardware-accelerated graphics.

#![no_std]

extern crate alloc;

use core::sync::atomic::{AtomicU32, Ordering};
use ipc::{Message, port};
use drivers::drm_device_interface::DrmDeviceInterface;
use drivers::Driver;
use vfs_server;

extern "C" { fn arch_serial_putc(c: u8); }

// First-N-per-cache-type one-shot counters for the `[DRM-SRV] mmap` trace
// below (indices 0..3 match VIRTIO_GPU_MAP_CACHE_*). Bounds the evidence the
// trace exists to collect to a handful of lines per session instead of one
// per resolved mmap token.
static MMAP_TRACE_SEEN: [AtomicU32; 4] =
    [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
const MMAP_TRACE_LIMIT: u32 = 2;

fn serial_debug(msg: &str) {
    if !drivers::pci::RENDER_DEBUG { return; }
    for &b in msg.as_bytes() {
        unsafe { arch_serial_putc(b); }
    }
}

// ── Protocol helper ──────────────────────────────────────────────────────────

fn arg(msg: &Message, n: usize) -> u64 {
    let off = n * 8;
    u64::from_le_bytes(msg.data[off..off + 8].try_into().unwrap_or([0u8; 8]))
}

fn make_reply(v: i64) -> Message {
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes());
    m
}

fn ok_reply()        -> Message { make_reply(0) }
fn err_reply(e: i32) -> Message { make_reply(e as i64) }
fn val_reply(v: u64) -> Message { make_reply(v as i64) }

/// Global DRM interface instance (initialized on first use)
static mut INTERFACE: Option<DrmDeviceInterface> = None;

// ── Device nodes ─────────────────────────────────────────────────────────────
//
// One port, one `DrmDeviceInterface`, one GPU — two nodes. `dev_id` (ioctl slot
// 0) says which node a request arrived on; it is orthogonal to `open_id`
// (slot 4), which says which *open* of that node it arrived on and is what the
// per-open virtgpu 3D context is keyed by. Two opens of renderD128 get two
// open_ids and therefore two contexts, exactly as two opens of card0 do.
const DEV_ID_CARD: u32 = 0;
const DEV_ID_RENDER: u32 = 1;

/// Linux's DRM char major, and the two minors. Render minors start at 128.
const DRM_MAJOR: u32 = 226;
const CARD_MINOR: u32 = 0;
const RENDER_MINOR: u32 = 128;

const DRM_IOCTL_VERSION: u32 = 0xC0406400;

/// Not a Linux ioctl number: the kernel's `sys_mmap` sends this to a
/// DynamicDevice to resolve an mmap offset to a guest-physical token
/// (kernel/src/syscall.rs, `sys_mmap`).
const DRM_IOCTL_MMAP: u32 = 0x1007;

/// Slot-1 mapping hint in a 0x1007 reply: "do not map this range write-back".
/// Mirrored in kernel/src/syscall.rs — the two must agree.
const MMAP_HINT_UNCACHED: u64 = 1;

/// `struct drm_version` — mirrored here (it is also defined privately in
/// `drivers::drm_device_interface`) because the render node has to answer
/// DRM_IOCTL_VERSION with a *different* identity than card0 does, and that
/// decision belongs to the node, not to the shared device interface.
///
/// 64 bytes: three i32 then 4 bytes of padding before the first `usize`, which
/// is what the 0x0040 size field of the ioctl request code encodes.
#[repr(C)]
struct drm_version {
    version_major: i32,
    version_minor: i32,
    version_patchlevel: i32,
    name_len: usize,
    name: u64,
    date_len: usize,
    date: u64,
    desc_len: usize,
    desc: u64,
}

/// DRM_IOCTL_VERSION on the RENDER node.
///
/// Mesa's Venus ICD refuses any render node whose driver is not literally
/// `virtio_gpu` at major version 0 (`vn_renderer_virtgpu.c`, virtgpu_open_device:
/// `strcmp(version->name, "virtio_gpu") || version->version_major != 0`), so the
/// render node reports the upstream virtio-gpu identity — which is the truth
/// about it: everything reachable through it is the virtgpu 3D command stream.
///
/// card0 now reports the SAME identity. It used to keep `leandros-drm` 1.6.0
/// deliberately: Mesa's DRI loader picks a driver by exactly this string
/// (`loader_get_driver_for_fd`), and while the shipped megadriver was
/// softpipe-only, an unrecognised name was what made card0 fall through to the
/// software backend. Once the megadriver gained `virgl`, that fallback became
/// the bug — Mesa reported `renderer: "softpipe"` against a working
/// virglrenderer host. Both nodes are the virtgpu ABI and both now say so.
/// See `std_handle_version` in drivers/src/drm_device_interface.rs.
///
/// Runs in the caller's address space (direct port handler), same as the
/// card0 version handler it shadows.
fn render_node_version(arg: usize) -> Message {
    if arg == 0 { return err_reply(-22); } // EINVAL
    // A registered GPU backend (drivers::gpu_uapi — the NVIDIA nouveau-UAPI
    // layer) owns the identity of both nodes: NVK opens the render node and
    // refuses any name but `nouveau`. Unregistered, nothing below changes.
    if drivers::drm_device_interface::backend_version(arg) {
        return ok_reply();
    }
    // PAN: `arg` is a user pointer — work on a kernel copy, write it back.
    let mut kv: drm_version = unsafe { core::mem::zeroed() };
    if unsafe { sched::uaccess::copy_from_user(&mut kv as *mut drm_version as *mut u8, arg, core::mem::size_of::<drm_version>()) } != 0 {
        return err_reply(-14); // EFAULT
    }
    let v = &mut kv;

    // WHICH IDENTITY. This function exists only because Venus hard-`strcmp`s
    // the RENDER node, so it must keep answering `virtio_gpu` on every build
    // where Venus can work — that is, whenever the v3d backend is not armed.
    //
    // When it IS armed the answer has to change here too, and not only on
    // card0: v3d is a single-device design (Mesa's `v3d_drm_winsys.c:36` passes
    // `ro == NULL`, so the render node is the whole device, not a companion to a
    // separate display node), and a render node still calling itself
    // `virtio_gpu` while card0 says `v3d` would be two drivers on one device.
    // Nothing armed can be a Venus session, so nothing is taken away.
    let v3d = drivers::drm_device_interface::v3d_active();
    if v3d {
        v.version_major = 1;
        v.version_minor = 0;
        v.version_patchlevel = 0;
    } else {
        // Upstream virtio_gpu's DRIVER_MAJOR/MINOR/PATCHLEVEL.
        v.version_major = 0;
        v.version_minor = 1;
        v.version_patchlevel = 0;
    }

    // ⚠ `v3d` must be EXACTLY that: Mesa's pipe loader plain-`strcmp`s this
    // string (`pipe_loader_drm.c:98`) and silently falls back to software on
    // anything else — the `leandros-drm` failure the virgl lane already paid
    // for. Kept byte-for-byte identical to `std_handle_version`'s v3d arm.
    //
    // ⚠ NO TRAILING NUL ON THE v3d STRINGS, deliberately — see the long note in
    // `std_handle_version`. libdrm hands `name_len` back unchanged in its second
    // pass, so the length this reports and the capacity it guards on must be the
    // same number. Upstream reports `strlen` and lets the caller terminate, for
    // every identity (the `virtio_gpu` triple lost its NUL-inclusive length).
    let (name, date, desc) = if v3d {
        ("v3d", "20180419", "Broadcom V3D graphics")
    } else {
        ("virtio_gpu", "0", "virtio GPU")
    };

    // Two-pass contract (upstream drm_copy_field): always report strlen;
    // copy min(user_len, strlen) into a buffer that exists.
    fn field(p: u64, len: &mut usize, s: &str) {
        let n = core::cmp::min(*len, s.len());
        if p != 0 && n != 0 {
            unsafe { sched::uaccess::copy_to_user(p as usize, s.as_ptr(), n); }
        }
        *len = s.len();
    }
    field(v.name as u64, &mut v.name_len, name);
    field(v.date as u64, &mut v.date_len, date);
    field(v.desc as u64, &mut v.desc_len, desc);
    if unsafe { sched::uaccess::copy_to_user(arg, &kv as *const drm_version as *const u8, core::mem::size_of::<drm_version>()) } != 0 {
        return err_reply(-14);
    }
    ok_reply()
}

/// Map a `DriverError` to the errno this *particular* ioctl must answer with.
///
/// WHY IT IS KEYED ON `cmd`. `DriverError` has seven variants and this seam has
/// dozens of ioctls; collapsing every failure to -1 was safe precisely because
/// nothing downstream branched on the value. Two families now do, and each gets
/// its own table rather than one shared widening:
///
///   * DRM master (`Access`/`Busy`/`NotMaster`) — see `DriverError::Access`.
///   * `DRM_IOCTL_SYNCOBJ_*` — Mesa branches on **ETIME vs ENOENT vs EINVAL**
///     to decide whether a wait retries, a handle is stale, or the driver
///     aborts, so the values are the contract. `Busy`->ETIME and `Io`->EINTR
///     are puns: `drivers/src/lib.rs` has no Timeout/Interrupted variant, and
///     they are unambiguous only because this arm is reached solely for syncobj
///     ioctls, no syncobj handler returns either for any other reason, and the
///     syncobj table is consulted BEFORE the master one.
///
/// Everything else keeps the historical -1, deliberately (InvalidParameter
/// is EINVAL on every path, as on Linux).
fn drm_errno(cmd: u32, e: drivers::DriverError) -> i32 {
    use drivers::DriverError as E;
    // An exact errno chosen by the handler (a GPU backend's UAPI, whose
    // callers branch on ENODEV/ENOSPC/...). No existing handler returns it.
    if let E::Errno(n) = e {
        return -n.abs();
    }
    if drivers::drm_device_interface::is_syncobj_ioctl(cmd) {
        return match e {
            E::InvalidParameter => -22, // EINVAL
            E::NotFound         => -2,  // ENOENT
            E::Busy             => -62, // ETIME
            E::Io               => -4,  // EINTR
            E::Unsupported      => -38, // ENOSYS
            _                   => -1,
        };
    }
    // The v3d family, on the same principle and for the same reason: Mesa reads
    // these values and branches on them. `v3d_bo_wait` retries on **ETIME** and
    // gives up on anything else; `v3d_screen_create` treats a failed GET_PARAM
    // as "no such device" and returns a NULL screen; and **ENOSYS** is what
    // tells a caller that SUBMIT_TFU/SUBMIT_CSD/PERFMON_* are absent rather
    // than broken, which is the whole point of answering them explicitly.
    //
    // `Busy -> ETIME` and `Io -> EINTR` are the same puns the syncobj table
    // makes, for the same reason — `drivers::DriverError` has no `Timeout` or
    // `Interrupted` variant and `drivers/src/lib.rs` is owned by another lane —
    // and they are unambiguous here because this arm is reached only for v3d
    // ioctls, and no v3d handler returns either for any other reason.
    //
    // Consulted AFTER the syncobj table (the two families do not overlap) and
    // BEFORE the master one. `is_v3d_ioctl` is false whenever the v3d backend is
    // disarmed, so on a virtio build this table is unreachable and every errno
    // is exactly what it was.
    if drivers::drm_device_interface::is_v3d_ioctl(cmd) {
        return match e {
            E::InvalidParameter => -22, // EINVAL
            E::NotFound         => -2,  // ENOENT
            E::Busy             => -62, // ETIME
            E::Io               => -5,  // EIO (EINTR makes drmIoctl() retry forever)
            E::Unsupported      => -38, // ENOSYS
            _                   => -1,
        };
    }
    // VIRTGPU_WAIT, on the same principle: Mesa's virgl winsys counts a BO as
    // busy only on EBUSY, and drmIoctl() restarts the call on EINTR.
    if drivers::drm_device_interface::is_virtgpu_wait_ioctl(cmd) {
        return match e {
            E::InvalidParameter => -22, // EINVAL
            E::NotFound         => -2,  // ENOENT
            E::Busy             => -16, // EBUSY
            E::Io               => -4,  // EINTR
            _                   => -1,
        };
    }
    match e {
        E::Access    => -13, // EACCES
        E::Busy      => -16, // EBUSY
        E::NotMaster => -22, // EINVAL
        // Linux answers a bad argument with EINVAL; EPERM (-1) made callers
        // read a malformed request as a permission problem (openbugs #88).
        E::InvalidParameter => -22, // EINVAL
        _            => -1,
    }
}

/// Handle DRM device requests
fn handle(msg: &Message, _caller_pid: u32, _target_port: u32) -> Message {
    let interface = unsafe {
        let slot = &mut *(&raw mut INTERFACE);
        if slot.is_none() {
            let mut i = DrmDeviceInterface::new();
            if i.probe().is_ok() {
                *slot = Some(i);
            } else {
                return err_reply(-19); // ENODEV
            }
        }
        slot.as_mut().unwrap()
    };

    // Handle VFS ioctl messages
    if msg.tag == 0x28 { // VFS_IOCTL
        let dev_id = arg(msg, 0) as u32;
        let cmd = arg(msg, 1) as u32;
        let arg_val = arg(msg, 2) as usize;
        // Slot 4 is the VFS's per-open cookie (see VnodeKind::DynamicDevice).
        // It has to be a parameter rather than state on INTERFACE: port
        // handlers run synchronously on the calling thread, so this handler is
        // re-entrant across clients.
        let open_id = arg(msg, 4) as u32;

        if drivers::pci::RENDER_DEBUG {
            drivers::pci::serial_line(format_args!("[DRM-SRV] handle VFS_IOCTL cmd={:#010X}", cmd));
        }

        // The only ioctl whose answer depends on WHICH node it arrived on.
        // Everything else — including every virtgpu 3D ioctl — is identical on
        // both nodes and keeps routing purely by open_id.
        if dev_id == DEV_ID_RENDER && cmd == DRM_IOCTL_VERSION {
            return render_node_version(arg_val);
        }

        // Token 0 (the firmware framebuffer) is a card0, master-only mapping;
        // a render node never scans out, so it never maps the scanout.
        if dev_id == DEV_ID_RENDER && cmd == DRM_IOCTL_MMAP && arg_val == 0 {
            return val_reply((-13i64) as u64); // EACCES
        }

        // Since we are called via a direct handler, we are in the caller's address space.
        // No need to switch address space.
        let res = match interface.handle_ioctl(cmd, arg_val, open_id) {
            Ok(result) => {
                // A GPU backend's WC/UC answer comes back in bit 0 (see
                // `MMAP_RET_UNCACHED`); the token itself is page aligned.
                let backend_uc = cmd == DRM_IOCTL_MMAP
                    && result & drivers::drm_device_interface::MMAP_RET_UNCACHED != 0;
                let result = if cmd == DRM_IOCTL_MMAP {
                    result & !drivers::drm_device_interface::MMAP_RET_UNCACHED
                } else { result };
                let mut m = val_reply(result as u64);
                // Slot 0 is the physical token. Slot 1 tells `sys_mmap` how to
                // map it: a host-visible virtio-gpu blob the host asked to be WC
                // or UNCACHED must NOT come out write-back, or the guest reads
                // its own stale cache lines instead of the host's writes.
                // Everything else — dumb buffers, guest-backed blobs, the
                // framebuffer — answers CACHED and leaves the hint at zero.
                //
                // Asked here rather than inside `handle_ioctl_mmap` so the
                // lookup happens with no BO lock held.
                if cmd == DRM_IOCTL_MMAP {
                    let cache = drivers::drm_device_interface::blob_map_cache_type(result as u64);
                    let uncached = backend_uc
                        || cache == drivers::vgpu_abi::VIRTIO_GPU_MAP_CACHE_UNCACHED
                        || cache == drivers::vgpu_abi::VIRTIO_GPU_MAP_CACHE_WC;
                    if uncached {
                        m.data[8..16].copy_from_slice(&MMAP_HINT_UNCACHED.to_le_bytes());
                    }
                    // The scoping is the point, so it is traced — but only the
                    // first couple of tokens per cache type, one-shot, via
                    // static atomics below. A Venus session must show
                    // `map_info=0x01 -> writeback` for the command ring and
                    // `map_info=0x03 -> uncached` for Mesa's fence-feedback
                    // buffer at least once; that's the whole evidence property,
                    // so printing it forever (146 lines in a ~7 min COSMIC
                    // session, unconditionally, on a console that shreds other
                    // output when it interleaves) buys nothing. Gated here
                    // rather than behind RENDER_DEBUG so the evidence still
                    // shows up in a plain run without flipping a flag.
                    let cache_idx = cache.min(3) as usize;
                    let seen = MMAP_TRACE_SEEN[cache_idx].fetch_add(1, Ordering::Relaxed);
                    if seen < MMAP_TRACE_LIMIT {
                        drivers::pci::serial_line(format_args!("[DRM-SRV] mmap token={:#018X} map_info=0x0{}{}",
                            result as u64,
                            match cache { 0 => "0", 1 => "1", 2 => "2", 3 => "3", _ => "?" },
                            if uncached { " -> uncached" } else { " -> writeback" }));
                    }
                }
                m
            }
            // Most failures stay at the historical -1: this seam has never
            // carried a real errno and widening it wholesale would change the
            // answer to every ioctl at once. The three master errors are
            // explicit because their *values* are the contract — see the note
            // on `DriverError::Access`. The syncobj family is the second such
            // exception, scoped the same way — by ioctl, never wholesale.
            Err(e) => err_reply(drm_errno(cmd, e)),
        };

        serial_debug("[DRM-SRV] handle_ioctl finished, returning\n");
        return res;
    }
 else if msg.tag == 0x12 { // VFS_WRITE
        let count = arg(msg, 2) as usize;
        let buf_ptr = arg(msg, 1) as usize;

        if buf_ptr == 0 { return err_reply(-14); } // EFAULT
        // PAN: bounce the user buffer through kernel memory.
        // The count is user-sized: clamp it like write(2) and fail with ENOMEM,
        // not a heap panic, when the bounce cannot be had.
        let count = count.min(0x7fff_f000);
        // handle_write copies at most the framebuffer: bounce only that much
        // (the return value is the copied count, as before).
        let count = count.min(interface.write_cap());
        let mut kbuf: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if kbuf.try_reserve_exact(count).is_err() { return err_reply(-12); } // ENOMEM
        kbuf.resize(count, 0);
        if unsafe { sched::uaccess::copy_from_user(kbuf.as_mut_ptr(), buf_ptr, count) } != 0 {
            return err_reply(-14); // EFAULT
        }
        let buf = &kbuf[..];

        match interface.handle_write(buf) {
            Ok(n) => val_reply(n as u64),
            Err(_) => err_reply(-5), // EIO
        }
    } else if msg.tag == vfs_server::VFS_READ {
        // read() on the card fd returns queued drm_event_vblank blobs (page-flip
        // completions). Drain into a kernel-local buffer, then copy into the
        // caller's address space via the safe path (NOT a raw deref — the read
        // path is not guaranteed to run in the caller's AS). EAGAIN when empty.
        let buf_ptr = arg(msg, 1) as usize;
        let count = arg(msg, 2) as usize;
        let pid = arg(msg, 3) as u32;
        if buf_ptr == 0 { return err_reply(-14); } // EFAULT

        let mut kbuf = [0u8; 256];
        let cap = count.min(kbuf.len());
        // Slot 4: the open this read is on (VFS cookie) — events are per open.
        let open_id = arg(msg, 4) as u32;
        let n = drivers::drm_device_interface::drm_read_events(open_id, &mut kbuf[..cap]);
        if n == 0 { return err_reply(-11); } // EAGAIN

        if sched::copy_to_task(pid, buf_ptr, &kbuf[..n]) {
            val_reply(n as u64)
        } else {
            err_reply(-14) // EFAULT
        }
    } else if msg.tag == vfs_server::VFS_POLL {
        // POLLIN when a page-flip event is queued to read.
        // Slot 4: the open this poll is on — answered from that open's queue.
        let open_id = arg(msg, 4) as u32;
        let revents: u32 = if drivers::drm_device_interface::drm_has_events(open_id) { 0x1 } else { 0 };
        // (revents, seq): seq echoes the delivered-flip counter so epoll's
        // edge emulation re-arms on each new event.
        let seq = drivers::drm_device_interface::drm_event_seq();
        let mut m = Message::empty();
        m.data[0..8].copy_from_slice(&(revents as u64).to_le_bytes());
        m.data[8..16].copy_from_slice(&(seq as u64).to_le_bytes());
        // The open's event-queue tag (data[32]=1 marks it valid; see the VFS
        // DynamicDevice poll arm): the only thing that makes this fd readable
        // is a READY_EVENTS push for this open, which wakes exactly this tag.
        m.data[24..32].copy_from_slice(
            &drivers::drm_device_interface::drm_event_poll_tag(open_id).to_le_bytes());
        m.data[32] = 1;
        // Its exact key: READY_EVENTS pushes wake keyed (drm_event_wake).
        sched::poll_reply_put_keys(&mut m.data,
            &[drivers::drm_device_interface::drm_event_poll_key(open_id)]);
        m
    } else if msg.tag == vfs_server::VFS_CLOSE {
        // The VFS sends this once the LAST fd on this open is gone, with the
        // node in slot 0 and the open cookie in slot 1. Retire whatever that
        // open owned (its virtgpu 3D context) before the generic release.
        drivers::drm_device_interface::drm_release_open(arg(msg, 1) as u32);
        // `release()` re-enables the framebuffer console, which is only ever
        // right for the node that could have taken it away. A render node has
        // no KMS relationship at all, so closing one MUST NOT resurrect the
        // console underneath a compositor still scanning out on card0.
        //
        // Being a card0 close is necessary but not sufficient: the open cookie
        // goes with it so that closing an open which never scanned out leaves a
        // live master alone.
        if arg(msg, 0) as u32 == DEV_ID_CARD {
            interface.release(arg(msg, 1) as u32);
        }
        ok_reply()
    } else if msg.tag == vfs_server::VFS_CLOSE_ALL {
        // Dead code today — the VFS retires fds one at a time through
        // release_vnode, so card0 never sees this. No open identity to key on.
        interface.release(0);
        ok_reply()
    } else {
        interface.handle(msg.clone())
    }
}

fn tmpfs_census() -> Option<[u64; 9]> {
    let c = vfs_server::tmpfs_census()?;
    Some([c.used as u64, c.cap as u64, c.hwm as u64, c.anon as u64, c.memfd as u64, c.dmabuf as u64,
          c.shared, c.full, c.orphan as u64])
}

/// Initialize DRM service
pub fn init(owner_pid: u32) -> Option<u32> {
    let port_id = port::create(owner_pid)?;
    vfs_server::register_device("/dev/dri/card0", port_id, DEV_ID_CARD, DRM_MAJOR, CARD_MINOR);
    // The render node. Same port, same DrmDeviceInterface, same GPU — a second
    // dev_id is all it takes, exactly as evdev registers event0/event1 (see
    // servers/evdev/src/lib.rs:426). It exists because Mesa's Venus ICD never
    // looks at card0: virtgpu_open() enumerates with drmGetDevices2() and
    // requires `available_nodes & (1 << DRM_NODE_RENDER)`, then opens
    // `nodes[DRM_NODE_RENDER]`. The matching sysfs attributes that let
    // drmGetDevices2() classify the device at all are built into the image by
    // scripts/mkfs-f2fs-populated.py.
    vfs_server::register_device("/dev/dri/renderD128", port_id, DEV_ID_RENDER, DRM_MAJOR, RENDER_MINOR);
    // Kernel-only: VFS_READ copies page-flip events to the task named in slot
    // 3 (copy_to_task). Only the kernel's VFS forward may fill that slot; a raw user IPC naming another pid would read or write
    // that process's memory (openbugs L1.17).
    port::register_kernel_handler(port_id, handle);
    // Teach the VFS how to drop the DRM reference an exported dmabuf fd holds.
    //
    // This crate is the one place that already depends on BOTH `vfs_server` and
    // `drivers`, so the edge lives here and `vfs-server` keeps its dependency
    // list unchanged — it must not gain `drivers`. Registering here also means
    // a build with no DRM device never registers at all, and the VFS's null
    // check makes that a no-op, which is correct: nothing can have exported.
    //
    // The callee is invoked from tmpfs inode teardown with every VFS guard
    // already dropped (see `DMABUF_RELEASE` in servers/vfs), because it takes
    // VIRTIO_GPU and busy-spins on a device round-trip.
    vfs_server::set_dmabuf_release(drivers::drm_device_interface::bo_release_exported);
    // The PCI identity libdrm reads from /sys/dev/char/226:{0,128}/device/*
    // follows a registered GPU backend (NVK checks vendor 0x10de); with none
    // registered the hook answers nothing and the on-disk virtio stubs stand.
    vfs_server::set_drm_sysfs_override(drivers::gpu_uapi::drm_sysfs_attr);
    // `/sys/class/drm/card0-<TYPE>-<n>/*` follows the live GETCONNECTOR state.
    vfs_server::sysdrm::set_ops(&SYSDRM_OPS);
    // The i915 periodic `[i915] stat` line reports the global tmpfs pool
    // (every memfd and every exported dma-buf is one slot of it) next to its
    // own objects; `drivers` cannot see the VFS, so the edge lives here too.
    drivers::i915::set_tmpfs_census(tmpfs_census);
    // `/proc/i915`: GT frequency + activity counters (absent until the i915
    // exec bring-up ran, so nothing appears on QEMU).
    vfs_server::set_proc_i915(drivers::i915::proc_text);
    // `/proc/v3d_headless[_fb]`: the Pi 5 Headless scanout sink's frame count, CRC and surface.
    vfs_server::set_proc_v3d_headless(drivers::drm_device_interface::proc_v3d_headless);
    // Throttled page-flip event delivery runs off the 100 Hz tick. This does NOT
    // displace the audio pump (register_tick_hook fills the next free slot).
    sched::register_tick_hook(drivers::drm_device_interface::drm_tick);
    Some(port_id)
}

fn sysdrm_conn(i: usize) -> Option<vfs_server::sysdrm::Conn> {
    let c = drivers::drm_device_interface::sysfs_connector(i)?;
    Some(vfs_server::sysdrm::Conn {
        conn_type: c.conn_type, type_id: c.type_id, connected: c.connected,
        nmodes: c.nmodes, modes: c.modes, edid: c.edid, edid_len: c.edid_len,
    })
}

static SYSDRM_OPS: vfs_server::sysdrm::Ops = vfs_server::sysdrm::Ops { conn: sysdrm_conn };
