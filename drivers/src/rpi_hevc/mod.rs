//! Raspberry Pi 5 (BCM2712) HEVC decoder core, rpi5 only, inert on any probe failure.
//!
//! Phase 0 (this file): `hevc.probe=1` on the kernel command line runs a read-mostly probe:
//! IOMMU2 + IOMMUC register dump, firmware clock 11 on/max-rate, the decoder's own ID/status
//! words. One `[hevc] ...` line per fact. Nothing is mapped for DMA and no node is created.
pub mod regs;
pub mod job;
#[cfg(feature = "rpi-hevc")]
pub mod front;
pub mod sand;
pub mod sand30;
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "rpi-hevc"))]
pub mod stateless;
pub mod sizing;
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "rpi-hevc"))]
pub mod selftest;

pub fn probe_enabled(cmdline: &str) -> bool {
    cmdline.split_ascii_whitespace().any(|t| t == "hevc.probe=1")
}

#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub use hw::probe_boot;

#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub mod hw {
    use super::regs::*;
    use super::*;
    use crate::pci::serial_debug;
    use alloc::format;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use leandros_lib::mmio::{MmioRd, MmioWr};
    use mm::kva::{ioremap, CacheMode};

    pub type SerrorCheck = fn() -> Option<u64>;

    fn rd(base: usize, off: usize) -> u32 { unsafe { ((base + off) as *const u32).mmio_read() } }
    fn wr(base: usize, off: usize, v: u32) { unsafe { ((base + off) as *mut u32).mmio_write(v) } }

    /// One firmware property tag with up to 3 value words; returns the value words.
    fn fw_tag(hhdm: usize, tag: u32, vals: &[u32]) -> Option<[u32; 3]> {
        let mut msg = [0u32; 9];
        let n = vals.len().min(3);
        let words = 5 + n + 1;
        msg[0] = (words * 4) as u32;
        msg[2] = tag;
        msg[3] = (n * 4) as u32;
        msg[5..5 + n].copy_from_slice(&vals[..n]);
        let r = unsafe { crate::kenv::v3d::mbox_property(hhdm, &msg[..words]) }.ok()?;
        if r[4] & 0x8000_0000 == 0 { return None; }
        let mut out = [0u32; 3];
        out[..n].copy_from_slice(&r[5..5 + n]);
        Some(out)
    }

    fn dump(name: &str, base: usize, words: usize) {
        let mut s = format!("[hevc] {}:", name);
        for i in 0..words {
            s.push_str(&format!(" {:08x}", rd(base, i * 4)));
        }
        s.push('\n');
        serial_debug(&s);
    }

    pub fn probe_boot(cmdline: &str, hhdm: u64, serror_check: SerrorCheck) {
        let test = cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix("hevc.test="));
        if !probe_enabled(cmdline) && test.is_none() { return; }
        let map = |p: u64, l: usize| ioremap(p, l, CacheMode::Uncached);
        let (Some(iommu), Some(iommuc), Some(hevc), Some(intc), Some(mbox)) = (
            map(IOMMU2_PHYS, IOMMU_LEN), map(IOMMUC_PHYS, IOMMU_LEN), map(HEVC_PHYS, HEVC_LEN),
            map(INTC_PHYS, INTC_LEN), map(crate::rpi_mailbox::MBOX_BASE_PHYS as u64, 0x40),
        ) else { serial_debug("[hevc] fail ioremap\n"); return; };
        crate::rpi_mailbox::set_mbox_virt(mbox);
        let hhdm = hhdm as usize;
        // IOMMU first: read-only.
        dump("iommu2", iommu, 0x20);
        dump("iommuc", iommuc, 0x20);
        if let Some(syn) = serror_check() { serial_debug(&format!("[hevc] serror syn=0x{:016x} on iommu read; stopped\n", syn)); return; }
        // Clock through the firmware.
        let before = fw_tag(hhdm, 0x0003_0001, &[FW_CLK_HEVC, 0]); // GET_CLOCK_STATE
        let maxr = fw_tag(hhdm, 0x0003_0004, &[FW_CLK_HEVC, 0]);
        let on = fw_tag(hhdm, 0x0003_8001, &[FW_CLK_HEVC, 1]);
        let set = maxr.and_then(|m| fw_tag(hhdm, 0x0003_8002, &[FW_CLK_HEVC, m[1], 0]));
        let rate = fw_tag(hhdm, 0x0003_0002, &[FW_CLK_HEVC, 0]); // GET_CLOCK_RATE
        serial_debug(&format!("[hevc] clk11 state_before={:x?} max={:x?} set_on={:x?} set_rate={:x?} rate={:x?}\n", before, maxr, on, set, rate));
        // Decoder block: ID/status words, read-only.
        let ic = rd(intc, IC_ICTRL as usize);
        if let Some(syn) = serror_check() { serial_debug(&format!("[hevc] serror syn=0x{:016x} on intc read; stopped\n", syn)); return; }
        let ver = rd(hevc, RPI_VERSION as usize);
        let st = rd(hevc, RPI_STATUS as usize);
        let ctl = rd(hevc, RPI_CONTROL as usize);
        if let Some(syn) = serror_check() { serial_debug(&format!("[hevc] serror syn=0x{:016x} on block read; stopped\n", syn)); return; }
        serial_debug(&format!("[hevc] block ictrl=0x{:08x} version=0x{:08x} status=0x{:08x} control=0x{:08x} status2=0x{:08x}\n", ic, ver, st, ctl, rd(hevc, RPI_STATUS2 as usize)));
        if let Some(which) = test { super::selftest::run(which, serror_check); }
    }

    /// Bring the decoder up for a front-end (shared by the stateless and the stateful nodes): firmware
    /// clock on at max rate, mailbox mapped, completion interrupt (SPI 98) when the line can be
    /// requested, else sleeping polls. Done once; later calls only map another handle on the same block.
    pub fn bring_up(serror_check: SerrorCheck) -> Option<Core> {
        let mut up = UP.lock();
        if let Some(irq) = *up {
            let mut c = Core::map()?;
            c.sleepy = true;
            c.irq = irq;
            return Some(c);
        }
        let hhdm = mm::phys_to_virt(0);
        let mbox = ioremap(crate::rpi_mailbox::MBOX_BASE_PHYS as u64, 0x40, CacheMode::Uncached)?;
        crate::rpi_mailbox::set_mbox_virt(mbox);
        let maxr = fw_tag(hhdm, 0x0003_0004, &[FW_CLK_HEVC, 0]);
        let on = fw_tag(hhdm, 0x0003_8001, &[FW_CLK_HEVC, 1]);
        let set = maxr.and_then(|m| fw_tag(hhdm, 0x0003_8002, &[FW_CLK_HEVC, m[1], 0]));
        serial_debug(&format!("[hevc] v4l2 bring-up clk11 max={:x?} set_on={:x?} set_rate={:x?}\n", maxr, on, set));
        let mut core = Core::map()?;
        let ver = rd(core.hevc, RPI_VERSION as usize);
        if let Some(syn) = serror_check() { serial_debug(&format!("[hevc] v4l2 bring-up serror syn=0x{:016x}\n", syn)); return None; }
        serial_debug(&format!("[hevc] v4l2 bring-up version=0x{:08x}\n", ver));
        core.reset_irq();
        core.sleepy = true;
        INTC_VA.store(core.intc, Ordering::Release);
        // The EN bits are already set by `reset_irq`; the line is level high.
        if crate::irq::request_irq(crate::irq::IrqSource::Line(32 + SPI), hevc_isr, 0).is_ok() {
            core.irq = true;
            serial_debug("[hevc] completion by IRQ (SPI 98)\n");
        } else {
            serial_debug("[hevc] no IRQ line, sleeping poll\n");
        }
        *up = Some(core.irq);
        crate::kenv::dma_quiesce_register("hevc", kexec_shutdown);
        Some(core)
    }

    // ------------------------------------------------------------------------------------
    // Job core: phase 1 (hardware bitstream parse into PU/coefficient streams) + phase 2
    // (reconstruction), polled. Addresses given to the hardware are bus addresses >> 6.
    // ------------------------------------------------------------------------------------
    use super::job::{Plan, RpiCmd};

    /// A physically contiguous, kernel-mapped (cacheable) buffer from the buddy allocator.
    /// `len` is the usable size (page multiple); behind it sits a guard region (at least 64 KiB,
    /// filled with a pattern) that the decoder must never touch: `guard_ok` checks it.
    pub struct DmaBuf {
        pub phys: usize,
        pub va: usize,
        pub order: usize,
        pub len: usize,
        pub guard: usize,
        pub name: &'static str,
    }

    impl DmaBuf {
        /// Zeroed buffer of at least `len` bytes below `limit` (physical), guarded.
        pub fn alloc(len: usize, limit: usize) -> Option<DmaBuf> { Self::alloc_named(len, limit, "buf") }

        pub fn alloc_named(len: usize, limit: usize, name: &'static str) -> Option<DmaBuf> {
            let len = sizing::align_up(len.max(1), 4096);
            let pages = (len + sizing::GUARD_MIN) / 4096;
            let order = pages.next_power_of_two().trailing_zeros() as usize;
            let phys = mm::buddy::alloc_below(order, limit)?;
            let va = mm::phys_to_virt(phys);
            let guard = sizing::guard_len(4096usize << order, len);
            unsafe {
                core::ptr::write_bytes(va as *mut u8, 0, len);
                sizing::fill_guard(core::slice::from_raw_parts_mut((va + len) as *mut u8, guard));
            }
            let b = DmaBuf { phys, va, order, len, guard, name };
            crate::bcm2712_dma40::dcache_clean_inval(va, len + guard);
            Some(b)
        }
        /// Clean+invalidate the usable part (CPU wrote it / CPU will read hardware output).
        pub fn flush(&self) { crate::bcm2712_dma40::dcache_clean_inval(self.va, self.len); }
        /// True while the guard region still holds its pattern (reads memory, not the cache).
        pub fn guard_ok(&self) -> bool {
            if self.guard == 0 { return true; }
            crate::bcm2712_dma40::dcache_clean_inval(self.va + self.len, self.guard);
            sizing::guard_intact(unsafe { core::slice::from_raw_parts((self.va + self.len) as *const u8, self.guard) })
        }
        pub fn free(self) { mm::buddy::free(self.phys, self.order); }
        pub fn bytes(&self) -> &[u8] { unsafe { core::slice::from_raw_parts(self.va as *const u8, self.len) } }
        pub fn bytes_mut(&mut self) -> &mut [u8] { unsafe { core::slice::from_raw_parts_mut(self.va as *mut u8, self.len) } }
    }

    /// Set after a DMA overrun or a decoder timeout (the hardware may still be writing): every
    /// later job fails until reboot.
    static DISABLED: AtomicBool = AtomicBool::new(false);
    static REPORTED: AtomicBool = AtomicBool::new(false);

    pub fn disabled() -> bool { DISABLED.load(Ordering::SeqCst) }

    /// kexec stop hook (Device stage, IRQs off): the decoder writes the PU/coefficient streams and
    /// the output picture into DRAM. Refuse new jobs (the same flag a decoder timeout sets), then
    /// wait a bounded time for the job in flight to finish: `run` holds `JOB` for both phases, so
    /// owning it means the core is idle. The wait is a counted MMIO read loop (the timer is off).
    /// False when a job never finished (the hardware may still be writing).
    /// No soft reset is exposed by this block's register map here, so a stuck
    /// job cannot be forced idle; the hook reports failure instead.
    fn kexec_shutdown() -> bool {
        DISABLED.store(true, Ordering::SeqCst);
        let intc = INTC_VA.load(Ordering::Acquire);
        for _ in 0..4_000_000u32 {
            if JOB.try_lock().is_some() { return true; }
            if intc != 0 { let _ = rd(intc, 0); }
            core::hint::spin_loop();
        }
        false
    }

    fn disable(msg: &str) {
        DISABLED.store(true, Ordering::SeqCst);
        if !REPORTED.swap(true, Ordering::SeqCst) { serial_debug(msg); }
    }

    /// Check every guard; on a hit log `[hevc] DMA overrun buffer=<name>` once and disable the decoder.
    fn check_guards(b: &PicBufs) -> Result<(), RunError> {
        for buf in [b.cmds, b.pu, b.coeff].into_iter().chain(b.extra.iter().copied()) {
            if !buf.guard_ok() {
                disable(&format!("[hevc] DMA overrun buffer={}\n", buf.name));
                return Err(RunError::Overrun(buf.name));
            }
        }
        Ok(())
    }

    #[derive(Debug)]
    pub enum RunError {
        Phase1Timeout(u32),
        Phase1Status(u32, u32, u32),
        /// Phase 1 ran out of PU and/or coefficient space (the per-row stride limit): grow
        /// the buffer(s) with `sizing::next_size` and run again, as Linux does.
        Exhausted { pu: bool, coeff: bool },
        Phase2Timeout(u32),
        Serror(u64),
        /// A guard region was overwritten (the buffer name); the decoder is disabled until reboot.
        Overrun(&'static str),
        /// The decoder was disabled by an earlier overrun or timeout.
        Disabled,
        /// A buffer the hardware would write is missing or too small.
        BadBuffer,
    }

    /// Mapped decoder block.
    pub struct Core {
        pub hevc: usize,
        pub intc: usize,
        /// Completion by interrupt (SPI 98) with the caller asleep; false = polled.
        pub irq: bool,
        /// Sleep between register polls instead of spinning (production, task context).
        pub sleepy: bool,
    }

    /// Latched completion bits (`IC_ACTIVE1_INT` / `IC_ACTIVE2_INT`) set by the interrupt handler.
    static PENDING: AtomicU32 = AtomicU32::new(0);
    static STORM: AtomicBool = AtomicBool::new(false);
    static INTC_VA: AtomicUsize = AtomicUsize::new(0);
    /// `Some(irq)` once brought up.
    static UP: spin::Mutex<Option<bool>> = spin::Mutex::new(None);
    /// One decode job on the block at a time, whichever front-end submits it.
    static JOB: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());
    static WQ: sched::ksync::KWaitQueue = sched::ksync::KWaitQueue::new();

    extern "C" fn hevc_isr(_ctx: usize) -> crate::irq::IrqReturn {
        let intc = INTC_VA.load(Ordering::Acquire);
        if intc == 0 { return crate::irq::IrqReturn::None; }
        let ic = rd(intc, 0);
        let got = ic & (IC_ACTIVE1_INT | IC_ACTIVE2_INT);
        if got == 0 { return crate::irq::IrqReturn::None; }
        wr(intc, 0, ic & !IC_SET_ZERO_MASK);
        // A level line that stays asserted after the clear would storm this CPU (no timer tick):
        // switch the interrupt enables off and let the waiter's register fallback see the status.
        if rd(intc, 0) & (IC_ACTIVE1_INT | IC_ACTIVE2_INT) != 0 {
            wr(intc, 0, rd(intc, 0) & !(IC_ACTIVE1_EN | IC_ACTIVE2_EN | IC_SET_ZERO_MASK));
            STORM.store(true, Ordering::Release);
        }
        PENDING.fetch_or(got, Ordering::Release);
        WQ.wake_all();
        crate::irq::IrqReturn::Handled
    }

    /// One picture's buffers (all bus addresses = physical, see the IOMMU note in the lane report).
    pub struct PicBufs<'a> {
        pub cmds: &'a DmaBuf,
        pub pu: &'a DmaBuf,
        pub coeff: &'a DmaBuf,
        pub out_y: u64,
        pub out_c: u64,
        pub luma_stride: u32,
        pub chroma_stride: u32,
        /// (luma, chroma) bus addresses per DPB slot index (16 entries; unused ones = current frame).
        pub refs: [(u64, u64); 16],
        pub mv_base: u64,
        pub col_base: u64,
        pub colmv_stride: u32,
        /// Other hardware-written buffers (current frame, its MV buffer): guard-checked after each phase.
        pub extra: &'a [&'a DmaBuf],
    }

    fn now_us() -> u64 { sched::monotonic_ns() / 1000 }

    impl Core {
        pub fn map() -> Option<Core> {
            let hevc = ioremap(HEVC_PHYS, HEVC_LEN, CacheMode::Uncached)?;
            let intc = ioremap(INTC_PHYS, INTC_LEN, CacheMode::Uncached)?;
            Some(Core { hevc, intc, irq: false, sleepy: false })
        }
        fn a(&self, off: u32, v: u32) { wr(self.hevc, off as usize, v) }
        fn r(&self, off: u32) -> u32 { rd(self.hevc, off as usize) }
        fn addr(&self, off: u32, a: u64) { self.a(off, (a >> 6) as u32) }
        fn len(&self, off: u32, x: u32) { self.a(off, (x + 63) >> 6) }

        /// Disable IRQ delivery and clear anything latched (polled operation).
        pub fn reset_irq(&self) {
            wr(self.intc, 0, IC_ACTIVE1_EN | IC_ACTIVE2_EN);
            let st = rd(self.intc, 0);
            wr(self.intc, 0, st);
        }

        /// Forget any stale latched completion of `bit`; call before starting the phase.
        fn arm(&self, bit: u32) { PENDING.fetch_and(!bit, Ordering::AcqRel); }

        fn wait_irq(&self, bit: u32, timeout_us: u64) -> bool {
            let t0 = now_us();
            if self.irq && !STORM.load(Ordering::Acquire) {
                let deadline = sched::monotonic_ns().saturating_add(timeout_us.saturating_mul(1000));
                WQ.wait_event_deadline(|| PENDING.load(Ordering::Acquire) & bit != 0, deadline);
                if PENDING.fetch_and(!bit, Ordering::AcqRel) & bit != 0 { return true; }
                // A lost interrupt: look at the register once before declaring a timeout.
                let ic = rd(self.intc, 0);
                if ic & bit != 0 { wr(self.intc, 0, ic & !IC_SET_ZERO_MASK); return true; }
                return false;
            }
            loop {
                let ic = rd(self.intc, 0);
                if ic & bit != 0 {
                    wr(self.intc, 0, ic & !IC_SET_ZERO_MASK);
                    return true;
                }
                if now_us().wrapping_sub(t0) > timeout_us { return false; }
                if self.sleepy { WQ.wait_event_timeout(|| false, 100_000); } else { core::hint::spin_loop(); }
            }
        }

        /// Run both phases for one picture. `plan.cmds` must already be in `b.cmds` (as `RpiCmd`).
        /// After a `Phase*Timeout` the hardware may still be writing: the decoder is disabled and the
        /// caller must NOT free the buffers (leak them). After `Overrun` the decoder is disabled too.
        pub fn run(&self, plan: &Plan, b: &PicBufs, serror: SerrorCheck) -> Result<(), RunError> {
            let _job = JOB.lock();
            if !sched::irqctx::might_sleep() { serial_debug("[hevc] run() called where sleeping is not allowed\n"); }
            if disabled() { return Err(RunError::Disabled); }
            let n = plan.cmds.len() as u32;
            let ch = plan.ctb_height.max(1);
            // The hardware limit: row r of each stream lives at base + r*stride and the decoder
            // stops with an EXHAUSTED status when the row is full (Linux phase1_claimed).
            let pu_stride = sizing::row_stride(b.pu.len, ch);
            let coeff_stride = sizing::row_stride(b.coeff.len, ch);
            if pu_stride == 0 || coeff_stride == 0 || b.out_y == 0 || b.out_c == 0 || (plan.mk_aux && b.mv_base == 0) {
                return Err(RunError::BadBuffer);
            }
            // Phase 1.
            self.addr(RPI_PUWBASE, b.pu.phys as u64);
            self.len(RPI_PUWSTRIDE, pu_stride);
            self.addr(RPI_COEFFWBASE, b.coeff.phys as u64);
            self.len(RPI_COEFFWSTRIDE, coeff_stride);
            self.a(RPI_CFNUM, n);
            self.arm(IC_ACTIVE1_INT);
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            self.addr(RPI_CFBASE, b.cmds.phys as u64);
            if !self.wait_irq(IC_ACTIVE1_INT, 2_000_000) {
                let st = self.r(RPI_STATUS);
                disable("[hevc] phase 1 timeout: decoder disabled until reboot\n");
                return Err(RunError::Phase1Timeout(st));
            }
            check_guards(b)?;
            if let Some(s) = serror() { return Err(RunError::Serror(s)); }
            let (cfs, cfn, st) = (self.r(RPI_CFSTATUS), self.r(RPI_CFNUM), self.r(RPI_STATUS));
            if cfs != cfn {
                let (pu, coeff) = (st & sizing::STATUS_PU_EXHAUSTED != 0, st & sizing::STATUS_COEFF_EXHAUSTED != 0);
                return Err(if pu || coeff { RunError::Exhausted { pu, coeff } } else { RunError::Phase1Status(cfs, cfn, st) });
            }
            // Phase 2.
            self.addr(RPI_PURBASE, b.pu.phys as u64);
            self.len(RPI_PURSTRIDE, pu_stride);
            self.addr(RPI_COEFFRBASE, b.coeff.phys as u64);
            self.len(RPI_COEFFRSTRIDE, coeff_stride);
            self.addr(RPI_OUTYBASE, b.out_y);
            self.addr(RPI_OUTCBASE, b.out_c);
            self.len(RPI_OUTYSTRIDE, b.luma_stride);
            self.len(RPI_OUTCSTRIDE, b.chroma_stride);
            for (i, (y, c)) in b.refs.iter().enumerate() {
                let o = 0x9000 + 16 * i as u32;
                self.addr(o, *y);
                self.len(o + 4, b.luma_stride);
                self.addr(o + 8, *c);
                self.len(o + 12, b.chroma_stride);
            }
            self.a(RPI_CONFIG2, plan.config2);
            self.a(RPI_FRAMESIZE, plan.framesize);
            self.a(RPI_CURRPOC, plan.currpoc);
            self.len(RPI_COLSTRIDE, b.colmv_stride);
            self.len(RPI_MVSTRIDE, b.colmv_stride);
            self.addr(RPI_MVBASE, b.mv_base);
            self.addr(RPI_COLBASE, b.col_base);
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            self.arm(IC_ACTIVE2_INT);
            self.a(RPI_NUMROWS, plan.ctb_height);
            if !self.wait_irq(IC_ACTIVE2_INT, 2_000_000) {
                let st = self.r(RPI_STATUS2);
                disable("[hevc] phase 2 timeout: decoder disabled until reboot\n");
                return Err(RunError::Phase2Timeout(st));
            }
            check_guards(b)?;
            if let Some(s) = serror() { return Err(RunError::Serror(s)); }
            Ok(())
        }
    }

    /// Copy the command list into a DMA buffer (cleaned for the hardware).
    pub fn upload_cmds(buf: &mut DmaBuf, cmds: &[RpiCmd]) -> bool {
        let bytes = cmds.len() * core::mem::size_of::<RpiCmd>();
        if bytes > buf.len { return false; }
        let dst = buf.va as *mut RpiCmd;
        for (i, c) in cmds.iter().enumerate() { unsafe { dst.add(i).write(*c); } }
        buf.flush();
        true
    }
}
