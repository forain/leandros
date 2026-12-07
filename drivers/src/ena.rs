//! Amazon Elastic Network Adapter (ENA), the NIC of every EC2 Nitro instance
//! (PCI 1d0f:ec20). The driver core (admin queue, AENQ, readless MMIO, TX/RX
//! rings, watchdog) is `ena_hw.rs`, host-tested against a mock device in
//! `drivers/ena-tests`; this file is the PCI probe, the BAR/DMA glue and the
//! netdev entry points. Completions are interrupt-driven through MSI-X
//! (x86_64; aarch64 lights up once `irq::MsixTable::enable` stops returning
//! `Unsupported`, i.e. with the GICv3 ITS) and polled otherwise: vector 0 carries
//! the admin/AENQ interrupt, vector 1 the IO queue pair (both CQs created with
//! interrupt_mode_enabled). The ISR only counts and kicks the net daemon; the
//! device masks the vector after firing and `rx_rearm` unmasks it through the
//! CQ's interrupt-unmask register (NAPI style). TX uses LLQ
//! (device placement, descriptors + header written to BAR2 mapped
//! write-combining: x86_64 PAT WC, aarch64 Normal-NC) when the device offers
//! it, host placement otherwise. Inert when no ENA function exists: `init`
//! logs one line.
//!
//! Cmdline: `ena.disable=1` skips the probe; `ena.llq=0` forces host placement;
//! `ena.msix=0` forces polled completions; `ena.keepalive=0` disables the keep-alive reset.
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::ena_hw::{self as hw, DmaBuf, Ena, EnaBus, Watchdog};
use crate::kenv::{irq, mm, netdev, pci, sched};

fn log(msg: &str) {
    let mut s = String::with_capacity(msg.len() + 8);
    s.push_str("[ena] ");
    s.push_str(msg);
    s.push('\n');
    crate::kenv::serial_raw(&s);
}
macro_rules! elog { ($($a:tt)*) => { log(&format!($($a)*)) }; }

/// BAR0 and the kernel's DMA memory.
struct KBus {
    base: usize,
    /// BAR2 (LLQ) write-combining mapping, 0 when absent.
    llq_base: usize,
    llq_len: usize,
}

impl EnaBus for KBus {
    fn read32(&self, off: usize) -> u32 { unsafe { core::ptr::read_volatile((self.base + off) as *const u32) } }
    fn write32(&self, off: usize, v: u32) { unsafe { core::ptr::write_volatile((self.base + off) as *mut u32, v) } }
    fn dma_alloc(&self, len: usize) -> Option<DmaBuf> {
        if len > 4096 { return None; }
        let pa = mm::buddy::alloc_below(0, 1usize << 32)?;
        let va = mm::phys_to_virt(pa);
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, 4096); }
        DMA_PAGES.lock().push(pa);
        Some(DmaBuf { va: va as *mut u8, pa: pa as u64, len: 4096 })
    }
    fn udelay(&self, us: u64) { sched::kthread::udelay(us) }
    fn now_ms(&self) -> u64 { sched::monotonic_ns() / 1_000_000 }
    fn llq_bar_len(&self) -> usize { if self.llq_base != 0 { self.llq_len } else { 0 } }
    fn llq_write(&self, off: usize, data: &[u8]) {
        if self.llq_base == 0 || off + data.len() > self.llq_len { return; }
        // 8-byte stores: write-combining memory merges them into bursts.
        let dst = (self.llq_base + off) as *mut u64;
        for i in 0..data.len() / 8 {
            let mut w = [0u8; 8];
            w.copy_from_slice(&data[i * 8..i * 8 + 8]);
            unsafe { core::ptr::write_volatile(dst.add(i), u64::from_le_bytes(w)) }
        }
    }
    fn wmb(&self) {
        // Drain the write-combining buffers so the entry is visible before the doorbell.
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("sfence", options(nostack, preserves_flags)) }
        #[cfg(target_arch = "aarch64")]
        unsafe { core::arch::asm!("dsb st", options(nostack, preserves_flags)) }
        core::sync::atomic::fence(Ordering::SeqCst);
    }
}

static DEV: Mutex<Option<Ena<KBus>>> = Mutex::new(None);
/// Every DMA page `KBus::dma_alloc` handed out (admin queues, rings, buffers), so a module unload can give them back.
static DMA_PAGES: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// The watchdog thread has left its loop (true while none runs); module unload waits for it.
static THREAD_DONE: AtomicBool = AtomicBool::new(true);
static PRESENT: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static LINK_UP: AtomicBool = AtomicBool::new(false);
static LINK_GEN: AtomicU32 = AtomicU32::new(0);
static MAC: Mutex<[u8; 6]> = Mutex::new([0; 6]);
/// Interrupts taken: vector 0 (admin / AENQ) and vector 1 (IO queue pair).
static MGMT_IRQS: AtomicU64 = AtomicU64::new(0);
static IO_IRQS: AtomicU64 = AtomicU64::new(0);
/// Interrupt mode active (queues created with CQ interrupts, vectors live).
static MSIX_ON: AtomicBool = AtomicBool::new(false);
/// An AENQ interrupt arrived since the watchdog last looked.
static AENQ_PENDING: AtomicBool = AtomicBool::new(false);
/// Kept alive for the life of the driver: the table and its two handlers.
static MSIX: Mutex<Option<(irq::MsixTable, Vec<irq::IrqHandle>)>> = Mutex::new(None);

extern "C" fn mgmt_irq(_ctx: usize) -> irq::IrqReturn {
    MGMT_IRQS.fetch_add(1, Ordering::Relaxed);
    AENQ_PENDING.store(true, Ordering::Release);
    irq::IrqReturn::Handled
}

extern "C" fn io_irq(_ctx: usize) -> irq::IrqReturn {
    IO_IRQS.fetch_add(1, Ordering::Relaxed);
    // The device masked the vector; `rx_rearm` unmasks it after the daemon drained the ring.
    netdev::kick_from_irq();
    irq::IrqReturn::Handled
}

/// Program MSI-X entries 0 (admin / AENQ) and 1 (IO pair). None -> stay polled.
fn msix_setup(func: pci::PciFunction) -> Option<(irq::MsixTable, Vec<irq::IrqHandle>)> {
    let tab = match irq::MsixTable::enable(func) {
        Ok(t) => t,
        Err(e) => { elog!("MSI-X unavailable ({:?}); polled completions", e); return None; }
    };
    if tab.entries() < 2 {
        elog!("MSI-X table has {} entries (need 2); polled completions", tab.entries());
        tab.disable();
        return None;
    }
    let mut hs = Vec::new();
    for (entry, h) in [(hw::MSIX_MGMT, mgmt_irq as irq::IrqHandler), (hw::MSIX_IO0, io_irq as irq::IrqHandler)] {
        match tab.request(entry, h, 0) {
            Ok(h) => hs.push(h),
            Err(e) => {
                elog!("MSI-X entry {} refused ({:?}); polled completions", entry, e);
                for h in hs { irq::free_irq(h); }
                tab.disable();
                return None;
            }
        }
    }
    Some((tab, hs))
}

static BDF: Mutex<(u8, u8, u8, u16, u8)> = Mutex::new((0, 0, 0, 0, 0));

fn cmdline_val<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('='))).last()
}

fn mirror(e: &Ena<KBus>) {
    LINK_UP.store(e.link_up(), Ordering::Relaxed);
    LINK_GEN.store(e.link_gen(), Ordering::Relaxed);
}

/// Probe the first ENA function and bring it up synchronously (a few hundred
/// microseconds to milliseconds of register polling; the device resets in
/// well under a second). Boot context.
pub fn init(cmdline: &str) {
    if cmdline_val(cmdline, "ena.disable") == Some("1") {
        log("disabled (ena.disable=1)");
        return;
    }
    let dev = match hw::DEVICE_IDS.iter().find_map(|&d| pci::find_device(hw::VENDOR, d)) {
        Some(d) => d,
        None => { log("no Amazon ENA (1d0f:ec20) found; driver inert"); return; }
    };
    let func = dev.function();
    let rev = func.read8(0x08);
    // Revision bit 0 (ENA_MMIO_DISABLE_REG_READ): plain register reads are forbidden.
    let readless = rev & 1 != 0;
    elog!("found 1d0f:{:04x} at {:02x}:{:02x}.{} (rev {:02x}{})", dev.device_id, dev.bus, dev.dev, dev.func, rev,
          if readless { ", readless MMIO" } else { "" });
    func.enable_mem_and_bus_master();
    func.set_intx_disable(true);
    let (va, size) = match func.map_bar(0, mm::kva::CacheMode::Uncached) {
        Some(x) => x,
        None => { log("BAR0 not mappable; giving up"); return; }
    };
    let llq_off = cmdline_val(cmdline, "ena.llq") == Some("0");
    let (llq_base, llq_len) = if llq_off { (0, 0) } else {
        match func.map_bar(2, mm::kva::CacheMode::WriteCombining) {
            Some((v, sz)) => (v, sz as usize),
            None => (0, 0),
        }
    };
    let msix_off = cmdline_val(cmdline, "ena.msix") == Some("0");
    let msix = if msix_off { None } else { msix_setup(func) };
    let mut ena = match Ena::new(KBus { base: va, llq_base, llq_len }, readless) {
        Ok(e) => e,
        Err(e) => { elog!("out of DMA memory ({:?}); giving up", e); return; }
    };
    ena.set_llq_allowed(!llq_off);
    ena.set_keepalive_check(cmdline_val(cmdline, "ena.keepalive") != Some("0"));
    ena.set_msix_allowed(msix.is_some());
    let r = ena.init();
    for n in &ena.notes { elog!("{}", n); }
    if let Err(e) = r {
        elog!("bring-up failed: {:?} (CREATE_CQ variant {})", e, ena.cq_variant());
        if let Some((tab, hs)) = msix { for h in hs { irq::free_irq(h); } tab.disable(); }
        return;
    }
    match msix {
        Some(m) if ena.msix_active() => {
            elog!("MSI-X active: vector 0 admin/AENQ -> {:#x}, vector 1 IO queue pair -> {:#x}; interrupt-driven completions",
                  m.1[0].vector().unwrap_or(0), m.1[1].vector().unwrap_or(0));
            MSIX_ON.store(true, Ordering::Release);
            *MSIX.lock() = Some(m);
        }
        Some((tab, hs)) => {
            log("device refused interrupt-mode CQs; polled completions");
            for h in hs { irq::free_irq(h); }
            tab.disable();
        }
        None => elog!("polled completions ({})", if msix_off { "ena.msix=0" } else { "no MSI-X" }),
    }
    let i = ena.info;
    let m = ena.mac;
    elog!("BAR0 {} KiB; device v{}.{} ctrl {:08x}, DMA {} bit, max MTU {}, TX/RX depth {}/{}, AENQ groups {:#x}",
          size / 1024, (i.version >> 8) & 0xff, i.version & 0xff, i.controller_version, i.dma_width, i.max_mtu,
          i.tx_depth, i.rx_depth, i.enabled_groups);
    elog!("device limits: SQs tx/rx {}/{}, CQs tx/rx {}/{}, max CQ depth tx/rx {}/{}, max ring depth tx/rx {}/{}, max header {}, LLQ {}, CREATE_CQ variant {}",
          i.max_q[0], i.max_q[2], i.max_q[1], i.max_q[3], i.max_cq_depth[0], i.max_cq_depth[1], i.max_tx_depth, i.max_rx_depth, i.max_header,
          match (i.llq, i.llq_cfg) { (_, Some(_)) => "active", (Some(_), None) => "offered, unused", (None, _) => "not offered" }, i.cq_variant);
    match (i.llq, i.llq_cfg) {
        (_, Some(c)) => elog!("LLQ active: {} B entries, {} descs before header, {} stride, BAR2 {} KiB write-combining",
                              c.entry_size, c.before, if c.stride_multi { "multi" } else { "single" }, llq_len / 1024),
        (Some(l), None) => elog!("LLQ offered (caps {:08x} {:08x} {:08x} {:08x}) but not used ({}); host placement", l[0], l[1], l[2], l[3],
                                 if llq_off { "ena.llq=0" } else if llq_len == 0 { "no BAR2" } else { "no usable layout or refused" }),
        (None, _) => log("LLQ not offered; host placement"),
    }
    elog!("MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5]);
    *MAC.lock() = m;
    *BDF.lock() = (dev.bus, dev.dev, dev.func, dev.device_id, rev);
    mirror(&ena);
    *DEV.lock() = Some(ena);
    PRESENT.store(true, Ordering::SeqCst);
    THREAD_DONE.store(false, Ordering::SeqCst);
    if sched::kthread::spawn("ena", || { watchdog_thread(); THREAD_DONE.store(true, Ordering::SeqCst); }).is_none() {
        THREAD_DONE.store(true, Ordering::SeqCst);
        log("could not start the watchdog thread; no keep-alive monitoring");
    }
}

/// ~10 Hz: AENQ events (link, keep-alive), device health, resets.
fn watchdog_thread() {
    while !STOP.load(Ordering::Relaxed) && !sched::kthread::should_stop() {
        sched::kthread::msleep(100);
        // An AENQ interrupt is consumed by `watchdog()` just below (it polls the AENQ every pass).
        AENQ_PENDING.store(false, Ordering::Relaxed);
        let mut g = DEV.lock();
        let e = match g.as_mut() { Some(e) => e, None => continue };
        let w = e.watchdog();
        mirror(e);
        drop(g);
        match w {
            Watchdog::Ok => {}
            Watchdog::Reset(why) => {
                elog!("device reset ({}), queues rebuilt", why);
                if why == "keep-alive timeout" {
                    let d = DEV.lock().as_ref().map(|e| e.diag);
                    if let Some(d) = d { elog!("aenq diag: slot0 {:08x} {:08x} {:08x} {:08x} slot1 {:08x} {:08x} {:08x} {:08x} caps {:08x} tail {:08x} sts {:08x} imask {:08x} head/phase {:08x} events {}", d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7], d[8], d[9], d[10], d[11], d[12], d[13]); }
                }
            }
            Watchdog::ResetFailed(why) => elog!("device reset ({}) FAILED; retrying", why),
        }
        if w != Watchdog::Ok { netdev::kick(); }
    }
}

/// Quiesce the device (poweroff / kexec): reset stops its DMA.
pub fn shutdown() -> Option<String> {
    if !PRESENT.load(Ordering::Relaxed) { return None; }
    STOP.store(true, Ordering::SeqCst);
    MSIX_ON.store(false, Ordering::SeqCst);
    let mut g = DEV.lock();
    let e = g.as_mut()?;
    let r = e.shutdown();
    mirror(e);
    Some(format!("ena: device reset ({})", match r { Ok(()) => String::from("ok"), Err(x) => format!("{:?}", x) }))
}

/// Module unload (rmmod), bus mastering still on: stop the watchdog thread (bounded wait), reset the
/// device (stops its DMA), then release the MSI-X handlers and table. `None` when no device was bound.
#[allow(dead_code)]
pub fn unload_quiesce() -> Option<String> {
    if !PRESENT.load(Ordering::Relaxed) { return None; }
    STOP.store(true, Ordering::SeqCst);
    MSIX_ON.store(false, Ordering::SeqCst);
    let mut waited = 0u32;
    while !THREAD_DONE.load(Ordering::SeqCst) && waited < 3000 { sched::kthread::msleep(1); waited += 1; }
    if !THREAD_DONE.load(Ordering::SeqCst) { log("unload: watchdog thread still running after 3 s; resetting anyway"); }
    let msg = shutdown();
    if let Some((tab, hs)) = MSIX.lock().take() { for h in hs { irq::free_irq(h); } tab.disable(); }
    msg
}

/// Module unload only: drop the device state and give every DMA page back. Call after `unload_quiesce()`
/// (the device reset stopped its DMA). Returns pages freed.
#[allow(dead_code)]
pub fn free_dma() -> usize {
    drop(DEV.lock().take());
    PRESENT.store(false, Ordering::SeqCst);
    let pages = core::mem::take(&mut *DMA_PAGES.lock());
    for &p in &pages { mm::buddy::free(p, 0); }
    pages.len()
}

pub fn present() -> bool { PRESENT.load(Ordering::Relaxed) }
pub fn mac_address() -> Option<[u8; 6]> { if present() { Some(*MAC.lock()) } else { None } }
/// (up, Mbit/s, full duplex). ENA reports no speed; 10 Gbit/s is nominal.
pub fn link() -> (bool, u32, bool) {
    let up = LINK_UP.load(Ordering::Relaxed);
    (up, if up { 10000 } else { 0 }, true)
}
pub fn link_generation() -> u32 { LINK_GEN.load(Ordering::Relaxed) }
pub fn send_packet(buf: &[u8]) -> bool { DEV.lock().as_mut().map_or(false, |e| e.send(buf)) }
pub fn tx_ready() -> bool { DEV.lock().as_mut().map_or(false, |e| e.tx_ready()) }
pub fn poll_receive(out: &mut [u8]) -> Option<usize> { DEV.lock().as_mut()?.recv(out) }
/// Drained the ring: unmask the IO interrupt (MSI-X) and report whether a frame slipped in
/// meanwhile; polled mode only reports.
pub fn rx_rearm() -> bool {
    DEV.lock().as_mut().map_or(false, |e| if e.msix_active() { e.irq_rearm() } else { e.rx_pending() })
}
pub fn rx_irq_driven() -> bool { MSIX_ON.load(Ordering::Acquire) }

pub fn info_lines(out: &mut String) {
    use core::fmt::Write;
    let g = DEV.lock();
    let e = match g.as_ref() { Some(e) => e, None => return };
    let (b, d, f, did, rev) = *BDF.lock();
    let m = e.mac;
    let (i, s) = (e.info, e.stats);
    let _ = writeln!(out, "driver: ena");
    let _ = writeln!(out, "pci: {:02x}:{:02x}.{} 1d0f:{:04x} rev {:02x}", b, d, f, did, rev);
    let _ = writeln!(out, "mac: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5]);
    let _ = writeln!(out, "running: {}", if e.running() { "yes" } else { "no" });
    let _ = writeln!(out, "link: {}", if e.link_up() { "up" } else { "down" });
    let _ = writeln!(out, "readless_mmio: {}", if e.readless() { "yes" } else { "no" });
    let _ = writeln!(out, "device_version: {}.{}", (i.version >> 8) & 0xff, i.version & 0xff);
    let _ = writeln!(out, "queues: tx {} rx {} ({} placement, {})", i.tx_depth, i.rx_depth,
                      if i.llq_cfg.is_some() { "TX device (LLQ)" } else { "host" },
                      if e.msix_active() { "MSI-X" } else { "polled" });
    let _ = writeln!(out, "irq_mode: {}", if e.msix_active() { "msix" } else { "polled" });
    let _ = writeln!(out, "irqs_mgmt: {}\nirqs_io: {}", MGMT_IRQS.load(Ordering::Relaxed), IO_IRQS.load(Ordering::Relaxed));
    if let Some((tab, _)) = MSIX.lock().as_ref() {
        let (w, c, p) = tab.debug();
        let _ = writeln!(out, "msix_dbg: ctrl {:#06x} pba {:#x} e0 {:08x} {:08x} {:08x} {:08x} e1 {:08x} {:08x} {:08x} {:08x}",
            c, p, w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]);
    }
    if let Some(c) = i.llq_cfg { let _ = writeln!(out, "llq: {} B entries, {} descs before header", c.entry_size, c.before); }
    let _ = writeln!(out, "llq_offered: {}", if i.llq.is_some() { "yes" } else { "no" });
    let _ = writeln!(out, "tx_pkts: {}\ntx_bytes: {}\ntx_full: {}", s.tx_pkts, s.tx_bytes, s.tx_full);
    let _ = writeln!(out, "rx_pkts: {}\nrx_bytes: {}\nrx_drops: {}", s.rx_pkts, s.rx_bytes, s.rx_drops);
    let _ = writeln!(out, "aenq_events: {}\nkeepalives: {}\nresets: {}", s.aenq_events, s.keepalives, s.resets);
    let _ = writeln!(out, "admin_cmds: {}\nadmin_timeouts: {}", s.admin_cmds, s.admin_timeouts);
}
