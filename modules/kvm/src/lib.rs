//! KVM (`/dev/kvm`) as a loadable module (modsplit2 K5, CONFIG_KVM=m). The body is the SAME source as the
//! built-in one (`kernel/src/kvm`, `#[path]`-included below); only its seam differs: `kenv.rs` here forwards to
//! the kernel's `kapi_kvm_*` group, `shim.rs` provides the user-copy / vfs / console names the body finds in
//! its parent scope in the kernel. The kernel keeps the host substrate (EL2/VHE entry, vectors, world switch,
//! VMRUN) and the facade `kernel/src/kvm_slot.rs`; this module registers the `KKvmOps` table
//! (`kapi_kvm_register`, which runs `init`: probe, `/dev/kvm` port + node). Permanent (no `exit`): guests,
//! stage-2 tables and eventfds are never unwound, so `rmmod kvm` answers EBUSY. Autoloads on the first open of
//! `/dev/kvm` (char 10:232; the boot `devnode` row makes the node exist before the module does).
#![no_std]
#![allow(dead_code, unused_imports, unused_variables, unused_mut, unused_unsafe)]

extern crate alloc;
extern crate kvm as kvm_hw;

use core::sync::atomic::{AtomicUsize, Ordering};
use kmod_abi::kvm::*;

mod shim;
pub use shim::*;
// The kernel's IPC message (pure data, repr(C)): the /dev/kvm port handler's argument and reply.
#[path = "../../../ipc/src/message.rs"]
mod message;
pub use message::Message;

#[cfg(target_arch = "aarch64")]
#[path = "../../../arch/aarch64/src/kvm/vgic_hw.rs"]
mod vgic_hw;

#[path = "../../../kernel/src/kvm/mod.rs"]
mod body;
use body::kenv;

kmod_rt::module! {
    name: "kvm",
    init: init,
    alias: ["char 10 232", "devnode kvm 10 232 0666"]
}

/// Source of `KKvmOps::mte_copy` (aarch64): the body's tag-copy function, set by `kenv::a64::mtetag_set_copy_hook`.
pub(crate) static MTE_COPY: AtomicUsize = AtomicUsize::new(0);

extern "C" fn o_init() -> i32 { body::init(); 0 }
extern "C" fn o_intercept(pid: u32, fd: usize, cmd: usize, arg: usize, out: *mut isize) -> bool {
    match body::intercept(pid, fd, cmd, arg) { Some(r) => { unsafe { *out = r }; true } None => false }
}
extern "C" fn o_mmap_vcpu(pid: u32, fd: usize, len: usize, off: usize, flags: usize, prot: usize, virt: usize, place: u32, out: *mut isize) -> bool {
    let place = match place { KKVM_PLACE_HINT => MmapCand::Hint, KKVM_PLACE_EXACT => MmapCand::Exact, _ => MmapCand::Any };
    match body::mmap_vcpu(pid, fd, len, off, flags, prot, virt, place) { Some(r) => { unsafe { *out = r }; true } None => false }
}
extern "C" fn o_range_invalidate(as_id: usize, va: usize, len: usize) { kenv::call_range_invalidate(as_id, va, len) }
extern "C" fn o_mte_copy(src: usize, dst: usize) -> bool {
    let p = MTE_COPY.load(Ordering::Acquire);
    if p == 0 { false } else { unsafe { core::mem::transmute::<usize, fn(usize, usize) -> bool>(p)(src, dst) } }
}
extern "C" fn o_port_handler(msg: *const u8, caller: u32, target: u32, out: *mut u8) {
    let m = unsafe { &*(msg as *const Message) };
    let r = kenv::call_port_handler(m, caller, target).unwrap_or_else(|| { let mut e = Message::empty(); e.data[0..8].copy_from_slice(&(-25i64 as u64).to_le_bytes()); e });
    unsafe { (out as *mut Message).write(r) };
}
extern "C" fn o_obj_get(id: u32) { vfs::call_obj_get(id) }
extern "C" fn o_obj_put(id: u32) { vfs::call_obj_put(id) }
extern "C" fn o_obj_count() -> usize { vfs::call_obj_count() }
extern "C" fn o_eventfd_write(slot: usize) { vfs::call_eventfd(slot) }

static OPS: KKvmOps = KKvmOps {
    size: core::mem::size_of::<KKvmOps>() as u32,
    version: KKVM_ABI_VERSION,
    _pad: 0,
    init: o_init,
    intercept: o_intercept,
    mmap_vcpu: o_mmap_vcpu,
    range_invalidate: o_range_invalidate,
    mte_copy: o_mte_copy,
    port_handler: o_port_handler,
    obj_get: o_obj_get,
    obj_put: o_obj_put,
    obj_count: o_obj_count,
    eventfd_write: o_eventfd_write,
};

fn init() -> i32 {
    kenv::init_phys_offset();
    // The kernel runs `o_init` (the body's `init`: probe, /dev/kvm port + node) and publishes the table only if it
    // succeeded; a refusal (CONFIG_KVM is not =m, a table already registered) leaves everything as found.
    let r = unsafe { kmod_abi::sys::kapi_kvm_register(kmod_kapi::owner(), &OPS as *const KKvmOps as *const u8, core::mem::size_of::<KKvmOps>()) };
    if r != 0 { kmod_rt::kerr!("kvm: register refused ({})", r); }
    r
}
