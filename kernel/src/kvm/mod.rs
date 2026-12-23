//! KVM-compatible hypervisor, kernel glue (kvm-plan D2/D3; lane kvm-dev).
//!
//! Built with `drv-kvm`. The core (ioctl dispatch, memslots, dirty log/ring, irqfd, ioeventfd,
//! vCPU plumbing, kvm_run page) is architecture-neutral; the backend is `aarch64/` (active only
//! when the kernel runs at EL2 with VHE) or `x86/` (stub until the svm lanes: /dev/kvm absent). Files: `dev.rs` (/dev/kvm system ioctls), `vm.rs` (VM,
//! stage 2, VM ioctls), `vcpu.rs` (vCPU ioctls, kvm_run page), `memslot.rs`
//! (memslots, stage-2 fault, invalidate hook), `eventfd.rs` (IOEVENTFD),
//! `device.rs` (CREATE_DEVICE), `iface.rs` (seams to kvm-switch/-sysreg/-vgic/-run),
//! `aarch64/{arch,vgicdev,run,timer,kick,mte,vmarch}.rs` (arm64 backend: vCPU state, vGIC, KVM_RUN, VMID/TLB).
use super::*;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use spin::Mutex;
use ::kvm::abi::*;
use ::kvm::abi::cap;

mod dev;
mod device;
mod dirty;
mod eventfd;
mod iface;
#[cfg(not(feature = "kmod-body"))]
pub(crate) mod kenv;
#[cfg(feature = "kmod-body")]
#[path = "../../../modules/kvm/src/kenv.rs"]
pub(crate) mod kenv;
mod irqfd;
mod memslot;
mod ring;
#[cfg(target_arch = "aarch64")]
mod sleeplock;
mod vcpu;
mod vm;

#[cfg(target_arch = "aarch64")]
#[path = "aarch64/mod.rs"]
mod archm;
#[cfg(target_arch = "x86_64")]
#[path = "x86/mod.rs"]
mod archm;

pub use device::Device;
pub use iface::*;
#[allow(unused_imports)]
pub use memslot::FaultErr;
pub use vcpu::Vcpu;
pub use vm::Vm;

pub const K_VM: u32 = 1;
pub const K_VCPU: u32 = 2;
pub const K_DEV: u32 = 3;

pub enum Obj { Vm(Arc<Vm>), Vcpu(Arc<Vcpu>), Dev(Arc<Device>) }
impl Clone for Obj {
    fn clone(&self) -> Obj {
        match self { Obj::Vm(v) => Obj::Vm(v.clone()), Obj::Vcpu(v) => Obj::Vcpu(v.clone()), Obj::Dev(v) => Obj::Dev(v.clone()) }
    }
}

struct Entry { obj: Obj, refs: usize }
static OBJS: Mutex<BTreeMap<u32, Entry>> = Mutex::new(BTreeMap::new());
static SERIAL: AtomicU32 = AtomicU32::new(1);
static KVM_PORT: AtomicU32 = AtomicU32::new(u32::MAX);

pub(crate) fn next_serial() -> u32 { SERIAL.fetch_add(1, Ordering::Relaxed) & 0x0fff_ffff }
pub(crate) fn obj_id(kind: u32, serial: u32) -> u32 { kind << 28 | (serial & 0x0fff_ffff) }

/// Register `obj` (one reference, moved to the fd) and install its fd. On
/// failure the object is dropped again.
pub(crate) fn install(pid: u32, kind: u32, serial: u32, obj: Obj) -> isize {
    let id = obj_id(kind, serial);
    OBJS.lock().insert(id, Entry { obj, refs: 1 });
    let fd = vfs::install_kvm_obj(pid, id);
    if fd < 0 { obj_put(id); }
    fd
}

/// vfs hook: an fd for `id` was duplicated.
pub fn obj_get(id: u32) {
    if let Some(e) = OBJS.lock().get_mut(&id) { e.refs += 1; }
}

/// vfs hook: live KVM objects (for /proc/kobjcount).
pub fn obj_count() -> usize { OBJS.lock().len() }

/// vfs hook: an fd for `id` closed. The last one drops the object (outside the lock).
pub fn obj_put(id: u32) {
    let gone = {
        let mut t = OBJS.lock();
        match t.get_mut(&id) {
            Some(e) if e.refs > 1 => { e.refs -= 1; None }
            Some(_) => t.remove(&id),
            None => None,
        }
    };
    drop(gone);
}

fn lookup(id: u32) -> Option<Obj> { OBJS.lock().get(&id).map(|e| e.obj.clone()) }

pub(crate) fn rd<T: Copy>(arg: usize) -> Result<T, isize> {
    let mut v = core::mem::MaybeUninit::<T>::uninit();
    if unsafe { ua::copy_from_user(v.as_mut_ptr() as *mut u8, arg, core::mem::size_of::<T>()) } != 0 { return Err(-14); }
    Ok(unsafe { v.assume_init() })
}

pub(crate) fn wr<T>(arg: usize, v: &T) -> isize {
    if unsafe { ua::copy_to_user(arg, v as *const T as *const u8, core::mem::size_of::<T>()) } != 0 { -14 } else { 0 }
}

pub(crate) fn check_extension(c: u32, vgic: bool) -> i32 {
    if let Some(r) = archm::check_extension(c) { return r; }
    cap::answer(c, archm::ipa_max_bits(), vgic)
}

/// Boot: /dev/kvm exists only where the backend says the host can run guests (aarch64: a VHE host,
/// kernel at EL2 with E2H=1; x86: not yet).
pub(crate) fn init() {
    archm::early();
    if !archm::host_ready() { return; }
    let Some(port) = kenv::port_create() else { return };
    if !kenv::port_register_handler(port, dev::handle) { return; }
    KVM_PORT.store(port, Ordering::Release);
    archm::install_backends();
    vfs::set_kvm_hooks(obj_get, obj_put, obj_count);
    kenv::set_range_invalidate_hook(memslot::invalidate);
    vfs::register_device("/dev/kvm", port, 0, 10, 232);
    serial_print_str("[KVM] /dev/kvm registered (EL2/VHE host)\n");
    archm::post_init();
}

/// While it lives, a kill of the thread group waits for this thread (`kenv::must_finish`): declared before the first
/// reference to a KVM object, so it is dropped after the last one.
struct Finish;
impl Finish { fn begin() -> Finish { kenv::must_finish(true); Finish } }
impl Drop for Finish { fn drop(&mut self) { kenv::must_finish(false); } }

/// Longest sleep of a vCPU: a group stop does not wake a thread inside [`Finish`], so it has to look by itself.
pub(crate) const MAX_BLOCK_NS: u64 = 100_000_000;

/// sys_ioctl hook (next to `syncfile_ioctl::intercept`): every `0xAE` ioctl on
/// /dev/kvm or a KVM object fd. `None` leaves everything else to the VFS.
pub(crate) fn intercept(pid: u32, fd: usize, cmd: usize, arg: usize) -> Option<isize> {
    if (cmd >> 8) & 0xff != ::kvm::abi::ioctl::KVMIO { return None; }
    match vfs::vfs_get_node_kind(pid, fd)? {
        vfs::VnodeKind::KvmObj { id } => {
            let _finish = Finish::begin();
            let obj = lookup(id)?;
            let r = match &obj {
                Obj::Vm(v) => vm::ioctl(v, pid, cmd, arg),
                Obj::Vcpu(v) => vcpu::ioctl(v, pid, cmd, arg),
                Obj::Dev(d) => device::ioctl(d, pid, cmd, arg),
            };
            Some(r) // `obj` drops here, then `_finish`
        }
        vfs::VnodeKind::DynamicDevice { port, .. } if port == KVM_PORT.load(Ordering::Acquire) => {
            let _finish = Finish::begin(); // KVM_CREATE_VM holds a new VM before its fd exists
            Some(dev::ioctl(pid, cmd, arg))
        }
        _ => None,
    }
}

/// sys_mmap hook: mapping a vCPU fd gives the `kvm_run` page (MAP_SHARED, RW, NX).
/// `None` = not a KVM fd (the normal mmap path continues).
pub(crate) fn mmap_vcpu(pid: u32, fd: usize, len: usize, off: usize, flags: usize, prot: usize,
                        virt: usize, place: MmapCand) -> Option<isize> {
    const MAP_SHARED: usize = 1;
    const MAP_FIXED: usize = 0x10;
    // No VM alive (a vCPU fd keeps its VM alive): no fd of ours can be a vCPU, so skip the
    // fd-table lookup on every file mmap.
    if vm::NVMS.load(Ordering::Acquire) == 0 { return None; }
    let id = vfs::kvm_obj_of_fd(pid, fd)?;
    let _finish = Finish::begin();
    let Some(Obj::Vcpu(v)) = lookup(id) else { return Some(-19) }; // ENODEV: only vCPU fds map
    if kenv::tgid_of(pid) != v.vm.tgid { return Some(-5); }
    if flags & MAP_SHARED == 0 || prot & 4 != 0 { return Some(-22); }
    // Offset 0: the kvm_run page. Offset KVM_DIRTY_LOG_PAGE_OFFSET pages: the dirty ring (needs the
    // ring enabled before the vCPU was created; writable, userspace sets the RESET flags).
    let frames: Vec<usize> = if off == 0 {
        if len > archm::mmap_size() { return Some(-22); }
        if v.pio_pa != 0 { alloc::vec![v.run_pa, v.pio_pa] } else { alloc::vec![v.run_pa] }
    } else if off == KVM_DIRTY_LOG_PAGE_OFFSET << 12 {
        let Some(r) = v.ring.as_ref() else { return Some(-22) };
        if len == 0 || (len + 4095) / 4096 > r.pages().len() { return Some(-22); }
        r.pages()[..(len + 4095) / 4096].to_vec()
    } else { return Some(-22) };
    let pf = prot_to_page_flags(prot);
    for &pa in &frames { kenv::pageref_inc(pa); } // the VMA's references (moved into map_shared_frames)
    let (consumed, mapped) = kenv::map_shared_frames(virt, len, flags & MAP_FIXED != 0, place, &frames, pf);
    Some(match mapped {
        Some(at) => at as isize,
        None => { if !consumed { for &pa in &frames { kenv::pageref_unref_or_free(pa); } } -12 }
    })
}
