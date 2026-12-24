//! Raspberry Pi 5 (BCM2712) HEVC decoder core, rpi5 only, inert on any probe failure.
//!
//! Phase 0 (this file): `hevc.probe=1` on the kernel command line runs a read-mostly probe:
//! IOMMU2 + IOMMUC register dump, firmware clock 11 on/max-rate, the decoder's own ID/status
//! words. One `[hevc] ...` line per fact. Nothing is mapped for DMA and no node is created.
pub mod regs;
pub mod job;
#[cfg(feature = "rpi-hevc-api")]
pub mod front;
pub mod ctrl;
pub mod sand;
pub mod sand30;
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "rpi-hevc"))]
pub mod stateless;
pub mod sizing;
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "rpi-hevc-api"))]
pub mod api;
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "rpi-hevc"))]
pub mod selftest;

pub fn probe_enabled(cmdline: &str) -> bool {
    cmdline.split_ascii_whitespace().any(|t| t == "hevc.probe=1")
}

#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "rpi-hevc"))]
pub use hw::probe_boot;

#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "rpi-hevc"))]
pub mod hw {
    use super::regs::*;
    use super::*;
    use crate::kenv::hevc::{irq, mm, rpi_mailbox, sched, serial_debug};
    use alloc::format;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use leandros_lib::mmio::{MmioRd, MmioWr};
    use mm::kva::{ioremap, CacheMode};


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
        let r = unsafe { crate::kenv::hevc::mbox_property(hhdm, &msg[..words]) }.ok()?;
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
        if let Some(v) = cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix("hevc.reset=")) {
            RESET.store(v.parse().unwrap_or(0), Ordering::Relaxed);
        }
        let test = cmdline.split_ascii_whitespace().find_map(|t| t.strip_prefix("hevc.test="));
        if !probe_enabled(cmdline) && test.is_none() { return; }
        let map = |p: u64, l: usize| ioremap(p, l, CacheMode::Uncached);
        let (Some(iommu), Some(iommuc), Some(hevc), Some(intc), Some(mbox)) = (
            map(IOMMU2_PHYS, IOMMU_LEN), map(IOMMUC_PHYS, IOMMU_LEN), map(HEVC_PHYS, HEVC_LEN),
            map(INTC_PHYS, INTC_LEN), map(rpi_mailbox::MBOX_BASE_PHYS as u64, 0x40),
        ) else { serial_debug("[hevc] fail ioremap\n"); return; };
        rpi_mailbox::set_mbox_virt(mbox);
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
        let mbox = ioremap(rpi_mailbox::MBOX_BASE_PHYS as u64, 0x40, CacheMode::Uncached)?;
        rpi_mailbox::set_mbox_virt(mbox);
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
        if irq::request_irq(irq::IrqSource::Line(32 + SPI), hevc_isr, 0).is_ok() {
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
    use super::job::Plan;
    pub use super::api::{upload_cmds, Core, DmaBuf, PicBufs, RunError, SerrorCheck};

    /// Set after a DMA overrun or a decoder timeout after which the job did not end (the hardware may still be
    /// writing): every later job fails until reboot.
    static DISABLED: AtomicBool = AtomicBool::new(false);
    static REPORTED: AtomicBool = AtomicBool::new(false);

    /// `hevc.reset=` on the kernel command line: 1 = after a timeout go on once the block says that the job ended after all, 3 / 4 =
    /// also take the first job still running in phase 1 / phase 2 for a timeout (a test), 0 (default until proven on a board) =
    /// the decoder stays off.
    static RESET: AtomicU32 = AtomicU32::new(0);
    /// Timeouts answered so since the last picture that was decoded.
    static RESETS: AtomicU32 = AtomicU32::new(0);

    pub fn disabled() -> bool { DISABLED.load(Ordering::SeqCst) }

    /// kexec stop hook (Device stage, IRQs off): the decoder writes the PU/coefficient streams and
    /// the output picture into DRAM. Refuse new jobs (the same flag a decoder timeout sets), then
    /// wait a bounded time for the job in flight to finish: `run` holds `JOB` for both phases, so
    /// owning it means the core is idle. The wait is a counted MMIO read loop (the timer is off).
    /// False when a job never finished (the hardware may still be writing).
    /// Nor can a job be ended that was given up after a timeout: false for good, whatever its status bit says (it may
    /// never have been set, or the buffers still changed after it went out).
    fn kexec_shutdown() -> bool {
        DISABLED.store(true, Ordering::SeqCst);
        let intc = INTC_VA.load(Ordering::Acquire);
        for _ in 0..4_000_000u32 {
            if JOB.try_lock().is_some() {
                return none_given_up();
            }
            if intc != 0 { let _ = rd(intc, 0); }
            core::hint::spin_loop();
        }
        false
    }

    /// Asked before a kexec shuts anything down: no job was given up that may still be writing.
    fn none_given_up() -> bool { !STUCK.load(Ordering::Acquire) }

    fn disable(msg: &str) {
        DISABLED.store(true, Ordering::SeqCst);
        if !REPORTED.swap(true, Ordering::SeqCst) { serial_debug(msg); }
    }

    fn pause_ms(ms: u64) { WQ.wait_event_timeout(|| false, ms * 1_000_000); }

    /// The job of the phase with status bit `busy` and completion bit `done` ended after its timeout (`at`: the interrupt register then). Nothing can end it
    /// from outside: Linux's driver and device tree know no reset and no power domain for this block, and switching its
    /// firmware clock off and on only pauses it (tried on a Pi 5: every register kept its value).
    fn ended_late(core: &Core, busy: u32, done: u32, at: u32) -> bool {
        let t0 = now_us();
        loop {
            let ic = rd(core.intc, 0);
            // The interrupt handler clears the completion bit and keeps it in `PENDING`; polled, it stays in the register.
            let seen = ic | PENDING.load(Ordering::Acquire) & done;
            let ended = sizing::job_ended(busy, done, at, seen);
            if ended || now_us().wrapping_sub(t0) > 2_000_000 {
                let regs = [RPI_CFSTATUS, RPI_CFNUM, RPI_STATUS, RPI_STATUS2].map(|r| core.r(r));
                serial_debug(&format!("[hevc] timeout: interrupt register {:#x} -> {:#x} after {} us, completion {}, at {:x?}: {}\n", at, ic, now_us().wrapping_sub(t0),
                    if seen & done != 0 { "seen" } else { "NOT seen" }, regs,
                    if ended { "the job ended" } else { "the job did NOT end" }));
                return ended;
            }
            pause_ms(1);
        }
    }

    /// Nothing the hardware writes for this job changes any more. The status bit says nothing about writes that
    /// were already on their way.
    fn writes_ended(b: &PicBufs) -> bool {
        let sums = || -> alloc::vec::Vec<u64> {
            let mut v: alloc::vec::Vec<u64> = [b.pu, b.coeff].into_iter().chain(b.extra.iter().copied())
                .map(|d| { d.flush(); sizing::checksum(d.bytes()) }).collect();
            if b.direct_len != 0 {
                let va = mm::phys_to_virt(b.out_y as usize) as usize;
                let len = b.direct_len + b.direct_guard;
                crate::kenv::hevc::dcache_clean_inval(va, len);
                v.push(sizing::checksum(unsafe { core::slice::from_raw_parts(va as *const u8, len) }));
            }
            v
        };
        let first = sums();
        pause_ms(100);
        let ok = first == sums();
        serial_debug(if ok { "[hevc] timeout: no writes afterwards\n" } else { "[hevc] timeout: STILL WRITING\n" });
        ok
    }

    /// The test modes 3 and 4: true for the first job that is still running shortly after its start.
    fn cut_short(core: &Core, mode: u32, busy: u32) -> bool {
        if RESET.load(Ordering::Relaxed) != mode { return false; }
        let t0 = now_us();
        while now_us().wrapping_sub(t0) < 20 { core::hint::spin_loop(); }
        // Finished already: the next one then.
        if rd(core.intc, 0) & busy == 0 { return false; }
        RESET.store(1, Ordering::Relaxed);
        true
    }

    /// A job was given up and may still be running.
    static STUCK: AtomicBool = AtomicBool::new(false);

    /// Phase `phase` timed out with status `st`: go on if the job ends after all, or switch the decoder off for good.
    fn timed_out(core: &Core, b: &PicBufs, phase: u8, st: u32, serror: SerrorCheck) -> RunError {
        let (off, busy, done) = if phase == 1 { (RunError::Phase1Timeout(st), IC_ACTIVE1_STATUS, IC_ACTIVE1_INT) }
            else { (RunError::Phase2Timeout(st), IC_ACTIVE2_STATUS, IC_ACTIVE2_INT) };
        let at = rd(core.intc, 0);
        if RESET.load(Ordering::Relaxed) != 0 && RESETS.fetch_add(1, Ordering::Relaxed) < sizing::RESETS_MAX
            && ended_late(core, busy, done, at) && serror().is_none() && writes_ended(b) {
            core.reset_irq(); // its completion must not count for the next job
            PENDING.store(0, Ordering::Release);
            // What it wrote until then must have stayed inside its buffers.
            return match check_guards(b).and_then(|()| check_direct(b)) { Ok(()) => RunError::TimedOut(phase, st), Err(e) => e };
        }
        STUCK.store(true, Ordering::Release);
        // Here too: a timeout in the boot self-test comes before any `bring_up`.
        crate::kenv::dma_quiesce_register("hevc", kexec_shutdown);
        if !crate::kenv::kexec_refuse_register("hevc-job", none_given_up) {
            serial_debug("[hevc] a kexec cannot be refused: do not use one before a restart through the firmware\n");
        }
        disable(&format!("[hevc] phase {} timeout: decoder disabled until reboot\n", phase));
        off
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

    /// The guard behind a CAPTURE buffer that the hardware decodes into. After a late end only: the caller checks it after a success.
    fn check_direct(b: &PicBufs) -> Result<(), RunError> {
        if b.direct_guard == 0 { return Ok(()); }
        let va = mm::phys_to_virt(b.out_y as usize) as usize + b.direct_len;
        crate::kenv::hevc::dcache_clean_inval(va, b.direct_guard);
        if sizing::guard_intact(unsafe { core::slice::from_raw_parts(va as *const u8, b.direct_guard) }) { return Ok(()); }
        disable("[hevc] DMA overrun buffer=capture\n");
        Err(RunError::Overrun("capture"))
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

    extern "C" fn hevc_isr(_ctx: usize) -> irq::IrqReturn {
        let intc = INTC_VA.load(Ordering::Acquire);
        if intc == 0 { return irq::IrqReturn::None; }
        let ic = rd(intc, 0);
        let got = ic & (IC_ACTIVE1_INT | IC_ACTIVE2_INT);
        if got == 0 { return irq::IrqReturn::None; }
        wr(intc, 0, ic & !IC_SET_ZERO_MASK);
        // A level line that stays asserted after the clear would storm this CPU (no timer tick):
        // switch the interrupt enables off and let the waiter's register fallback see the status.
        if rd(intc, 0) & (IC_ACTIVE1_INT | IC_ACTIVE2_INT) != 0 {
            wr(intc, 0, rd(intc, 0) & !(IC_ACTIVE1_EN | IC_ACTIVE2_EN | IC_SET_ZERO_MASK));
            STORM.store(true, Ordering::Release);
        }
        PENDING.fetch_or(got, Ordering::Release);
        WQ.wake_all();
        irq::IrqReturn::Handled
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
        /// After `TimedOut` the job ended late and the decoder is idle. After a `Phase*Timeout` the hardware may still be writing: the decoder is disabled and the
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
            if pu_stride == 0 || coeff_stride == 0 || b.out_y == 0 || b.out_c == 0 || (plan.mk_aux && b.mv_base == 0)
                || (plan.dpbno_col.is_some() && b.col_base == 0) {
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
            if cut_short(self, 3, IC_ACTIVE1_STATUS) || !self.wait_irq(IC_ACTIVE1_INT, 2_000_000) {
                return Err(timed_out(self, b, 1, self.r(RPI_STATUS), serror));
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
            if cut_short(self, 4, IC_ACTIVE2_STATUS) || !self.wait_irq(IC_ACTIVE2_INT, 2_000_000) {
                return Err(timed_out(self, b, 2, self.r(RPI_STATUS2), serror));
            }
            check_guards(b)?;
            if let Some(s) = serror() { return Err(RunError::Serror(s)); }
            RESETS.store(0, Ordering::Relaxed);
            Ok(())
        }
    }

}
