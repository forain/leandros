//! ABI of the `kvm` module's seam with the kernel (modsplit2 K4). `KKvmOps` is the table the module hands
//! to `kapi_kvm_register`; the kernel facade (`kernel/src/kvm_slot.rs`) calls through it. Every entry is a
//! plain `extern "C"` function over scalars and raw pointers: Rust signatures (closures, `Message`, enums)
//! never cross. Permanent module (`RegKind::KVM`): the table is published once and never withdrawn.

/// Bumped on any change to `KKvmOps` or `KKvmFd`.
pub const KKVM_ABI_VERSION: u32 = 1;

/// `place` values of `KKvmOps::mmap_vcpu` (the kernel's `MmapCand`).
pub const KKVM_PLACE_ANY: u32 = 0;
pub const KKVM_PLACE_HINT: u32 = 1;
pub const KKVM_PLACE_EXACT: u32 = 2;

/// `KKvmFd::kind`.
pub const KKVM_FD_OTHER: u32 = 0;
pub const KKVM_FD_KVM_OBJ: u32 = 1;
/// A dynamic device node; `a` is its port.
pub const KKVM_FD_DEVICE: u32 = 2;
/// An eventfd; `slot` is its name, all 64 bits of it.
pub const KKVM_FD_EVENTFD: u32 = 3;

/// What `kapi_kvm_fd_kind` reports for a descriptor (`a`: object id or port, `slot`: eventfd, per `kind`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KKvmFd { pub kind: u32, pub a: u32, pub slot: usize }

/// The kernel services `/dev/kvm` needs from the module. Header first (read as raw words before the
/// pointers are formed): `size` = `size_of::<KKvmOps>()`, `version` = `KKVM_ABI_VERSION`. Every entry is non-null.
#[repr(C)]
pub struct KKvmOps {
    pub size: u32,
    pub version: u32,
    pub _pad: u64,
    /// Boot half of the body: backend probe, /dev/kvm port + node. Called once by `kapi_kvm_register`.
    pub init: extern "C" fn() -> i32,
    /// `ioctl` on `/dev/kvm` or a KVM object fd (`0xAE` commands only). true = handled, result in `*out`.
    pub intercept: extern "C" fn(pid: u32, fd: usize, cmd: usize, arg: usize, out: *mut isize) -> bool,
    /// `mmap` of a vCPU fd (kvm_run page / dirty ring). true = handled, result in `*out`. `place`: `KKVM_PLACE_*`.
    pub mmap_vcpu: extern "C" fn(pid: u32, fd: usize, len: usize, off: usize, flags: usize, prot: usize,
                                 virt: usize, place: u32, out: *mut isize) -> bool,
    /// munmap/mprotect of a range of address space `as_id`: zap the stage-2 / NPT mappings of it.
    pub range_invalidate: extern "C" fn(as_id: usize, va: usize, len: usize),
    /// Copy MTE allocation tags frame `src` -> frame `dst` (physical); false = failed.
    pub mte_copy: extern "C" fn(src: usize, dst: usize) -> bool,
    /// Kernel handler of the /dev/kvm port: `msg`/`out` are `ipc::Message` (472 bytes, repr(C)).
    pub port_handler: extern "C" fn(msg: *const u8, caller: u32, target: u32, out: *mut u8),
    /// vfs hooks for KVM object fds: dup, close, live count.
    pub obj_get: extern "C" fn(id: u32),
    pub obj_put: extern "C" fn(id: u32),
    pub obj_count: extern "C" fn() -> usize,
    /// A write to an eventfd slot that has an irqfd attached.
    pub eventfd_write: extern "C" fn(slot: usize),
}

const _: () = assert!(core::mem::size_of::<KKvmOps>() == 16 + 10 * core::mem::size_of::<usize>() || core::mem::size_of::<usize>() != 8);
const _: () = assert!(core::mem::size_of::<KKvmFd>() == 16 || core::mem::size_of::<usize>() != 8);
