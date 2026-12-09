//! sysfs on `fscore::synth` (docs/design/fscore-synth.md).
//!
//! `tree::build` makes the static device tree: the directories and the Linux-shaped DRM device with real
//! symlinks (`/sys/class/drm/card0 -> ../../devices/...`, `/sys/dev/char/226:0`, `device`, `subsystem`,
//! `driver`, `/sys/block -> class/block`, `bus/pci/devices/<slot>`), which used to be staged on the disk
//! image by `scripts/mkfs-f2fs-populated.py`. The five hook-backed synthesisers of the VFS (block,
//! power/backlight/rtc/leds classes + cpu + ACPI tables, input, DRM connectors, V4L2) stay where their
//! registries are and are attached here as `DirProvider`s through [`legacy`], one adapter for all.
#![no_std]
extern crate alloc;

pub mod legacy;
pub mod tree;

use alloc::sync::Arc;
use ipc::{port, Message};
use spin::Mutex;

use fscore::synth::Synth;

struct Mnt { port: u32, fs: Arc<Synth> }
static MOUNT: Mutex<Option<Mnt>> = Mutex::new(None);

fn dispatch(msg: &Message, caller: u32, port: u32) -> Message {
    match fscore::serve::get(port) {
        Some(sv) => sv.handle(&vfs_server::FSCORE_HOST, msg, caller),
        None => { let mut m = Message::empty(); m.data[0..8].copy_from_slice(&(-5i64 as u64).to_le_bytes()); m }
    }
}

fn copy(dst: *mut u8, src: *const u8, len: usize) -> usize {
    // SAFETY: `dst`/`src` are the caller's kernel or user pointers; `copy_raw` survives a faulting user side.
    unsafe { sched::uaccess::copy_raw(dst, src, len) }
}

/// Mount the synthetic sysfs at `/sys` (`rpi5`: the V3D platform device instead of virtio-gpu PCI).
/// Idempotent; 0 or -errno.
pub fn mount(rpi5: bool) -> isize {
    let mut g = MOUNT.lock();
    if g.is_some() { return 0; }
    let fs = Synth::with_copy("sysfs", copy, copy);
    tree::build(&fs, rpi5);
    let Some(p) = port::create(0) else { return -12 };
    let sv = fscore::serve::Serve::new(fs.clone(), "/sys");
    fscore::serve::register(p, sv.clone());
    port::register_kernel_handler(p, dispatch);
    let (sb, _) = vfs_server::mnt::sb_create("sysfs", None);
    vfs_server::mnt::sb_get(sb);
    let dev = vfs_server::mnt::sb_dev(sb);
    vfs_server::register_mount_dev("/sys", p, "sysfs", "sysfs", dev);
    *g = Some(Mnt { port: p, fs });
    0
}

/// The mounted tree (for hotplug notifications and tests).
pub fn tree() -> Option<Arc<Synth>> { MOUNT.lock().as_ref().map(|m| m.fs.clone()) }

pub fn port_of() -> Option<u32> { MOUNT.lock().as_ref().map(|m| m.port) }
