//! Block-driver support (kmod W2-3): the block-class registration wrappers and `env`, the `kenv`
//! of the storage modules (virtio_blk, nvme): the kmod-kapi pci/mm/sched plus the handful of
//! helpers the built-in kernel build reaches directly.

use kmod_abi::blk::sys_blk;
use kmod_abi::{KBlkDesc, KBlkOps};

pub fn register(desc: &KBlkDesc, ops: &'static KBlkOps, ctx: usize) -> Result<i64, i64> {
    match unsafe { sys_blk::kapi_blk_register(crate::owner(), desc, ops, ctx) } {
        i if i >= 0 => Ok(i),
        e => Err(e),
    }
}
/// Unplug disk `idx`. True: no request is inside its functions any more, its `ctx` may be freed.
pub fn remove(idx: i64) -> bool { unsafe { sys_blk::kapi_blk_remove(idx) == 0 } }

impl crate::pci::PciFunction {
    pub fn set_command(&self, v: u16) { self.write16(0x04, v); }
    pub fn command(&self) -> u16 { self.read16(0x04) }
    /// Module-side twin of the kernel's `size_bars` (BARs only; no local-IRQ mask, so call it
    /// from init before anything else touches the device).
    pub fn size_bars(&self) -> BarSizing {
        let mut bars = alloc::vec::Vec::new();
        let mut i = 0;
        while i < 6 {
            if let Some(mut b) = self.bar(i) {
                if !b.io { b.size = self.bar_size(i); }
                if b.base != 0 || b.size != 0 { bars.push(b); }
                i += if b.is64 { 2 } else { 1 };
            } else { i += 1; }
        }
        BarSizing { bars, rom_orig: 0, rom_size: 0 }
    }
}

pub struct BarSizing {
    pub bars: alloc::vec::Vec<crate::pci::BarInfo>,
    pub rom_orig: u32,
    pub rom_size: u64,
}

pub mod env {
    pub use crate::{mm, pm};
    pub use crate::plat::board_is;

    pub fn serial_raw(s: &str) { crate::pci::serial_debug(s) }
    pub fn sleep_until(ns: u64) { crate::sys_common::sleep_until(ns) }
    /// Interrupt-to-task wake-up: the ISR calls `notify`, the I/O path `wait`s with a timeout.
    pub use crate::netdev::LinkMon as IrqWait;

    fn word(key: &str) -> Option<&'static str> {
        crate::cmdline().split_ascii_whitespace().find_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
    }
    pub fn cmdline_known() -> bool { true }
    pub fn cmdline_word(key: &str) -> Option<&'static str> { word(key) }
    pub fn cmdline_opt(key: &str) -> Option<u64> { word(key).and_then(|w| w.parse().ok()) }

    pub mod pci {
        pub use crate::pci::*;
        use kmod_abi::KPciDev;
        use alloc::vec::Vec;

        pub const CMD_MEMORY: u16 = 1 << 1;
        pub const CMD_BUS_MASTER: u16 = 1 << 2;

        fn conv(k: &KPciDev) -> PciDevice {
            PciDevice {
                segment: 0, bus: (k.bdf >> 16) as u8, dev: (k.bdf >> 8) as u8, func: k.bdf as u8,
                vendor_id: k.vendor, device_id: k.device,
                class: (k.class >> 16) as u8, subclass: (k.class >> 8) as u8, prog_if: k.class as u8, bars: k.bars,
            }
        }
        /// Every function of `vendor:device`, in PCI scan order.
        pub fn find_all_devices(vendor: u16, device: u16) -> Vec<PciDevice> {
            let mut out = Vec::new();
            let mut i = 0u32;
            loop {
                let mut k = KPciDev::default();
                if unsafe { crate::sys::kapi_pci_find(vendor, device, i, &mut k) } != 0 { break; }
                out.push(conv(&k));
                i += 1;
            }
            out
        }
        pub fn find_by_class(class: u8, sub: u8, prog_if: u8) -> Vec<PciDevice> {
            let want = (class as u32) << 16 | (sub as u32) << 8 | prog_if as u32;
            let mut out = Vec::new();
            let mut i = 0u32;
            while let Some(k) = crate::sys_common::pci_scan(i) {
                if k.class == want { out.push(conv(&k)); }
                i += 1;
            }
            out
        }
        pub fn serial_debug_dec(v: u64) { serial_debug(&alloc::format!("{}", v)); }
        /// One whole log line (the kernel's `pci::serial_line`; `kapi_log` adds the newline).
        pub fn serial_line(args: core::fmt::Arguments) { serial_debug(&alloc::format!("{}", args)); }
    }

    pub use crate::irq;

    /// Attach a GIC SPI handler for good with any-CPU routing (`kapi_irq_request_spi_any`).
    /// `_route_any`: the kernel always routes it to any CPU (`sdhci.route=0` is a built-in-only A/B).
    pub fn irq_request_spi_any(intid: u32, _route_any: bool, h: crate::irq::IrqHandler, ctx: usize) -> bool {
        let raw: kmod_abi::KIrqHandler = unsafe { core::mem::transmute(h) };
        crate::plat::irq_request_spi_any(intid, raw, ctx).is_ok()
    }

    /// CPU identity and reschedule IPIs for completion handlers.
    pub mod ipi {
        pub fn cpu_id() -> usize { unsafe { kmod_abi::blk::sys_blk::kapi_cpu_id() } }
        /// Modules keep every vector on the boot CPU (no IRQ retargeting through kapi), so one CPU.
        pub fn cpu_count() -> usize { 1 }
        pub fn kick_cpus(mask: u64) { unsafe { kmod_abi::blk::sys_blk::kapi_kick_cpus(mask) } }
    }

    pub mod sched {
        pub use crate::sched::*;
        pub fn irqs_masked() -> bool { crate::sys_common::irqs_masked() }
        pub fn current_pid() -> u32 { crate::sys_common::current_pid() }
        pub fn preempt_disable() { crate::sys_common::preempt_disable() }
        pub fn preempt_disabled() -> bool { unsafe { kmod_abi::blk::sys_blk::kapi_preempt_disabled() } }
        pub fn preempt_enable_no_resched() { unsafe { kmod_abi::blk::sys_blk::kapi_preempt_enable_no_resched() } }
        /// Pairs with `preempt_disable` where no lock is held (the kernel `sched::preempt_enable`, resched check included).
        pub fn preempt_enable() { crate::sys_common::preempt_enable() }
        /// Fresh soft-lockup section for a CPU that halts waiting on a device.
        pub fn softlockup_touch() { unsafe { kmod_abi::blk::sys_blk::kapi_softlockup_touch() } }
        /// Open one interrupt window so the tick still runs (the kernel's `sched::irq_window`
        /// minus the timer-liveness check).
        #[inline(always)]
        pub fn irq_window() {
            unsafe {
                #[cfg(target_arch = "x86_64")]
                core::arch::asm!("sti; pause; cli");
                #[cfg(target_arch = "aarch64")]
                core::arch::asm!("msr daifclr, #2; nop; msr daifset, #2");
            }
        }
        pub mod irqctx {
            pub fn can_sleep() -> bool { crate::sys_common::can_sleep() }
            /// Module code never runs in IRQ context (handlers are separate entry points).
            pub fn in_irq() -> bool { false }
        }
        pub mod kthread {
            pub use crate::sched::kthread::*;
            pub fn cond_resched() { crate::sys_common::yield_now() }
        }
    }
}
