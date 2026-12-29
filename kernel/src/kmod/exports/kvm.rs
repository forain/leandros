//! kapi exports for the `kvm` module (modsplit2 K4). Real bodies only with CONFIG_KVM=m (`mod-kvm`); every other
//! config exports nothing here (no symbols, no code: a kernel with KVM=y or n is byte-identical to one without
//! this file). The module registers its `KKvmOps` once (`RegKind::KVM`, permanent: guests, stage-2 tables and
//! eventfds are never unwound). Each `kapi_kvm_*` is one function of `kvm::kenv` (the body's seam) turned into a
//! flat `extern "C"` call; the module-side kenv forwards to these. Read-only / per-exit services carry no owner;
//! everything that changes kernel state or touches the world switch checks the lock-free `OwnerCache`.
use super::*;
#[cfg(feature = "mod-kvm")]
use crate::kmod::registry;

#[cfg(feature = "mod-kvm")]
static KVM_OWNER: registry::OwnerCache = registry::OwnerCache::new("kvm");
#[cfg(feature = "mod-kvm")]
pub(super) fn unbind_owner(id: KmodId) { KVM_OWNER.unbind(id); }
#[cfg(not(feature = "mod-kvm"))]
pub(super) fn unbind_owner(_id: KmodId) {}

#[cfg(feature = "mod-kvm")]
mod imp {
    use super::*;
    use kmod_abi::kvm::*;
    use crate::kmod::gate;
    use vfs_server as vfs;

    #[inline(always)] fn ok(owner: KmodId) -> bool { KVM_OWNER.is(owner) }
    /// For calls without a result: the module cannot see a refusal, so it is counted.
    #[inline(always)] fn ok_or_note(owner: KmodId) -> bool { let r = ok(owner); if !r { crate::kvm_slot::note_refused() } r }
    #[inline(always)] unsafe fn out<T>(p: *mut T, v: T) { if !p.is_null() { unsafe { p.write(v) } } }

    // ---- registration ----

    /// Hand over the ops table and run its `init`. 0/`init`'s result, -1 not the module `kvm`, -22 bad table
    /// (size/version/null entry), -16 already registered or registering; a failed `init` leaves nothing published.
    #[no_mangle]
    pub extern "C" fn kapi_kvm_register(owner: KmodId, ops: *const u8, size: usize) -> i32 {
        let want = core::mem::size_of::<KKvmOps>();
        if ops.is_null() || size < want || (ops as usize) % core::mem::align_of::<KKvmOps>() != 0 { return -22; }
        if !KVM_OWNER.bind(owner) { return -1; }
        let hdr = ops as *const u32;
        let (t_size, t_ver) = unsafe { (*hdr, *hdr.add(1)) };
        if t_size as usize != want || t_ver != KKVM_ABI_VERSION { return -22; }
        // Every entry after the 16-byte header is a function pointer: none may be null.
        let words = ops as *const usize;
        for i in 2..want / core::mem::size_of::<usize>() { if unsafe { *words.add(i) } == 0 { return -22; } }
        let t: &'static KKvmOps = unsafe { &*(ops as *const KKvmOps) };
        // Publish only after `init` succeeded: a failed init leaves the table null (every trampoline, ioctl and
        // mmap answers like KVM=n) and nothing of the module registered, so its pages may be freed. Hooks `init`
        // already installed are kernel trampolines that read the (null) table: inert.
        if !crate::kvm_slot::begin() { return -16; }
        let r = (t.init)();
        if r != 0 { crate::kvm_slot::abort(); return if r < 0 { r } else { -5 }; }
        crate::kvm_slot::publish(gate::owner(owner).0, t);
        registry::note_registration(gate::owner(owner), RegKind::KVM, 0);
        0
    }

    /// Install a kernel hook that calls back into the module's table (or, `which` 4, the in-kernel host IRQ
    /// plumbing). 0 range-invalidate, 1 MTE tag copy, 2 vfs obj get/put/count, 3 eventfd write (`on`), 4 kick
    /// hook + GIC SGI/PPI handlers (aarch64) / kick hook (x86). false = not the module or bad `which`.
    #[no_mangle]
    pub extern "C" fn kapi_kvm_hook(owner: KmodId, which: u32, on: bool) -> bool {
        if !ok(owner) { return false; }
        match which {
            0 => mm::vmm::set_range_invalidate_hook(crate::kvm_slot::range_invalidate_tramp),
            #[cfg(target_arch = "aarch64")]
            1 => mm::mtetag::set_copy_hook(crate::kvm_slot::mte_copy_tramp),
            2 => vfs::set_kvm_hooks(crate::kvm_slot::obj_get_tramp, crate::kvm_slot::obj_put_tramp, crate::kvm_slot::obj_count_tramp),
            3 => vfs::eventfd_set_hook(if on { Some(crate::kvm_slot::eventfd_write_tramp) } else { None }),
            #[cfg(target_arch = "aarch64")]
            4 => {
                use arch_aarch64::gic;
                fn noop() {}
                fn vtimer_ppi() { gic::ppi_set_enabled(gic::ppi_virt_timer_guest(), false); }
                fn kick_cpu(cpu: usize) { gic::send_sgi(cpu, gic::SGI_KVM_KICK); }
                gic::register_handler(gic::SGI_KVM_KICK, noop);
                gic::register_handler(gic::PPI_KVM_MAINT, noop);
                gic::register_handler(gic::ppi_virt_timer_guest(), vtimer_ppi);
                sched::set_kvm_kick_hook(kick_cpu);
            }
            #[cfg(target_arch = "x86_64")]
            4 => sched::set_kvm_kick_hook(|cpu| arch_x86_64::kvm::svm::kick(cpu)),
            _ => return false,
        }
        true
    }

    // ---- sched ----
    #[no_mangle] pub extern "C" fn kapi_kvm_tgid_of(pid: u32) -> u32 { sched::tgid_of(pid) }
    #[no_mangle] pub extern "C" fn kapi_kvm_preempt_check() { sched::preempt_check_vcpu() }
    /// A deliverable signal, the exit of the thread group, or a group stop.
    #[no_mangle] pub extern "C" fn kapi_kvm_has_signal() -> bool { sched::signal::has_deliverable_signal() || sched::signal::stop_or_exit_pending() }
    #[no_mangle] pub extern "C" fn kapi_kvm_fatal_signal() -> bool { sched::signal::fatal_signal_pending_fast() }
    /// Begin / end a section that a kill or stop of the group waits for (balanced by the module, on one thread).
    #[no_mangle] pub extern "C" fn kapi_kvm_must_finish(on: bool) { if on { sched::ksync::must_finish_begin() } else { sched::ksync::must_finish_end() } }
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_monotonic_raw_ns() -> u64 { sched::monotonic_raw_ns() }
    #[no_mangle] pub extern "C" fn kapi_kvm_cpu_id() -> usize { unsafe { sched::cpu_id() } }
    #[no_mangle] pub extern "C" fn kapi_kvm_set_vcpu_mode(in_guest: bool) {
        sched::set_current_vcpu_mode(if in_guest { sched::task::VCPU_IN_GUEST } else { sched::task::VCPU_OUTSIDE })
    }
    #[no_mangle] pub extern "C" fn kapi_kvm_block_prepare(deadline_ns: u64, tag: u64) { sched::block_on_poll_prepare_masked(deadline_ns, tag) }
    #[no_mangle] pub extern "C" fn kapi_kvm_block_commit() { sched::block_on_poll_commit() }
    #[no_mangle] pub extern "C" fn kapi_kvm_block_cancel() { sched::block_on_poll_cancel() }
    #[no_mangle] pub extern "C" fn kapi_kvm_wake_tagged(tag: u64) { sched::wake_poll_tagged(tag) }
    #[no_mangle] pub extern "C" fn kapi_kvm_yield_now(reason: *const u8, len: usize) {
        let r = if reason.is_null() { "" } else { unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(reason, len)) } };
        sched::yield_now(r)
    }
    #[no_mangle] pub extern "C" fn kapi_kvm_prefault(hva: usize, write: bool) -> bool { sched::prefault_user_page_for(hva, write) }
    #[no_mangle] pub extern "C" fn kapi_kvm_irq_save() -> usize { sched::ksync::irq_save() }
    #[no_mangle] pub extern "C" fn kapi_kvm_irq_restore(flags: usize) { sched::ksync::irq_restore(flags) }

    // ---- address space ----
    /// Page-table root of the current address space into `*root`; false = none.
    #[no_mangle] pub extern "C" fn kapi_kvm_as_root(root: *mut usize) -> bool {
        match sched::with_current_address_space(|a| a.root()) { Some(r) => { unsafe { out(root, r) }; true } None => false }
    }
    /// The number of the current address space, which is never used again, into `*id`; false = none.
    #[no_mangle] pub extern "C" fn kapi_kvm_as_id(id: *mut u64) -> bool {
        match sched::with_current_address_space(|a| a.id) { Some(n) => { unsafe { out(id, n) }; true } None => false }
    }
    /// Pin the page at `hva` and run `cb(ctx, pa)` with the address space still locked. -1 = no address space or
    /// page not present (caller prefaults and retries), else `cb`'s result (`PIN_BAD` = 1 when `mte_check` and the VMA is not MTE-capable).
    #[no_mangle]
    pub extern "C" fn kapi_kvm_pin_user_page_with(owner: KmodId, hva: usize, write: bool, mte_check: bool,
                                                  cb: extern "C" fn(*mut u8, usize) -> u8, ctx: *mut u8) -> i32 {
        if !ok(owner) { return -1; }
        match sched::with_current_address_space_mut(|as_| {
            if mte_check && as_.vma_mte_allowed(hva) == Some(false) { return Some(1u8); }
            let pa = as_.pin_user_page(hva, write)?;
            Some(cb(ctx, pa))
        }).flatten() { Some(r) => r as i32, None => -1 }
    }
    /// Pin the 2 MiB from `hva` on as one physical block and run `cb(ctx, pa)` with the address space still locked. -1 = there
    /// is no such block, else `cb`'s result.
    #[cfg(target_arch = "x86_64")]
    #[no_mangle]
    pub extern "C" fn kapi_kvm_pin_user_block_with(owner: KmodId, hva: usize, cb: extern "C" fn(*mut u8, usize) -> u8, ctx: *mut u8) -> i32 {
        if !ok(owner) { return -1; }
        sched::pin_user_block_with(hva, |pa| cb(ctx, pa)).map_or(-1, |r| r as i32)
    }
    /// Map `frames[..n]` shared into the current address space. Returns bit0 = references consumed, bit1 = mapped
    /// (`*at` = address). `prot` is the mmap PROT_* mask, `place` a `KKVM_PLACE_*`.
    #[no_mangle]
    pub extern "C" fn kapi_kvm_map_shared(owner: KmodId, virt: usize, len: usize, fixed: bool, place: u32, frames: *const usize, n: usize,
                                          prot: usize, at: *mut usize) -> u32 {
        if !ok(owner) || frames.is_null() { return 0; }
        let frames = unsafe { core::slice::from_raw_parts(frames, n) };
        let place = match place { KKVM_PLACE_HINT => crate::syscall::MmapCand::Hint, KKVM_PLACE_EXACT => crate::syscall::MmapCand::Exact, _ => crate::syscall::MmapCand::Any };
        let pf = crate::syscall::prot_to_page_flags(prot);
        let mut consumed = false;
        let r = sched::with_current_address_space_mut(|as_| {
            let a = if fixed { as_.unmap_range(virt, len); virt } else { crate::syscall::mmap_place(as_, virt, len, place)? };
            consumed = true;
            Some((as_.map_shared_frames(a, frames, pf), a))
        });
        let mut res = consumed as u32;
        if let Some(Some((true, a))) = r { unsafe { out(at, a) }; res |= 2; }
        res
    }
    /// Pin the page at `hva` in the current address space (`*pa`); false = no address space or not present.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_pin_user_page(owner: KmodId, hva: usize, write: bool, pa: *mut usize) -> bool {
        if !ok(owner) { return false; }
        match sched::with_current_address_space_mut(|as_| as_.pin_user_page(hva, write)).flatten() { Some(p) => { unsafe { out(pa, p) }; true } None => false }
    }
    /// Linux `kvm_vma_mte_allowed` over `[hva, hva+len)`.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_vma_range_mte(hva: u64, len: u64) -> bool {
        let end = hva.saturating_add(len);
        sched::with_current_address_space_mut(|as_| {
            let mut p = hva as usize;
            while (p as u64) < end {
                match as_.vma_mte_allowed(p) { Some(true) => {} Some(false) => return false, None => return true }
                p = as_.vma_end(p).unwrap_or(usize::MAX);
            }
            true
        }).unwrap_or(true)
    }

    // ---- mm ----
    #[no_mangle] pub extern "C" fn kapi_kvm_buddy_alloc(owner: KmodId, order: usize, pa: *mut usize) -> bool {
        if !ok(owner) { return false; }
        match mm::buddy::alloc(order) { Some(p) => { unsafe { out(pa, p) }; true } None => false }
    }
    #[no_mangle] pub extern "C" fn kapi_kvm_buddy_free(owner: KmodId, pa: usize, order: usize) { if ok_or_note(owner) { mm::kva::free_frames(pa, order, mm::kva::buddy_free) } }
    #[no_mangle] pub extern "C" fn kapi_kvm_pageref_inc(owner: KmodId, pa: usize) { if ok_or_note(owner) { mm::pageref::inc(pa) } }
    #[no_mangle] pub extern "C" fn kapi_kvm_pageref_unref(owner: KmodId, pa: usize) { if ok_or_note(owner) { mm::pageref::unref_or_free(pa, 0); } }
    #[no_mangle] pub extern "C" fn kapi_kvm_unpin_user_page(owner: KmodId, pa: usize) { if ok_or_note(owner) { mm::vmm::unpin_user_page(pa) } }

    // ---- ipc / vfs ----
    /// A new kernel-handled port (the /dev/kvm port); -1 = not the module or none.
    #[no_mangle] pub extern "C" fn kapi_kvm_port_create(owner: KmodId) -> i64 {
        if !ok(owner) { return -1; }
        ipc::port::create(0).map_or(-1, |p| p as i64)
    }
    /// Attach the table's `port_handler` to `port`.
    #[no_mangle] pub extern "C" fn kapi_kvm_port_attach(owner: KmodId, port: u32) -> bool {
        ok(owner) && ipc::port::register_kernel_handler(port, crate::kvm_slot::port_handler_tramp)
    }
    /// Register `/dev/kvm` (10:232) on `port`.
    #[no_mangle] pub extern "C" fn kapi_kvm_register_device(owner: KmodId, port: u32) -> bool {
        if !ok(owner) { return false; }
        vfs::register_device("/dev/kvm", port, 0, 10, 232);
        true
    }
    /// Install the fd of KVM object `id` in process `pid`: the fd or -errno.
    #[no_mangle] pub extern "C" fn kapi_kvm_install_obj(owner: KmodId, pid: u32, id: u32) -> isize {
        if !ok(owner) { return -1; }
        vfs::install_kvm_obj(pid, id)
    }
    /// Classify descriptor `fd` of `pid`; false = no such fd.
    #[no_mangle] pub extern "C" fn kapi_kvm_fd_kind(pid: u32, fd: usize, o: *mut KKvmFd) -> bool {
        let Some(k) = vfs::vfs_get_node_kind(pid, fd) else { return false };
        let r = match k {
            vfs::VnodeKind::KvmObj { id } => KKvmFd { kind: KKVM_FD_KVM_OBJ, a: id, slot: 0 },
            vfs::VnodeKind::DynamicDevice { port, .. } => KKvmFd { kind: KKVM_FD_DEVICE, a: port, slot: 0 },
            vfs::VnodeKind::EventFd { slot } => KKvmFd { kind: KKVM_FD_EVENTFD, a: 0, slot: slot.to_bits() as usize },
            _ => KKvmFd { kind: KKVM_FD_OTHER, a: 0, slot: 0 },
        };
        unsafe { out(o, r) };
        true
    }
    /// The KVM object id behind `fd`; false = not a KVM object fd.
    #[no_mangle] pub extern "C" fn kapi_kvm_obj_of_fd(pid: u32, fd: usize, id: *mut u32) -> bool {
        match vfs::kvm_obj_of_fd(pid, fd) { Some(i) => { unsafe { out(id, i) }; true } None => false }
    }
    /// eventfd slot ops: 0 ref, 1 unref, 2 signal, 3 drain.
    #[no_mangle] pub extern "C" fn kapi_kvm_eventfd(owner: KmodId, op: u32, slot: usize) {
        if !ok_or_note(owner) { return; }
        let slot = vfs::SlotId::from_bits(slot as u64);
        match op { 0 => vfs::eventfd_slot_ref(slot), 1 => vfs::eventfd_slot_unref(slot), 2 => vfs::eventfd_slot_signal(slot), 3 => vfs::eventfd_slot_drain(slot), _ => {} }
    }

    // ---- x86 (AMD SVM) ----
    /// `arch_x86_64::svm::Raw` (type-erased, same toolchain/source on both sides).
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_x86_raw(o: *mut u8) { unsafe { out(o as *mut arch_x86_64::svm::Raw, arch_x86_64::svm::raw()) } }
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_x86_selftest_counts(o: *mut u32) {
        let (a, b) = arch_x86_64::svm::selftest_counts();
        unsafe { out(o, a); out(o.add(1), b) }
    }
    /// `svm::HostCaps` into `o` when the host can run guests.
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_x86_caps(o: *mut u8) -> bool {
        match arch_x86_64::kvm::svm::caps() { Some(c) => { unsafe { out(o as *mut _, c) }; true } None => false }
    }
    /// `kvm.srso` knob: op 0 set (`arg` != 0), 1 get, 2 exit count.
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_x86_ibpb(owner: KmodId, op: u32, arg: u64) -> u64 {
        use arch_x86_64::kvm::svm;
        match op {
            0 => { if ok_or_note(owner) { svm::set_ibpb_exit(arg != 0) } 0 }
            1 => svm::ibpb_exit() as u64,
            _ => svm::ibpb_exit_count(),
        }
    }
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_x86_arm_deadline(ns: u64) { arch_x86_64::timer::arm_deadline(ns) }
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_x86_tsc_coherent() -> bool { arch_x86_64::timer::tsc_coherent() }
    /// Kick IPI to logical CPU `cpu` (a vCPU in a guest exits on it).
    #[cfg(target_arch = "x86_64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_x86_kick(cpu: usize) { arch_x86_64::kvm::svm::kick(cpu) }
    /// VMRUN (`svm::run`): `hw` is the `svm::HwVcpu`, `abort(ctx)` (optional) polled before entry, the
    /// `Result<RunOut, RunErr>` is written to `o`. Per guest exit: owner check is one atomic load.
    #[cfg(target_arch = "x86_64")]
    #[no_mangle]
    pub extern "C" fn kapi_kvm_x86_run(owner: KmodId, hw: *mut u8, check: bool, abort: Option<extern "C" fn(*mut u8) -> bool>, ctx: *mut u8, o: *mut u8) -> bool {
        use arch_x86_64::kvm::svm;
        if !ok(owner) || hw.is_null() || o.is_null() { return false; }
        let hw = unsafe { &mut *(hw as *mut svm::HwVcpu) };
        let r = match abort {
            Some(f) => { let cl = || f(ctx); unsafe { svm::run(hw, check, Some(&cl)) } }
            None => unsafe { svm::run(hw, check, None) },
        };
        unsafe { (o as *mut Result<svm::RunOut, svm::RunErr>).write(r) };
        true
    }

    // ---- aarch64 (EL2/VHE host) ----
    /// `[is_v3, gicd, gich, gicv, maint_intid, ppi_virt_timer_guest]` into `o` (6 u64).
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_gic_info(o: *mut u64) {
        use arch_aarch64::gic;
        let v = [gic::is_v3() as u64, gic::gicd_base() as u64, gic::gich_base() as u64, gic::gicv_base() as u64, gic::maint_intid() as u64, gic::ppi_virt_timer_guest() as u64];
        for (i, x) in v.iter().enumerate() { unsafe { out(o.add(i), *x) } }
    }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_gic_ppi_enable(owner: KmodId, id: u32, on: bool) { if ok_or_note(owner) { arch_aarch64::gic::ppi_set_enabled(id, on) } }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_gic_send_sgi(owner: KmodId, cpu: usize, id: u32) { if ok_or_note(owner) { arch_aarch64::gic::send_sgi(cpu, id) } }
    /// GICv2 virtualization frames from the device tree (or the Pi 5 fallback) into `o` = `[gich, gicv, maint]`.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_gicv2_dt(o: *mut u64) -> bool {
        match crate::kvm_gicdt::gicv2_dt_frames() {
            Some((h, v, m)) => { unsafe { out(o, h as u64); out(o.add(1), v as u64); out(o.add(2), m as u64) }; true }
            None => false,
        }
    }
    /// FP/SIMD register file of the CPU <-> `buf` (q0-q31, fpsr, fpcr): op 0 save, 1 load. Around every guest entry.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_fpsimd(owner: KmodId, op: u32, buf: *mut u8) {
        extern "C" { fn fpsimd_save_live(buf: *mut u8); fn fpsimd_load_live(buf: *const u8); }
        if !ok_or_note(owner) || buf.is_null() { return; }
        unsafe { if op == 0 { fpsimd_save_live(buf) } else { fpsimd_load_live(buf) } }
    }
    /// Publish the GICv2 virtualization frames found by discovery.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_gic_v2_frames(owner: KmodId, gich: usize, gicv: usize, maint: u32) {
        use arch_aarch64::gic;
        if ok_or_note(owner) { gic::set_platform(&gic::PlatformGic { gicd: 0, gicc: 0, gicr: &[], ppi_virt: 0, ppi_phys: 0, gich, gicv, maint }) }
    }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_timer_freq() -> u64 { arch_aarch64::timer::freq() }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_timer_arm_deadline(ns: u64) { arch_aarch64::timer::arm_deadline(ns) }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_hyp_vhe() -> bool { arch_aarch64::hyp::vhe() }
    /// World switch: `hw` is the `arch_aarch64::kvm::VcpuHw`, the `RawExit` is written to `o`.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_enter(owner: KmodId, hw: *mut u8, o: *mut u8) -> bool {
        if !ok(owner) || hw.is_null() || o.is_null() { return false; }
        unsafe { (o as *mut arch_aarch64::kvm::RawExit).write(arch_aarch64::kvm::enter(&mut *(hw as *mut arch_aarch64::kvm::VcpuHw))) };
        true
    }
    /// TLB maintenance: op 0 all, 1 ipa (`vttbr`, `ipa`), 2 range (`vttbr`, `ipa`, `len`), 3 vmid (`vttbr`),
    /// 4 stage 1 of the vmid on this CPU (`vttbr`).
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_tlbi(owner: KmodId, op: u32, vttbr: u64, ipa: u64, len: u64) {
        use arch_aarch64::kvm::tlb;
        if !ok_or_note(owner) { return; }
        unsafe { match op { 0 => tlb::tlbi_all(), 1 => tlb::tlbi_ipa(vttbr, ipa), 2 => tlb::tlbi_range(vttbr, ipa, len), 3 => tlb::tlbi_vmid(vttbr), 4 => tlb::tlbi_local_vcpu(vttbr), _ => {} } }
    }
    /// `kvm::bhb::Mitigation` of this host into `o` (type-erased).
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_bhb_init(owner: KmodId, o: *mut u8) -> bool {
        if !ok(owner) || o.is_null() { return false; }
        unsafe { *(o as *mut _) = arch_aarch64::kvm::bhb::init(); }
        true
    }
    /// vGIC hardware accessors: op 0 gich_va, 1 set_gich_va(arg), 2 v3_vtr, 3 enable_v3_guest_access.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_vgic(owner: KmodId, op: u32, arg: u64) -> u64 {
        use arch_aarch64::kvm::vgic_hw as v;
        if !ok_or_note(owner) { return 0; }
        match op { 0 => v::gich_va() as u64, 1 => { v::set_gich_va(arg as usize); 0 } 2 => v::v3_vtr(), 3 => { v::enable_v3_guest_access(); 0 } _ => 0 }
    }
    /// `st` is a `kvm::hw::IchState`.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_vgic_restore_v3(owner: KmodId, st: *const u8) { if ok_or_note(owner) && !st.is_null() { arch_aarch64::kvm::vgic_hw::restore_v3(unsafe { &*(st as *const _) }) } }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_vgic_save_v3(owner: KmodId, st: *mut u8) { if ok_or_note(owner) && !st.is_null() { arch_aarch64::kvm::vgic_hw::save_v3(unsafe { &mut *(st as *mut _) }) } }
    /// Map the GICH frame uncached (`*va`); false = out of VA space.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_ioremap_uncached(owner: KmodId, pa: u64, len: usize, va: *mut usize) -> bool {
        if !ok(owner) { return false; }
        match mm::kva::ioremap(pa, len, mm::kva::CacheMode::Uncached) { Some(v) => { unsafe { out(va, v) }; true } None => false }
    }
    /// Map the frame `pa` with the Tagged attribute (`*va`).
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_vmap_tagged(owner: KmodId, pa: u64, va: *mut usize) -> bool {
        if !ok(owner) { return false; }
        match mm::kva::vmap(&[pa], mm::kva::CacheMode::Tagged) { Some(v) => { unsafe { out(va, v) }; true } None => false }
    }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_iounmap(owner: KmodId, va: usize) { if ok_or_note(owner) { mm::kva::iounmap(va); } }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_mtetag_is_marked(pa: usize) -> bool { mm::mtetag::is_marked(pa) }
    /// Run `write(ctx)` serialized with `prepare`; mark the frame tagged when it returned true.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_mtetag_set_tagged(owner: KmodId, pa: usize, write: extern "C" fn(*mut u8) -> bool, ctx: *mut u8) -> bool {
        ok(owner) && mm::mtetag::set_tagged(pa, || write(ctx))
    }
    /// Run `clear(pa)` once for a frame not yet marked and mark it.
    #[cfg(target_arch = "aarch64")]
    #[no_mangle] pub extern "C" fn kapi_kvm_a64_mtetag_prepare(owner: KmodId, pa: usize, clear: extern "C" fn(usize) -> bool) -> bool {
        ok(owner) && mm::mtetag::prepare(pa, || clear(pa))
    }

}

/// The exports, appended to the kernel's `.ksymtab` input section (the linker concatenates it with the core table).
#[cfg(feature = "mod-kvm")]
pub(super) use syms::NKSYMS;
#[cfg(not(feature = "mod-kvm"))]
pub(super) const NKSYMS: usize = 0;
#[cfg(feature = "mod-kvm")]
mod syms {
    use super::imp::*;
    use kmod_abi::KSym;
    macro_rules! ks { ($n:literal, $f:ident) => { KSym { name: concat!($n, "\0").as_ptr(), addr: $f as *const () } }; }
    const NANY: usize = 33;
    #[cfg(target_arch = "aarch64")] const NARCH: usize = 23;
    #[cfg(target_arch = "x86_64")] const NARCH: usize = 10;
    pub(in super::super) const NKSYMS: usize = NANY + NARCH;
    #[used] #[link_section = ".ksymtab"] static KVM_KSYMS_ANY: [KSym; NANY] = [
        ks!("kapi_kvm_register", kapi_kvm_register),
        ks!("kapi_kvm_hook", kapi_kvm_hook),
        ks!("kapi_kvm_tgid_of", kapi_kvm_tgid_of),
        ks!("kapi_kvm_preempt_check", kapi_kvm_preempt_check),
        ks!("kapi_kvm_has_signal", kapi_kvm_has_signal),
        ks!("kapi_kvm_fatal_signal", kapi_kvm_fatal_signal),
        ks!("kapi_kvm_must_finish", kapi_kvm_must_finish),
        ks!("kapi_kvm_cpu_id", kapi_kvm_cpu_id),
        ks!("kapi_kvm_set_vcpu_mode", kapi_kvm_set_vcpu_mode),
        ks!("kapi_kvm_block_prepare", kapi_kvm_block_prepare),
        ks!("kapi_kvm_block_commit", kapi_kvm_block_commit),
        ks!("kapi_kvm_block_cancel", kapi_kvm_block_cancel),
        ks!("kapi_kvm_wake_tagged", kapi_kvm_wake_tagged),
        ks!("kapi_kvm_yield_now", kapi_kvm_yield_now),
        ks!("kapi_kvm_prefault", kapi_kvm_prefault),
        ks!("kapi_kvm_irq_save", kapi_kvm_irq_save),
        ks!("kapi_kvm_irq_restore", kapi_kvm_irq_restore),
        ks!("kapi_kvm_as_root", kapi_kvm_as_root),
        ks!("kapi_kvm_as_id", kapi_kvm_as_id),
        ks!("kapi_kvm_pin_user_page_with", kapi_kvm_pin_user_page_with),
        ks!("kapi_kvm_map_shared", kapi_kvm_map_shared),
        ks!("kapi_kvm_buddy_alloc", kapi_kvm_buddy_alloc),
        ks!("kapi_kvm_buddy_free", kapi_kvm_buddy_free),
        ks!("kapi_kvm_pageref_inc", kapi_kvm_pageref_inc),
        ks!("kapi_kvm_pageref_unref", kapi_kvm_pageref_unref),
        ks!("kapi_kvm_unpin_user_page", kapi_kvm_unpin_user_page),
        ks!("kapi_kvm_port_create", kapi_kvm_port_create),
        ks!("kapi_kvm_port_attach", kapi_kvm_port_attach),
        ks!("kapi_kvm_register_device", kapi_kvm_register_device),
        ks!("kapi_kvm_install_obj", kapi_kvm_install_obj),
        ks!("kapi_kvm_fd_kind", kapi_kvm_fd_kind),
        ks!("kapi_kvm_obj_of_fd", kapi_kvm_obj_of_fd),
        ks!("kapi_kvm_eventfd", kapi_kvm_eventfd),
    ];
    #[cfg(target_arch = "aarch64")] #[used] #[link_section = ".ksymtab"] static KVM_KSYMS_AARCH64: [KSym; NARCH] = [
        ks!("kapi_kvm_pin_user_page", kapi_kvm_pin_user_page),
        ks!("kapi_kvm_vma_range_mte", kapi_kvm_vma_range_mte),
        ks!("kapi_kvm_a64_gic_info", kapi_kvm_a64_gic_info),
        ks!("kapi_kvm_a64_gic_ppi_enable", kapi_kvm_a64_gic_ppi_enable),
        ks!("kapi_kvm_a64_gic_send_sgi", kapi_kvm_a64_gic_send_sgi),
        ks!("kapi_kvm_a64_gic_v2_frames", kapi_kvm_a64_gic_v2_frames),
        ks!("kapi_kvm_a64_gicv2_dt", kapi_kvm_a64_gicv2_dt),
        ks!("kapi_kvm_a64_fpsimd", kapi_kvm_a64_fpsimd),
        ks!("kapi_kvm_a64_timer_freq", kapi_kvm_a64_timer_freq),
        ks!("kapi_kvm_a64_timer_arm_deadline", kapi_kvm_a64_timer_arm_deadline),
        ks!("kapi_kvm_a64_hyp_vhe", kapi_kvm_a64_hyp_vhe),
        ks!("kapi_kvm_a64_enter", kapi_kvm_a64_enter),
        ks!("kapi_kvm_a64_tlbi", kapi_kvm_a64_tlbi),
        ks!("kapi_kvm_a64_bhb_init", kapi_kvm_a64_bhb_init),
        ks!("kapi_kvm_a64_vgic", kapi_kvm_a64_vgic),
        ks!("kapi_kvm_a64_vgic_restore_v3", kapi_kvm_a64_vgic_restore_v3),
        ks!("kapi_kvm_a64_vgic_save_v3", kapi_kvm_a64_vgic_save_v3),
        ks!("kapi_kvm_a64_ioremap_uncached", kapi_kvm_a64_ioremap_uncached),
        ks!("kapi_kvm_a64_vmap_tagged", kapi_kvm_a64_vmap_tagged),
        ks!("kapi_kvm_a64_iounmap", kapi_kvm_a64_iounmap),
        ks!("kapi_kvm_a64_mtetag_is_marked", kapi_kvm_a64_mtetag_is_marked),
        ks!("kapi_kvm_a64_mtetag_set_tagged", kapi_kvm_a64_mtetag_set_tagged),
        ks!("kapi_kvm_a64_mtetag_prepare", kapi_kvm_a64_mtetag_prepare),
    ];
    #[cfg(target_arch = "x86_64")] #[used] #[link_section = ".ksymtab"] static KVM_KSYMS_X86_64: [KSym; NARCH] = [
        ks!("kapi_kvm_monotonic_raw_ns", kapi_kvm_monotonic_raw_ns),
        ks!("kapi_kvm_pin_user_block_with", kapi_kvm_pin_user_block_with),
        ks!("kapi_kvm_x86_raw", kapi_kvm_x86_raw),
        ks!("kapi_kvm_x86_selftest_counts", kapi_kvm_x86_selftest_counts),
        ks!("kapi_kvm_x86_caps", kapi_kvm_x86_caps),
        ks!("kapi_kvm_x86_ibpb", kapi_kvm_x86_ibpb),
        ks!("kapi_kvm_x86_arm_deadline", kapi_kvm_x86_arm_deadline),
        ks!("kapi_kvm_x86_run", kapi_kvm_x86_run),
        ks!("kapi_kvm_x86_kick", kapi_kvm_x86_kick),
        ks!("kapi_kvm_x86_tsc_coherent", kapi_kvm_x86_tsc_coherent),
    ];
}
