//! What the KVM body (`kernel/src/kvm`, compiled unchanged into this module) finds in its parent scope in the
//! kernel (`syscall.rs`): user-memory copies, the vfs/eventfd services, console output and the mmap vocabulary.
//! Everything is a forward to a `kapi_kvm_*` / `kapi_copy_*` of the kernel.
use core::sync::atomic::{AtomicUsize, Ordering};
use kmod_abi::kvm::*;
use kmod_abi::sys;

pub fn serial_print_str(s: &str) { kmod_kapi::serial_raw(s) }

/// `mmap` placement of the candidate address (the kernel's `MmapCand`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MmapCand { Any, Hint, Exact }

/// The module hands the mmap `prot` mask to the kernel, which turns it into page flags there.
pub type PageFlags = usize;
#[inline(always)] pub fn prot_to_page_flags(prot: usize) -> PageFlags { prot }

pub mod ua {
    use super::sys;
    #[inline(always)] pub unsafe fn copy_from_user(dst: *mut u8, uaddr: usize, n: usize) -> i32 { unsafe { sys::kapi_copy_from_user(dst, uaddr, n) } }
    #[inline(always)] pub unsafe fn copy_to_user(uaddr: usize, src: *const u8, n: usize) -> i32 { unsafe { sys::kapi_copy_to_user(uaddr, src, n) } }
}

pub mod vfs {
    use super::*;

    /// Which eventfd: opaque here, the kernel made it with `SlotId::to_bits`.
    #[derive(Clone, Copy)]
    pub struct SlotId(usize);
    impl SlotId { pub fn to_bits(self) -> u64 { self.0 as u64 } pub fn from_bits(b: u64) -> SlotId { SlotId(b as usize) } }

    pub enum VnodeKind { KvmObj { id: u32 }, DynamicDevice { port: u32 }, EventFd { slot: SlotId }, Other }

    fn owner() -> kmod_abi::KmodId { kmod_kapi::owner() }

    pub fn vfs_get_node_kind(pid: u32, fd: usize) -> Option<VnodeKind> {
        let mut o = KKvmFd { kind: 0, a: 0, slot: 0 };
        if !unsafe { sys::kapi_kvm_fd_kind(pid, fd, &mut o) } { return None; }
        Some(match o.kind {
            KKVM_FD_KVM_OBJ => VnodeKind::KvmObj { id: o.a },
            KKVM_FD_DEVICE => VnodeKind::DynamicDevice { port: o.a },
            KKVM_FD_EVENTFD => VnodeKind::EventFd { slot: SlotId(o.slot) },
            _ => VnodeKind::Other,
        })
    }
    pub fn kvm_obj_of_fd(pid: u32, fd: usize) -> Option<u32> {
        let mut id = 0u32;
        if unsafe { sys::kapi_kvm_obj_of_fd(pid, fd, &mut id) } { Some(id) } else { None }
    }
    pub fn install_kvm_obj(pid: u32, id: u32) -> isize { unsafe { sys::kapi_kvm_install_obj(owner(), pid, id) } }
    pub fn register_device(_path: &'static str, port: u32, _dev_id: u32, _major: u32, _minor: u32) {
        // The kernel registers /dev/kvm (10:232) itself.
        unsafe { sys::kapi_kvm_register_device(owner(), port) };
    }
    pub fn eventfd_slot_ref(slot: SlotId) { unsafe { sys::kapi_kvm_eventfd(owner(), 0, slot.0) } }
    pub fn eventfd_slot_unref(slot: SlotId) { unsafe { sys::kapi_kvm_eventfd(owner(), 1, slot.0) } }
    pub fn eventfd_slot_signal(slot: SlotId) { unsafe { sys::kapi_kvm_eventfd(owner(), 2, slot.0) } }
    pub fn eventfd_slot_drain(slot: SlotId) { unsafe { sys::kapi_kvm_eventfd(owner(), 3, slot.0) } }

    // Hooks the kernel calls back through the ops table (`kapi_kvm_hook` installs its trampolines).
    static EVENTFD_HOOK: AtomicUsize = AtomicUsize::new(0);
    static OBJ_GET: AtomicUsize = AtomicUsize::new(0);
    static OBJ_PUT: AtomicUsize = AtomicUsize::new(0);
    static OBJ_COUNT: AtomicUsize = AtomicUsize::new(0);
    pub fn eventfd_set_hook(f: Option<fn(SlotId)>) {
        EVENTFD_HOOK.store(f.map_or(0, |f| f as usize), Ordering::Release);
        unsafe { sys::kapi_kvm_hook(owner(), 3, f.is_some()) };
    }
    pub fn set_kvm_hooks(get: fn(u32), put: fn(u32), count: fn() -> usize) {
        OBJ_GET.store(get as usize, Ordering::Release);
        OBJ_PUT.store(put as usize, Ordering::Release);
        OBJ_COUNT.store(count as usize, Ordering::Release);
        unsafe { sys::kapi_kvm_hook(owner(), 2, true) };
    }
    pub(crate) fn call_eventfd(slot: usize) {
        let p = EVENTFD_HOOK.load(Ordering::Acquire);
        if p != 0 { unsafe { core::mem::transmute::<usize, fn(SlotId)>(p)(SlotId(slot)) } }
    }
    pub(crate) fn call_obj_get(id: u32) { let p = OBJ_GET.load(Ordering::Acquire); if p != 0 { unsafe { core::mem::transmute::<usize, fn(u32)>(p)(id) } } }
    pub(crate) fn call_obj_put(id: u32) { let p = OBJ_PUT.load(Ordering::Acquire); if p != 0 { unsafe { core::mem::transmute::<usize, fn(u32)>(p)(id) } } }
    pub(crate) fn call_obj_count() -> usize { let p = OBJ_COUNT.load(Ordering::Acquire); if p == 0 { 0 } else { unsafe { core::mem::transmute::<usize, fn() -> usize>(p)() } } }
}
