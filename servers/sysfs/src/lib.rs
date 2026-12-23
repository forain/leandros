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

#[cfg(feature = "f2fs")]
pub mod f2fs;
pub mod devtree;
mod dmi;
pub mod kern;
pub mod legacy;
pub mod cpu;
pub mod mmc;
pub mod net;
pub mod params;
pub mod powercap;
pub mod thermal;
pub mod tree;
pub mod usb;
pub mod vt;

use alloc::sync::Arc;
use ipc::{port, Message};
use spin::Mutex;

use fscore::synth::Synth;

struct Mnt { port: u32, fs: Arc<Synth> }
static MOUNT: Mutex<Option<Mnt>> = Mutex::new(None);

/// Registry roots (relative to the mount) refreshed for each `vfs_server::sysfs_ev` area.
const AREAS: &[(u32, &[&str])] = &[
    (vfs_server::sysfs_ev::BLOCK, &["class/block", devtree::ROOTS[0], devtree::ROOTS[1], "dev/block", "dev/char"]),
    (vfs_server::sysfs_ev::INPUT, &["class/input", "dev/char"]),
    (vfs_server::sysfs_ev::DRM, &["class/drm", "devices", "dev/char"]),
    (vfs_server::sysfs_ev::V4L, &["class/video4linux", "class/media", "dev/char"]),
    (vfs_server::sysfs_ev::CLASS, &["class/power_supply", "class/backlight", "class/rtc", "class/leds", "power"]),
    (vfs_server::sysfs_ev::CPU, &["devices/cpu"]),
    (vfs_server::sysfs_ev::ACPI, &["firmware/acpi/tables"]),
    (vfs_server::sysfs_ev::MODULE, &["module"]),
    (vfs_server::sysfs_ev::F2FS, &["fs/f2fs"]),
    (vfs_server::sysfs_ev::USB, &["bus/usb/devices", devtree::ROOTS[0]]),
    (vfs_server::sysfs_ev::POWERCAP, &["class/powercap"]),
    (vfs_server::sysfs_ev::THERMAL, &["class/thermal", "class/hwmon", "devices/virtual/thermal", "devices/virtual/hwmon"]),
];

/// Apply the registries' change events (process context, before the request they precede).
fn apply_events() {
    let bits = vfs_server::sysfs_ev::take();
    if bits == 0 { return; }
    let Some(fs) = tree() else { return };
    if let Some(sv) = MOUNT.lock().as_ref().and_then(|m| fscore::serve::get(m.port)) { sv.bump_ns_gen(); }
    for (bit, roots) in AREAS {
        if bits & bit != 0 { for r in *roots { fs.refresh(r); } }
    }
    if let Some(ino) = fs.resolve("kernel/uevent_seqnum") { fs.notify(ino); }
}

fn dispatch(msg: &Message, caller: u32, port: u32) -> Message {
    apply_events();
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
    let (slot, room) = match vfs_server::mount_slot().and_then(|s| Ok((s, fscore::serve::Room::take()?))) { Ok(x) => x, Err(e) => return e as isize };
    let (sb, _) = match vfs_server::mnt::sb_create("sysfs", None) { Ok(x) => x, Err(e) => return e as isize };
    let fs = Synth::with_copy("sysfs", copy, copy);
    fs.set_waker(|ino| sched::wake_poll_key_soon(sched::poll_key(sched::poll_class::SYSFS, ino as u32)));
    tree::build(&fs, rpi5);
    kern::build(&fs);
    #[cfg(feature = "f2fs")]
    f2fs::build(&fs);
    dmi::build(&fs);
    usb::build(&fs);
    mmc::build(&fs);
    cpu::build(&fs);
    net::build(&fs);
    vt::build(&fs);
    let Some(p) = port::create(0) else { vfs_server::mnt::sb_put(sb); return -12 };
    let sv = fscore::serve::Serve::in_room(room, fs.clone(), "/sys");
    sv.canon.store(true, core::sync::atomic::Ordering::Relaxed);
    fscore::serve::register(p, sv.clone());
    fscore::serve::set_poll_port(p);
    port::register_kernel_handler(p, dispatch);
    vfs_server::mnt::sb_get(sb);
    let dev = vfs_server::mnt::sb_dev(sb);
    vfs_server::register_mount_dev(slot, "/sys", p, "sysfs", "sysfs", dev, Default::default());
    *g = Some(Mnt { port: p, fs });
    0
}

/// The mounted tree (for hotplug notifications and tests).
pub fn tree() -> Option<Arc<Synth>> { MOUNT.lock().as_ref().map(|m| m.fs.clone()) }

pub fn port_of() -> Option<u32> { MOUNT.lock().as_ref().map(|m| m.port) }
