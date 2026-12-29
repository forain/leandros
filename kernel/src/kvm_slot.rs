//! Facade between the core kernel and the KVM body (modsplit2 K4). The core (`init.rs`, `sys_ioctl`, `sys_mmap`)
//! calls only these three functions.
//!  * `drv-kvm` (CONFIG_KVM=y): `#[inline(always)]` forwards to `syscall::kvm_dev`: the generated code is the
//!    direct call it replaced.
//!  * `mod-kvm` (CONFIG_KVM=m): the `kvm` module publishes a `KKvmOps` table through `kapi_kvm_register`
//!    (permanent: never withdrawn, so a caller never races an unload). A null table answers like KVM=n
//!    (ioctl/mmap fall through to the VFS, no /dev/kvm). The hook trampolines below are what the kernel
//!    installs into sched/mm/vfs/ipc on the module's behalf (`kapi_kvm_hook`); they call the table without a gate,
//!    but as the module (`sched::kmodgen::Entered`).
//!  * neither: inert stubs.
#[cfg(any(feature = "drv-kvm", feature = "mod-kvm"))]
use crate::syscall::MmapCand;

#[cfg(feature = "drv-kvm")]
mod imp {
    use super::*;
    #[inline(always)] pub fn init() { crate::syscall::kvm_dev::init() }
    #[inline(always)] pub fn intercept(pid: u32, fd: usize, cmd: usize, arg: usize) -> Option<isize> { crate::syscall::kvm_dev::intercept(pid, fd, cmd, arg) }
    #[inline(always)]
    pub fn mmap_vcpu(pid: u32, fd: usize, len: usize, off: usize, flags: usize, prot: usize, virt: usize, place: MmapCand) -> Option<isize> {
        crate::syscall::kvm_dev::mmap_vcpu(pid, fd, len, off, flags, prot, virt, place)
    }
}

#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
mod imp {
    use super::*;
    use core::sync::atomic::{AtomicPtr, AtomicU16, AtomicU32, Ordering};
    use ipc::message::Message;
    use kmod_abi::kvm::*;

    static TABLE: AtomicPtr<KKvmOps> = AtomicPtr::new(core::ptr::null_mut());
    /// Generation of the module behind the table (0 = none yet).
    static OWNER: AtomicU16 = AtomicU16::new(0);

    static BUSY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    /// Start a registration: false = one is running or the table is already published.
    pub fn begin() -> bool {
        if !TABLE.load(Ordering::Acquire).is_null() { return false; }
        BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
    /// The registration failed: nothing is published.
    pub fn abort() { BUSY.store(false, Ordering::Release); }
    /// Publish the table of module generation `owner` (init succeeded). Permanent: never cleared. The owner comes first: a
    /// hook may enter the module as soon as the table is visible.
    pub fn publish(owner: u16, t: &'static KKvmOps) { OWNER.store(owner, Ordering::Relaxed); TABLE.store(t as *const KKvmOps as *mut KKvmOps, Ordering::Release); BUSY.store(false, Ordering::Release); }
    #[inline(always)] fn table() -> Option<&'static KKvmOps> { unsafe { TABLE.load(Ordering::Acquire).as_ref() } }

    /// Boot: nothing to do; the module's `init` (run by `kapi_kvm_register`) brings /dev/kvm up.
    #[inline(always)] pub fn init() {}

    pub fn intercept(pid: u32, fd: usize, cmd: usize, arg: usize) -> Option<isize> {
        if (cmd >> 8) & 0xff != 0xAE { return None; }
        let t = table()?;
        let mut r = 0isize;
        if (t.intercept)(pid, fd, cmd, arg, &mut r) { Some(r) } else { None }
    }
    pub fn mmap_vcpu(pid: u32, fd: usize, len: usize, off: usize, flags: usize, prot: usize, virt: usize, place: MmapCand) -> Option<isize> {
        let t = table()?;
        let place = match place { MmapCand::Any => KKVM_PLACE_ANY, MmapCand::Hint => KKVM_PLACE_HINT, MmapCand::Exact => KKVM_PLACE_EXACT };
        let mut r = 0isize;
        if (t.mmap_vcpu)(pid, fd, len, off, flags, prot, virt, place, &mut r) { Some(r) } else { None }
    }

    // Hook trampolines (installed by `kapi_kvm_hook`). The kernel can reach them from inside another module (write-back of a
    // file system that is one ends in `range_invalidate`), so each runs as the kvm module: the kernel refuses its calls under
    // another generation. `intercept` and `mmap_vcpu` are system calls, which no module is under.
    #[inline(always)]
    fn enter() -> Option<(&'static KKvmOps, sched::kmodgen::Entered)> {
        table().map(|t| (t, sched::kmodgen::Entered::enter(OWNER.load(Ordering::Relaxed))))
    }
    pub(crate) fn range_invalidate_tramp(as_id: usize, va: usize, len: usize) { if let Some((t, _in)) = enter() { (t.range_invalidate)(as_id, va, len) } }
    #[allow(dead_code)]
    pub(crate) fn mte_copy_tramp(src: usize, dst: usize) -> bool { enter().map_or(false, |(t, _in)| (t.mte_copy)(src, dst)) }
    pub(crate) fn port_handler_tramp(msg: &Message, caller: u32, target: u32) -> Message {
        let mut out = Message::empty();
        match enter() {
            Some((t, _in)) => (t.port_handler)(msg as *const Message as *const u8, caller, target, &mut out as *mut Message as *mut u8),
            None => out.data[0..8].copy_from_slice(&(-25i64 as u64).to_le_bytes()),
        }
        out
    }
    pub(crate) fn obj_get_tramp(id: u32) { if let Some((t, _in)) = enter() { (t.obj_get)(id) } }
    pub(crate) fn obj_put_tramp(id: u32) { if let Some((t, _in)) = enter() { (t.obj_put)(id) } }
    pub(crate) fn obj_count_tramp() -> usize { enter().map_or(0, |(t, _in)| (t.obj_count)()) }
    pub(crate) fn eventfd_write_tramp(slot: vfs_server::SlotId) { if let Some((t, _in)) = enter() { (t.eventfd_write)(slot.to_bits() as usize) } }

    /// Calls of the module without a result (unpin, free, TLB flush) that the kernel refused: each leaks or leaves a stale
    /// translation, so there must be none. `ktest=kvmgen` reads it.
    static REFUSED: AtomicU32 = AtomicU32::new(0);
    #[cold]
    pub(crate) fn note_refused() { REFUSED.fetch_add(1, Ordering::Relaxed); }
    /// Generation of the module behind the table, once it is there.
    pub(crate) fn owner() -> Option<u16> { table().map(|_| OWNER.load(Ordering::Relaxed)) }
    pub(crate) fn refused() -> u32 { REFUSED.load(Ordering::Relaxed) }
}

#[cfg(not(any(feature = "drv-kvm", feature = "mod-kvm")))]
mod imp {
    #[inline(always)] pub fn init() {}
    #[inline(always)] pub fn intercept(_pid: u32, _fd: usize, _cmd: usize, _arg: usize) -> Option<isize> { None }
}

pub use imp::*;
