//! PCI bus discovery and device enumeration.

use alloc::vec::Vec;
use spin::Mutex;

/// PCI command register (offset 0x04) bit 10, Interrupt Disable: the function
/// must not assert its INTx pin. Set by every driver that polls its virtio
/// device (blk, net, snd, input), because a device whose ISR status is never
/// read holds INTx asserted for good, and on QEMU virt's four shared PCIe
/// lines that would storm the GPU's completion interrupt.
pub const PCI_CMD_INTX_DISABLE: u16 = 1 << 10;

#[derive(Debug, Clone, Copy)]
pub struct PciDevice {
    /// PCI segment (domain); 0 for everything `scan()` returns.
    pub segment: u16,
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub bars: [u32; 6],
}

#[cfg(target_arch = "x86_64")]
unsafe fn pci_read_config(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    PciFunction::new(bus, dev, func).legacy((offset & 0xFC) as u16, 4, None)
}

static mut PCI_ECAM_BASE: usize = 0;

/// Virtual address of the ECAM window (aarch64), 0 if none. x86_64 uses legacy
/// 0xCF8 access and finds its ECAM through ACPI MCFG instead (see nvidia_probe).
pub fn ecam_va() -> usize { unsafe { PCI_ECAM_BASE } }

pub fn init_pci(ecam_base: usize) {
    unsafe { PCI_ECAM_BASE = ecam_base; }
}

/// Config-space accessor of a host bridge without ECAM (aarch64 `rpi5`: the
/// BCM2712 brcmstb root complex, `brcmstb_pcie.rs`):
/// `f(bus, dev, func, offset, size 1/2/4, Some(value) = write) -> value`.
pub type CfgAccess = fn(u8, u8, u8, u16, u8, Option<u32>) -> u32;
static CFG_BACKEND: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// CPU physical address = PCI bus address + this, for memory BARs behind the
/// backend (0 on ECAM hosts, where the two coincide).
static MEM_CPU_OFFSET: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Routes all config access through `f` instead of ECAM, sets the bus range
/// and the bus→CPU memory offset, and drops any cached scan. The backend owns
/// BAR placement (the scan then never re-assigns BARs).
pub fn set_cfg_backend(f: CfgAccess, mem_cpu_offset: u64, max_bus: u8) {
    MEM_CPU_OFFSET.store(mem_cpu_offset, core::sync::atomic::Ordering::Relaxed);
    set_max_bus(max_bus);
    CFG_BACKEND.store(f as usize, core::sync::atomic::Ordering::Release);
    *PCI_DEVICES.lock() = None;
}

#[inline]
fn cfg_backend() -> Option<CfgAccess> {
    let p = CFG_BACKEND.load(core::sync::atomic::Ordering::Acquire);
    if p == 0 { None } else { Some(unsafe { core::mem::transmute::<usize, CfgAccess>(p) }) }
}

/// CPU physical address of PCI bus memory address `bus_addr`.
pub fn bus_to_cpu(bus_addr: u64) -> u64 {
    bus_addr + MEM_CPU_OFFSET.load(core::sync::atomic::Ordering::Relaxed)
}

#[cfg(target_arch = "aarch64")]
unsafe fn pci_read_config(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    if let Some(f) = cfg_backend() { return f(bus, dev, func, (offset & 0xFC) as u16, 4, None); }
    let ecam_base = PCI_ECAM_BASE;
    if ecam_base == 0 { return 0xFFFF_FFFF; }
    
    let addr = ecam_base + 
               ((bus as usize) << 20) + 
               ((dev as usize) << 15) + 
               ((func as usize) << 12) + 
               (offset as usize & 0xFC);
               
    leandros_lib::mmio::read(addr as *const u32)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn pci_read_config(_bus: u8, _dev: u8, _func: u8, _offset: u8) -> u32 {
    0xFFFF_FFFF
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn serial_debug(msg: &str) {
    // Through the kernel console stage (per-CPU line stage), not raw UART bytes: a raw
    // putc loop spliced into other CPUs' and tasks' lines in driver-heavy boots
    // (lane testharden). Pieces of one line still join on this CPU's stage until '\n'.
    extern "C" { fn serial_print(s: *const u8, len: usize); }
    if msg.is_empty() { return; }
    unsafe { serial_print(msg.as_ptr(), msg.len()); }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn serial_debug(_msg: &str) {}

/// One whole console line, emitted by a single `serial_print` (lane conwriters).
/// `serial_debug` pieces ("[PW] x=" + hex + "\n") are separate staged writes, so a
/// preemption or another CPU's line between two pieces splices them mid-line;
/// servers format the full line here instead. Truncated at 255 bytes, a trailing
/// newline is added when missing.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn serial_line(args: core::fmt::Arguments) {
    use core::fmt::Write;
    extern "C" { fn serial_print(s: *const u8, len: usize); }
    struct LineBuf { b: [u8; 256], n: usize }
    impl Write for LineBuf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let m = s.len().min(255 - self.n);
            self.b[self.n..self.n + m].copy_from_slice(&s.as_bytes()[..m]);
            self.n += m;
            Ok(())
        }
    }
    let mut l = LineBuf { b: [0; 256], n: 0 };
    let _ = l.write_fmt(args);
    if l.n == 0 || l.b[l.n - 1] != b'\n' { if l.n == 255 { l.n -= 1; } l.b[l.n] = b'\n'; l.n += 1; }
    unsafe { serial_print(l.b.as_ptr(), l.n); }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn serial_line(_args: core::fmt::Arguments) {}

fn hex_digit(v: u8) -> u8 {
    if v < 10 { b'0' + v } else { b'A' + v - 10 }
}

pub fn serial_debug_hex(v: u32) {
    let mut buf = [0u8; 10];
    buf[0] = b'0';
    buf[1] = b'x';
    for i in 0..8 {
        buf[9 - i] = hex_digit(((v >> (i * 4)) & 0xF) as u8);
    }
    serial_debug(unsafe { core::str::from_utf8_unchecked(&buf) });
}

pub fn serial_debug_dec(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 { break; }
    }
    serial_debug(unsafe { core::str::from_utf8_unchecked(&buf[i..]) });
}

pub fn serial_debug_hex_64(v: u64) {
    let mut buf = [0u8; 18];
    buf[0] = b'0';
    buf[1] = b'x';
    for i in 0..16 {
        buf[17 - i] = hex_digit(((v >> (i * 4)) & 0xF) as u8);
    }
    serial_debug(unsafe { core::str::from_utf8_unchecked(&buf) });
}

/// Verbose per-frame/per-sample serial logging for the render and audio hot
/// paths (DRM, DRM-IF, DRM-SRV, KERN, FB, GPU, KMS, SND, PW). Off by default:
/// these call sites run on every frame or audio buffer, and the per-byte
/// serial port writes measurably slow rendering and sound. Flip to `true`
/// locally to re-enable while debugging those subsystems.
pub const RENDER_DEBUG: bool = false;

#[inline(always)]
pub fn rdebug(msg: &str) {
    if RENDER_DEBUG { serial_debug(msg); }
}

#[inline(always)]
pub fn rdebug_hex(v: u32) {
    if RENDER_DEBUG { serial_debug_hex(v); }
}

#[inline(always)]
pub fn rdebug_hex_64(v: u64) {
    if RENDER_DEBUG { serial_debug_hex_64(v); }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn pci_read_config_8(bus: u8, dev: u8, func: u8, offset: u8) -> u8 {
    let val = pci_read_config(bus, dev, func, offset);
    ((val >> ((offset & 3) * 8)) & 0xFF) as u8
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn pci_read_config_16(bus: u8, dev: u8, func: u8, offset: u8) -> u16 {
    let val = pci_read_config(bus, dev, func, offset);
    ((val >> ((offset & 3) * 8)) & 0xFFFF) as u16
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn pci_read_config_32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    pci_read_config(bus, dev, func, offset)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub unsafe fn pci_read_config_32_any(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    let b0 = pci_read_config_8(bus, dev, func, offset) as u32;
    let b1 = pci_read_config_8(bus, dev, func, offset + 1) as u32;
    let b2 = pci_read_config_8(bus, dev, func, offset + 2) as u32;
    let b3 = pci_read_config_8(bus, dev, func, offset + 3) as u32;
    b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn pci_read_config_8(_bus: u8, _dev: u8, _func: u8, _offset: u8) -> u8 { 0 }
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn pci_read_config_16(_bus: u8, _dev: u8, _func: u8, _offset: u8) -> u16 { 0 }
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn pci_read_config_32(_bus: u8, _dev: u8, _func: u8, _offset: u8) -> u32 { 0 }
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn pci_read_config_32_any(_bus: u8, _dev: u8, _func: u8, _offset: u8) -> u32 { 0 }

/// 16-bit write to config space at `offset` < 0x100: one 16-bit access, as in Linux. Writing the whole dword back would
/// clear status bits next to it (`PCI_STATUS`, `PCI_EXP_DEVSTA`, ...: a 1 that was read and written back clears them).
pub unsafe fn pci_write_config_16(bus: u8, dev: u8, func: u8, offset: u8, val: u16) {
    PciFunction::new(bus, dev, func).write16(offset as u16, val)
}

#[cfg(target_arch = "x86_64")]
pub unsafe fn pci_write_config_32(bus: u8, dev: u8, func: u8, offset: u8, val: u32) {
    PciFunction::new(bus, dev, func).legacy((offset & 0xFC) as u16, 4, Some(val));
}

#[cfg(target_arch = "aarch64")]
pub unsafe fn pci_write_config_32(bus: u8, dev: u8, func: u8, offset: u8, val: u32) {
    if let Some(f) = cfg_backend() { f(bus, dev, func, (offset & 0xFC) as u16, 4, Some(val)); return; }
    let ecam_base = PCI_ECAM_BASE;
    if ecam_base == 0 { return; }
    let addr = ecam_base +
               ((bus as usize) << 20) +
               ((dev as usize) << 15) +
               ((func as usize) << 12) +
               (offset as usize & 0xFC);
    leandros_lib::mmio::write(addr as *mut u32, val);
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub unsafe fn pci_write_config_32(_bus: u8, _dev: u8, _func: u8, _offset: u8, _val: u32) {}

impl PciDevice {
    pub unsafe fn find_capability(&self, cap_id: u8) -> Option<u8> {
        let status = pci_read_config_16(self.bus, self.dev, self.func, 0x06);
        if (status & (1 << 4)) == 0 { return None; }
        let mut cap_ptr = pci_read_config_8(self.bus, self.dev, self.func, 0x34);
        while cap_ptr != 0 {
            let id = pci_read_config_8(self.bus, self.dev, self.func, cap_ptr);
            if id == cap_id { return Some(cap_ptr); }
            cap_ptr = pci_read_config_8(self.bus, self.dev, self.func, cap_ptr + 1);
        }
        None
    }
}

static PCI_DEVICES: Mutex<Option<Vec<PciDevice>>> = Mutex::new(None);

pub fn scan() -> Vec<PciDevice> {
    {
        let lock = PCI_DEVICES.lock();
        if let Some(ref devices) = *lock {
            return devices.clone();
        }
    }

    serial_debug("[PCI] Scanning bus...\n");
    let mut c = ScanCtx {
        devices: Vec::new(),
        // On a bare `-kernel` boot there is no firmware to assign PCI BARs, so we
        // assign them ourselves from QEMU virt's 32-bit PCIe MMIO window. BARs that
        // already hold an address (UEFI/x86, where firmware programmed them) are
        // left untouched, so this is a no-op on the firmware-assisted paths.
        #[cfg(target_arch = "aarch64")]
        mmio_next: 0x1000_0000,
        visited: [false; 256],
        #[cfg(target_arch = "x86_64")]
        behind: [false; 256],
        last_bus: 0,
    };

    // x86_64: legacy config space reaches every bus, so probe all 256 flat; with a single root bus only those a bridge leads
    // to (see `init_root_buses`), in the same order. The firmware numbered the bridges, a bus behind one is always higher.
    // aarch64: only the ECAM slices that were mapped exist; walk the tree from
    // bus 0 through PCI-to-PCI bridges (secondary bus numbers), numbering any
    // bridge firmware left unconfigured, up to the ECAM window's last bus.
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    for bus in 0..=255u8 { scan_bus(&mut c, bus, false); }
    #[cfg(target_arch = "x86_64")]
    {
        let one = single_root();
        for bus in 0..=255u8 {
            if !one || bus == 0 || c.behind[bus as usize] { scan_bus(&mut c, bus, one); }
        }
        if one {
            serial_line(format_args!("[PCI] one root bus: scanned {} of 256 buses (pci.scan=flat: all)", c.visited.iter().filter(|v| **v).count()));
        }
    }
    #[cfg(target_arch = "aarch64")]
    scan_bus(&mut c, 0, true);

    let devices = c.devices;
    *PCI_DEVICES.lock() = Some(devices.clone());
    devices
}

#[cfg(target_arch = "aarch64")]
const PCIE_MMIO_END: usize = 0x3eff_0000;

/// Last bus the ECAM window covers (aarch64: set from the DTB `bus-range` or
/// ACPI MCFG before the first `scan`; 0 = bus 0 only).
static PCI_MAX_BUS: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// See [`PCI_MAX_BUS`].
pub fn set_max_bus(bus: u8) { PCI_MAX_BUS.store(bus, core::sync::atomic::Ordering::Relaxed); }

/// x86_64 virtual machine whose ACPI tables have no `_BBN` object: bus 0 is the only PCI root bus.
#[cfg(target_arch = "x86_64")]
static SINGLE_ROOT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Is bus 0 the only root bus, so that a bus no bridge leads to need not be probed? False when that is not known.
#[cfg(target_arch = "x86_64")]
pub fn single_root() -> bool { SINGLE_ROOT.load(core::sync::atomic::Ordering::Relaxed) }

/// Find out whether bus 0 is the only PCI root bus, before the first walk over the buses. Every probe of an empty slot is
/// two VM exits in a virtual machine, about 16000 for all 256 buses. ACPI wants a `_BBN` for every other root bus (ACPI 6.5
/// section 6.5.5; QEMU's expander bridges have it). A root bus without one, or with one only in a table that AML loads
/// later, is not seen here: `flat` (boot option `pci.scan=flat`) keeps the probe of all buses, as on bare metal. No
/// allocation.
#[cfg(target_arch = "x86_64")]
pub fn init_root_buses(rsdp_phys: u64, hhdm: u64, flat: bool) {
    if flat || core::arch::x86_64::__cpuid(1).ecx & (1 << 31) == 0 { return; }
    let mut bbn = false;
    // SAFETY: the ACPI tables are readable through the HHDM.
    let all = unsafe { boot::acpi::for_each_aml_table(rsdp_phys, hhdm, &mut |aml| bbn |= boot::acpi::aml_names(aml, b"_BBN")) };
    // A table that was left out may have one: not known.
    SINGLE_ROOT.store(all && !bbn, core::sync::atomic::Ordering::Relaxed);
}

/// The bus behind the PCI-to-PCI bridge `bus:dev.func`, as the firmware numbered it. None: not a bridge, or not numbered.
#[cfg(target_arch = "x86_64")]
pub fn bus_behind(bus: u8, dev: u8, func: u8) -> Option<u8> {
    // SAFETY: config space reads through the ports.
    unsafe {
        if pci_read_config_8(bus, dev, func, 0x0E) & 0x7f != 1 { return None; }
        let r = pci_read_config(bus, dev, func, 0x18);
        let (sec, sub) = ((r >> 8) as u8, (r >> 16) as u8);
        (sec > bus && sub >= sec).then_some(sec)
    }
}

struct ScanCtx {
    devices: Vec<PciDevice>,
    #[cfg(target_arch = "aarch64")]
    mmio_next: usize,
    visited: [bool; 256],
    /// Buses that a bridge seen so far leads to.
    #[cfg(target_arch = "x86_64")]
    behind: [bool; 256],
    /// Highest bus number reached so far (for numbering new bridges).
    last_bus: u8,
}

fn scan_bus(c: &mut ScanCtx, bus: u8, recurse: bool) {
    if c.visited[bus as usize] { return; }
    c.visited[bus as usize] = true;
    if bus > c.last_bus { c.last_bus = bus; }
    for dev in 0..32u8 {
        let val = unsafe { pci_read_config(bus, dev, 0, 0) };
        if val == 0xFFFF_FFFF { continue; }
        let header_type = unsafe { pci_read_config_8(bus, dev, 0, 0x0E) };
        let max_func = if header_type & 0x80 != 0 { 8 } else { 1 };
        for func in 0..max_func {
            probe_function(c, bus, dev, func, recurse);
        }
    }
}

/// Note the bus behind a bridge; `scan` comes to it later. One the firmware left without a number has nothing behind it.
#[cfg(target_arch = "x86_64")]
fn scan_bridge(c: &mut ScanCtx, bus: u8, dev: u8, func: u8) {
    if let Some(b) = bus_behind(bus, dev, func) { c.behind[b as usize] = true; }
}

/// Walk the bus behind a PCI-to-PCI bridge. A bridge whose secondary bus is
/// unset (no firmware) is numbered here: secondary = next free bus,
/// subordinate = the last bus found below it; on that path its memory window
/// is also set to cover the BARs assigned to the devices behind it.
#[cfg(not(target_arch = "x86_64"))]
fn scan_bridge(c: &mut ScanCtx, bus: u8, dev: u8, func: u8) {
    let max = PCI_MAX_BUS.load(core::sync::atomic::Ordering::Relaxed);
    let busreg = unsafe { pci_read_config(bus, dev, func, 0x18) };
    let (sec, sub) = (((busreg >> 8) & 0xff) as u8, ((busreg >> 16) & 0xff) as u8);
    if sec > bus && sub >= sec && sec <= max {
        serial_debug("[PCI] bridge -> bus ");
        serial_debug_hex(sec as u32);
        serial_debug("\n");
        scan_bus(c, sec, true);
        return;
    }
    if sec != 0 || c.last_bus >= max { return; }
    let new = c.last_bus + 1;
    serial_debug("[PCI] numbering bridge -> bus ");
    serial_debug_hex(new as u32);
    serial_debug("\n");
    unsafe {
        pci_write_config_32(bus, dev, func, 0x18,
            (busreg & 0xff00_0000) | ((max as u32) << 16) | ((new as u32) << 8) | bus as u32);
    }
    #[cfg(target_arch = "aarch64")]
    let win = { c.mmio_next = leandros_lib::align_up(c.mmio_next, 1 << 20); c.mmio_next };
    scan_bus(c, new, true);
    unsafe {
        pci_write_config_32(bus, dev, func, 0x18,
            (busreg & 0xff00_0000) | ((c.last_bus as u32) << 16) | ((new as u32) << 8) | bus as u32);
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        c.mmio_next = leandros_lib::align_up(c.mmio_next, 1 << 20);
        if c.mmio_next > win {
            // Memory base/limit (0x20): bits 31:20 of the window's first/last byte.
            let lim = c.mmio_next - 1;
            pci_write_config_32(bus, dev, func, 0x20,
                (((lim >> 16) as u32) & 0xfff0) << 16 | (((win >> 16) as u32) & 0xfff0));
        }
        // Prefetchable window off (base > limit); I/O window off.
        pci_write_config_32(bus, dev, func, 0x24, 0x0000_fff0);
        pci_write_config_16(bus, dev, func, 0x1C, 0x00f0);
        let cmd = pci_read_config_16(bus, dev, func, 0x04);
        pci_write_config_16(bus, dev, func, 0x04, cmd | 0x6); // memory + bus master
    }
}

fn probe_function(c: &mut ScanCtx, bus: u8, dev: u8, func: u8, recurse: bool) {
        let val = unsafe { pci_read_config(bus, dev, func, 0) };
        if val == 0xFFFF_FFFF { return; }
        let vendor_id = (val & 0xFFFF) as u16;
        let device_id = (val >> 16) as u16;
        serial_debug("[PCI] Found dev ");
        serial_debug_hex(vendor_id as u32);
        serial_debug(":");
        serial_debug_hex(device_id as u32);
        if bus != 0 {
            serial_debug(" on bus ");
            serial_debug_hex(bus as u32);
        }
        serial_debug("\n");

        let class_rev = unsafe { pci_read_config(bus, dev, func, 0x08) };
        let class = (class_rev >> 24) as u8;
        let subclass = (class_rev >> 16) as u8;
        let prog_if = (class_rev >> 8) as u8;
        // Type 1 (bridge) headers have two BARs; 0x18.. are bus numbers and
        // windows, which BAR sizing must never write. Type 2 (CardBus): none.
        let htype = unsafe { pci_read_config_8(bus, dev, func, 0x0E) } & 0x7f;
        let nbars = match htype { 0 => 6, 1 => 2, _ => 0 };

        let mut bars = [0u32; 6];
        let mut i = 0usize;
        while i < nbars {
            let off = 0x10 + (i as u8 * 4);
            let orig = unsafe { pci_read_config(bus, dev, func, off) };

            // I/O-space BARs (bit 0 set): record and move on.
            if orig & 1 == 1 {
                bars[i] = orig;
                i += 1;
                continue;
            }

            let is_64 = (orig & 0x6) == 0x4; // memory BAR type bits == 10b
            #[cfg(target_arch = "aarch64")]
            let already_assigned = (orig & 0xFFFF_FFF0) != 0
                || (is_64 && unsafe { pci_read_config(bus, dev, func, off + 4) } != 0);

            // Direct boot: size and assign any unprogrammed memory BAR.
            #[cfg(target_arch = "aarch64")]
            if !already_assigned && cfg_backend().is_none() {
                unsafe {
                    pci_write_config_32(bus, dev, func, off, 0xFFFF_FFFF);
                    let sz_lo = pci_read_config(bus, dev, func, off) & 0xFFFF_FFF0;
                    let sz_hi = if is_64 {
                        pci_write_config_32(bus, dev, func, off + 4, 0xFFFF_FFFF);
                        pci_read_config(bus, dev, func, off + 4)
                    } else { 0xFFFF_FFFF };
                    let mask = ((sz_hi as u64) << 32) | (sz_lo as u64);
                    let size = (!mask).wrapping_add(1) as usize;
                    if size != 0 && c.mmio_next + size <= PCIE_MMIO_END {
                        let base = leandros_lib::align_up(c.mmio_next, size);
                        pci_write_config_32(bus, dev, func, off, base as u32);
                        if is_64 {
                            pci_write_config_32(bus, dev, func, off + 4, (base >> 32) as u32);
                        }
                        c.mmio_next = base + size;
                    }
                }
            }

            bars[i] = unsafe { pci_read_config(bus, dev, func, off) };
            serial_debug("  BAR");
            serial_debug_hex(i as u32);
            serial_debug("=");
            serial_debug_hex(bars[i]);
            serial_debug("\n");

            if is_64 && i + 1 < 6 {
                bars[i + 1] = unsafe { pci_read_config(bus, dev, func, off + 4) };
                i += 2;
            } else {
                i += 1;
            }
        }
        c.devices.push(PciDevice {
            segment: 0, bus, dev, func,
            vendor_id, device_id, class, subclass, prog_if, bars,
        });
        if recurse && htype == 1 {
            scan_bridge(c, bus, dev, func);
        }
}

/// Devices on PCI segments other than 0, found through the ACPI MCFG records
/// (x86_64; ECAM only, flat probe of every bus the record covers, no bridge
/// walk). Kept apart from [`scan`] so segment-0 users never see them: the
/// legacy-addressed free functions here cannot reach another segment. Use
/// [`PciDevice::function`] for access. Empty without such records. Task context.
pub fn scan_extra_segments() -> Vec<PciDevice> {
    #[cfg(target_arch = "x86_64")]
    {
        if let Some(d) = EXTRA_DEVICES.lock().as_ref() { return d.clone(); }
        let mut out = Vec::new();
        for r in boot::acpi_a64::extra_segment_regions(boot::acpi::mcfg_regions()) {
            for bus in r.start_bus..=r.end_bus {
                // One 1 MiB mapping per bus; devices found are re-mapped per page on first access.
                let phys = r.base + (((bus - r.start_bus) as u64) << 20);
                let va = match mm::kva::ioremap(phys, 1 << 20, mm::kva::CacheMode::Uncached) { Some(v) => v, None => continue };
                for devfn in 0..=255u8 {
                    let id = unsafe { leandros_lib::mmio::read((va + ((devfn as usize) << 12)) as *const u32) };
                    if id == 0xFFFF_FFFF || id == 0 { continue; }
                    let (dev, func) = (devfn >> 3, devfn & 7);
                    let f = PciFunction::new_seg(r.segment, bus, dev, func);
                    let page = va + ((devfn as usize) << 12);
                    let rd = |o: usize| unsafe { leandros_lib::mmio::read((page + o) as *const u32) };
                    let class_rev = rd(0x08);
                    let htype = (rd(0x0C) >> 16) as u8 & 0x7f;
                    let nbars = match htype { 0 => 6, 1 => 2, _ => 0 };
                    let mut bars = [0u32; 6];
                    for i in 0..nbars { bars[i] = rd(0x10 + i * 4); }
                    out.push(PciDevice {
                        segment: f.segment, bus, dev, func,
                        vendor_id: id as u16, device_id: (id >> 16) as u16,
                        class: (class_rev >> 24) as u8, subclass: (class_rev >> 16) as u8,
                        prog_if: (class_rev >> 8) as u8, bars,
                    });
                }
                mm::kva::iounmap(va);
            }
        }
        *EXTRA_DEVICES.lock() = Some(out.clone());
        out
    }
    #[cfg(not(target_arch = "x86_64"))]
    Vec::new()
}

#[cfg(target_arch = "x86_64")]
static EXTRA_DEVICES: Mutex<Option<Vec<PciDevice>>> = Mutex::new(None);

pub fn find_device(vendor_id: u16, device_id: u16) -> Option<PciDevice> {
    scan().into_iter().find(|d| d.vendor_id == vendor_id && d.device_id == device_id)
}

pub fn find_all_devices(vendor_id: u16, device_id: u16) -> Vec<PciDevice> {
    scan().into_iter().filter(|d| d.vendor_id == vendor_id && d.device_id == device_id).collect()
}

pub fn find_by_class(class: u8, subclass: u8, prog_if: u8) -> Vec<PciDevice> {
    scan().into_iter()
        .filter(|d| d.class == class && d.subclass == subclass && d.prog_if == prog_if)
        .collect()
}

// ════════════════════════════════════════════════════════════════════════════
// Generic PCI function helpers (lane kfacil): full 4 KiB config space through
// ECAM with a legacy fallback, capability walkers, BAR sizing, command bits.
// ════════════════════════════════════════════════════════════════════════════

/// Serialises legacy 0xCF8/0xCFC accesses: the address/data pair is two port
/// accesses and must not interleave across CPUs, or with an interrupt handler
/// that reads config space (the lock masks interrupts). Every user of the
/// ports goes through [`PciFunction::legacy`], except the last step of a
/// kexec, which runs alone (kexec/devreset.rs).
#[cfg(target_arch = "x86_64")]
static LEGACY_CFG: sched::ksync::KSpinLock<()> = sched::ksync::KSpinLock::new(());

/// Mapped ECAM pages (x86_64): (bdf, va), mapped on first use, never unmapped.
#[cfg(target_arch = "x86_64")]
static ECAM_PAGES: Mutex<Vec<(u32, usize)>> = Mutex::new(Vec::new());

/// Record the ACPI MCFG ECAM window (x86_64; called once from kernel init).
/// aarch64 already has its ECAM mapped (`init_pci`).
pub fn init_ecam_from_acpi(rsdp_phys: u64, hhdm: u64) {
    #[cfg(target_arch = "x86_64")]
    {
        // Keeps every MCFG record; ecam_page looks the bus up in segment 0.
        unsafe { boot::acpi::find_ecam_base(rsdp_phys, hhdm) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = (rsdp_phys, hhdm); }
}

/// A PCI function address with config-space accessors over all 4 KiB.
///
/// Offsets >= 0x100 need ECAM (x86_64: ACPI MCFG, recorded by
/// `init_ecam_from_acpi`; aarch64: the DTB/Limine ECAM). Without it they read
/// as all-ones and writes are dropped. Each access is a single sized access
/// (no read-modify-write of neighbouring bytes), so RW1C status bits next to
/// the written field are never clobbered. Any context, IRQ handlers included;
/// on x86_64 the first ECAM access to a function maps its page, which needs
/// task context (in IRQ context an unmapped page reads as all-ones), so touch
/// extended space once from task context first (`has_extended_config`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciFunction {
    /// PCI segment (domain). Segment 0 is reached by legacy 0xCF8 access
    /// (first 256 bytes, x86_64) and ECAM; other segments by ECAM only.
    pub segment: u16,
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
}

/// One decoded BAR.
#[derive(Debug, Clone, Copy)]
pub struct BarInfo {
    pub index: usize,
    pub io: bool,
    pub is64: bool,
    pub prefetchable: bool,
    /// Bus address (I/O port number for I/O BARs). 0 = unassigned.
    pub base: u64,
    /// Size in bytes (0 when decoded without sizing).
    pub size: u64,
}

/// Result of [`PciFunction::size_bars`].
#[derive(Debug, Clone)]
pub struct BarSizing {
    pub bars: Vec<BarInfo>,
    /// Expansion ROM BAR as found (restored).
    pub rom_orig: u32,
    /// Expansion ROM size (0 = none).
    pub rom_size: u64,
}

/// Capability ids.
pub mod cap {
    pub const PM: u8 = 0x01;
    pub const MSI: u8 = 0x05;
    pub const VENDOR: u8 = 0x09;
    pub const PCIE: u8 = 0x10;
    pub const MSIX: u8 = 0x11;
    /// Extended capability ids.
    pub const EXT_AER: u16 = 0x0001;
    pub const EXT_REBAR: u16 = 0x0015;
}

pub const CMD_IO: u16 = 1 << 0;
pub const CMD_MEMORY: u16 = 1 << 1;
pub const CMD_BUS_MASTER: u16 = 1 << 2;

impl PciDevice {
    /// The function address of a scanned device.
    pub fn function(&self) -> PciFunction { PciFunction { segment: self.segment, bus: self.bus, dev: self.dev, func: self.func } }
}

impl PciFunction {
    pub const fn new(bus: u8, dev: u8, func: u8) -> Self { Self { segment: 0, bus, dev, func } }

    /// A function on PCI segment `segment` (config access via that segment's MCFG ECAM window).
    pub const fn new_seg(segment: u16, bus: u8, dev: u8, func: u8) -> Self { Self { segment, bus, dev, func } }

    /// Cache key across segments.
    #[cfg(target_arch = "x86_64")]
    fn ecam_key(&self) -> u32 { boot::acpi_a64::function_key(self.segment, self.bus, (self.dev << 3) | self.func) }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn bdf(&self) -> u16 { ((self.bus as u16) << 8) | ((self.dev as u16) << 3) | self.func as u16 }

    /// Virtual address of this function's 4 KiB ECAM page, mapping it if
    /// needed (x86_64: task context for the first call). 0 = no ECAM.
    pub fn ecam_page(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            let devfn = (self.dev << 3) | self.func;
            let phys = match boot::acpi::mcfg_config_phys(self.segment, self.bus, devfn) { Some(p) => p, None => return 0 };
            let cached = self.ecam_page_cached();
            if cached != 0 || sched::irqctx::in_interrupt() { return cached; }
            let key = self.ecam_key();
            let va = match mm::kva::ioremap(phys, 4096, mm::kva::CacheMode::Uncached) { Some(v) => v, None => return 0 };
            let mut g = ECAM_PAGES.lock();
            if let Some(&(_, old)) = g.iter().find(|(k, _)| *k == key) {
                drop(g);
                mm::kva::iounmap(va);
                return old;
            }
            g.push((key, va));
            va
        }
        #[cfg(target_arch = "aarch64")]
        {
            let base = unsafe { PCI_ECAM_BASE };
            if base == 0 || self.segment != 0 { return 0; }
            base + ((self.bdf() as usize) << 12)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        { 0 }
    }

    /// Already-mapped ECAM page, never mapping (safe in IRQ context).
    #[cfg(target_arch = "x86_64")]
    fn ecam_page_cached(&self) -> usize {
        let key = self.ecam_key();
        ECAM_PAGES.try_lock().and_then(|g| g.iter().find(|(k, _)| *k == key).map(|&(_, v)| v)).unwrap_or(0)
    }

    /// True if offsets >= 0x100 are reachable.
    pub fn has_extended_config(&self) -> bool { self.ecam_page() != 0 || cfg_backend().is_some() }

    /// Legacy 0xCF8/0xCFC access; `size` = 1/2/4, `write` = Some(value).
    #[cfg(target_arch = "x86_64")]
    fn legacy(&self, off: u16, size: u8, write: Option<u32>) -> u32 {
        let addr = 0x8000_0000u32 | ((self.bus as u32) << 16) | ((self.dev as u32) << 11)
            | ((self.func as u32) << 8) | (off as u32 & 0xFC);
        let port = 0xCFCu16 + (off & 3);
        let _g = LEGACY_CFG.lock();
        // No `nomem`: the compiler must keep the port accesses between lock and unlock.
        unsafe {
            core::arch::asm!("out dx, eax", in("dx") 0xCF8u16, in("eax") addr, options(nostack));
            match (size, write) {
                (1, None) => { let v: u8; core::arch::asm!("in al, dx", out("al") v, in("dx") port, options(nostack)); v as u32 }
                (2, None) => { let v: u16; core::arch::asm!("in ax, dx", out("ax") v, in("dx") port, options(nostack)); v as u32 }
                (_, None) => { let v: u32; core::arch::asm!("in eax, dx", out("eax") v, in("dx") 0xCFCu16, options(nostack)); v }
                (1, Some(w)) => { core::arch::asm!("out dx, al", in("dx") port, in("al") w as u8, options(nostack)); 0 }
                (2, Some(w)) => { core::arch::asm!("out dx, ax", in("dx") port, in("ax") w as u16, options(nostack)); 0 }
                (_, Some(w)) => { core::arch::asm!("out dx, eax", in("dx") 0xCFCu16, in("eax") w, options(nostack)); 0 }
            }
        }
    }

    fn access(&self, off: u16, size: u8, write: Option<u32>) -> u32 {
        let ones = match size { 1 => 0xFF, 2 => 0xFFFF, _ => 0xFFFF_FFFF };
        if off >= 0x1000 || (off as u32) % size as u32 != 0 { return ones; }
        // x86_64: legacy for the first 256 bytes, ECAM above, as Linux
        // (`raw_pci_read`). Not ECAM for both: sizing a BAR moves it for a
        // moment, and it can then cover the ECAM window. aarch64: ECAM always.
        #[cfg(target_arch = "x86_64")]
        if off < 0x100 && self.segment == 0 { return self.legacy(off, size, write); }
        #[cfg(target_arch = "aarch64")]
        if let Some(f) = cfg_backend() { return f(self.bus, self.dev, self.func, off, size, write); }
        // aarch64 maps only buses 0..=PCI_MAX_BUS of the ECAM window: a config access to a bus beyond it (a
        // bdf a module passes in, a bridge scan) would be a data abort on an unmapped page, so it reads as absent.
        #[cfg(target_arch = "aarch64")]
        if self.bus > PCI_MAX_BUS.load(core::sync::atomic::Ordering::Relaxed) { return ones; }
        let page = self.ecam_page();
        if page == 0 { return ones; }
        let a = page + off as usize;
        unsafe {
            match (size, write) {
                (1, None) => leandros_lib::mmio::read(a as *const u8) as u32,
                (2, None) => leandros_lib::mmio::read(a as *const u16) as u32,
                (_, None) => leandros_lib::mmio::read(a as *const u32),
                (1, Some(w)) => { leandros_lib::mmio::write(a as *mut u8, w as u8); 0 }
                (2, Some(w)) => { leandros_lib::mmio::write(a as *mut u16, w as u16); 0 }
                (_, Some(w)) => { leandros_lib::mmio::write(a as *mut u32, w); 0 }
            }
        }
    }

    pub fn read8(&self, off: u16) -> u8 { self.access(off, 1, None) as u8 }
    pub fn read16(&self, off: u16) -> u16 { self.access(off, 2, None) as u16 }
    pub fn read32(&self, off: u16) -> u32 { self.access(off, 4, None) }
    pub fn write8(&self, off: u16, v: u8) { self.access(off, 1, Some(v as u32)); }
    pub fn write16(&self, off: u16, v: u16) { self.access(off, 2, Some(v as u32)); }
    pub fn write32(&self, off: u16, v: u32) { self.access(off, 4, Some(v)); }

    pub fn vendor_id(&self) -> u16 { self.read16(0x00) }
    pub fn device_id(&self) -> u16 { self.read16(0x02) }
    pub fn command(&self) -> u16 { self.read16(0x04) }
    pub fn set_command(&self, v: u16) { self.write16(0x04, v) }

    /// Set memory-space decode.
    pub fn enable_memory(&self) { let c = self.command(); if c & CMD_MEMORY == 0 { self.set_command(c | CMD_MEMORY); } }
    /// Set I/O-space decode.
    pub fn enable_io(&self) { let c = self.command(); if c & CMD_IO == 0 { self.set_command(c | CMD_IO); } }
    /// Set (or clear) bus mastering (needed for DMA and for MSI writes).
    pub fn set_bus_master(&self, on: bool) {
        let c = self.command();
        let n = if on { c | CMD_BUS_MASTER } else { c & !CMD_BUS_MASTER };
        if n != c { self.set_command(n); }
    }
    /// Memory decode + bus master in one write.
    pub fn enable_mem_and_bus_master(&self) {
        let c = self.command();
        let n = c | CMD_MEMORY | CMD_BUS_MASTER;
        if n != c { self.set_command(n); }
    }
    /// Command bit 10: forbid (true) or allow (false) INTx assertion.
    pub fn set_intx_disable(&self, disable: bool) {
        let c = self.command();
        let n = if disable { c | PCI_CMD_INTX_DISABLE } else { c & !PCI_CMD_INTX_DISABLE };
        if n != c { self.set_command(n); }
    }

    /// Every standard capability as `(id, offset)`, in list order.
    pub fn capabilities(&self) -> Vec<(u8, u16)> {
        let mut out = Vec::new();
        if self.read16(0x06) & (1 << 4) == 0 { return out; }
        let mut p = (self.read8(0x34) & !3) as u16;
        let mut guard = 0;
        while p >= 0x40 && guard < 48 {
            guard += 1;
            out.push((self.read8(p), p));
            p = (self.read8(p + 1) & !3) as u16;
        }
        out
    }

    /// Offset of the first standard capability with `id`. Allocation-free
    /// (IRQ-safe).
    pub fn find_capability(&self, id: u8) -> Option<u16> {
        if self.read16(0x06) & (1 << 4) == 0 { return None; }
        let mut p = (self.read8(0x34) & !3) as u16;
        let mut guard = 0;
        while p >= 0x40 && guard < 48 {
            guard += 1;
            if self.read8(p) == id { return Some(p); }
            p = (self.read8(p + 1) & !3) as u16;
        }
        None
    }

    /// Every extended capability (offset >= 0x100) as `(id, version, offset)`.
    /// Empty without ECAM.
    pub fn ext_capabilities(&self) -> Vec<(u16, u8, u16)> {
        let mut out = Vec::new();
        if !self.has_extended_config() { return out; }
        let mut p: u16 = 0x100;
        let mut guard = 0;
        while p >= 0x100 && p < 0x1000 && guard < 128 {
            guard += 1;
            let h = self.read32(p);
            if h == 0 || h == 0xFFFF_FFFF { break; }
            out.push(((h & 0xFFFF) as u16, ((h >> 16) & 0xF) as u8, p));
            p = ((h >> 20) & 0xFFC) as u16;
        }
        out
    }

    /// Offset of the first extended capability with `id`.
    pub fn find_ext_capability(&self, id: u16) -> Option<u16> {
        if !self.has_extended_config() { return None; }
        let mut p: u16 = 0x100;
        let mut guard = 0;
        while p >= 0x100 && p < 0x1000 && guard < 128 {
            guard += 1;
            let h = self.read32(p);
            if h == 0 || h == 0xFFFF_FFFF { break; }
            if (h & 0xFFFF) as u16 == id { return Some(p); }
            p = ((h >> 20) & 0xFFC) as u16;
        }
        None
    }

    /// Decode BAR `i` from its current value (no sizing; `size` = 0).
    pub fn bar(&self, i: usize) -> Option<BarInfo> {
        if i >= 6 { return None; }
        let off = 0x10 + 4 * i as u16;
        let v = self.read32(off);
        if v & 1 == 1 {
            return Some(BarInfo { index: i, io: true, is64: false, prefetchable: false, base: (v & !3) as u64, size: 0 });
        }
        let is64 = (v & 6) == 4;
        let hi = if is64 && i < 5 { self.read32(off + 4) as u64 } else { 0 };
        Some(BarInfo { index: i, io: false, is64, prefetchable: v & 8 != 0, base: (hi << 32) | (v & !0xF) as u64, size: 0 })
    }

    /// Size every BAR and the expansion ROM BAR the safe way: local IRQs
    /// masked, memory + I/O decode off for the duration, every register and
    /// then COMMAND restored bit-for-bit (Linux's procedure; this is the code
    /// `nvidia_probe` shipped with, factored out). Nothing is printed inside
    /// the window. Only the first 256 bytes are touched.
    pub fn size_bars(&self) -> BarSizing {
        let (bus, dev, func) = (self.bus, self.dev, self.func);
        let rd = |off: u8| unsafe { pci_read_config_32(bus, dev, func, off) };
        let wr = |off: u8, v: u32| unsafe { pci_write_config_32(bus, dev, func, off, v) };
        let mut orig = [0u32; 7];
        let mut sz = [0u32; 7];
        let mut kind64 = [false; 6];
        let irq = sched::ksync::irq_save();
        let cmd = unsafe { pci_read_config_16(bus, dev, func, 0x04) };
        unsafe { pci_write_config_16(bus, dev, func, 0x04, cmd & !0x3); }
        let mut i = 0;
        while i < 6 {
            let off = 0x10 + 4 * i as u8;
            let o = rd(off);
            wr(off, 0xFFFF_FFFF);
            let v = rd(off);
            wr(off, o);
            orig[i] = o;
            sz[i] = v;
            if o & 1 == 0 && (o & 6) == 4 && i + 1 < 6 {
                kind64[i] = true;
                let o2 = rd(off + 4);
                wr(off + 4, 0xFFFF_FFFF);
                let v2 = rd(off + 4);
                wr(off + 4, o2);
                orig[i + 1] = o2;
                sz[i + 1] = v2;
                i += 2;
            } else {
                i += 1;
            }
        }
        // Expansion ROM BAR: size with the enable bit clear.
        let rom_orig = rd(0x30);
        wr(0x30, 0xFFFF_F800);
        let rom_sz = rd(0x30) & 0xFFFF_F800;
        wr(0x30, rom_orig);
        unsafe { pci_write_config_16(bus, dev, func, 0x04, cmd); }
        sched::ksync::irq_restore(irq);

        let mut bars = Vec::new();
        let mut i = 0;
        while i < 6 {
            let (o, v) = (orig[i], sz[i]);
            if v == 0 || (v == 0xFFFF_FFFF && o == 0xFFFF_FFFF) { i += 1; continue; }
            if o & 1 == 1 {
                let size = (!(v & !3)).wrapping_add(1) & 0xFFFF;
                bars.push(BarInfo { index: i, io: true, is64: false, prefetchable: false, base: (o & !3) as u64, size: size as u64 });
                i += 1;
            } else if kind64[i] {
                let mask = ((sz[i + 1] as u64) << 32) | (v & !0xF) as u64;
                let size = (!mask).wrapping_add(1);
                let base = ((orig[i + 1] as u64) << 32) | (o & !0xF) as u64;
                bars.push(BarInfo { index: i, io: false, is64: true, prefetchable: o & 8 != 0, base, size });
                i += 2;
            } else {
                let size = (!(v & !0xF)).wrapping_add(1) as u64;
                bars.push(BarInfo { index: i, io: false, is64: false, prefetchable: o & 8 != 0, base: (o & !0xF) as u64, size });
                i += 1;
            }
        }
        let rom_size = if rom_sz == 0 { 0 } else { (!rom_sz).wrapping_add(1) as u64 };
        BarSizing { bars, rom_orig, rom_size }
    }

    /// Size and map memory BAR `i` with cache attribute `mode` (KVA window).
    /// Returns `(virtual address, size)`. Task context.
    pub fn map_bar(&self, i: usize, mode: mm::kva::CacheMode) -> Option<(usize, u64)> {
        let s = self.size_bars();
        // Behind a non-ECAM backend bus address 0 is a real placement (RP1's
        // BAR1); `bus_to_cpu` turns the bus address into the CPU one.
        let zero_ok = cfg_backend().is_some();
        let b = s.bars.iter().find(|b| b.index == i && !b.io && (b.base != 0 || zero_ok) && b.size != 0)?;
        let va = mm::kva::ioremap(bus_to_cpu(b.base), b.size as usize, mode)?;
        Some((va, b.size))
    }

    /// The GIC INTID this function's INTx pin is wired to on QEMU `virt`
    /// (PCIe host bridge INTA..D = SPIs 3..6, standard slot swizzle; same
    /// mapping virtio-gpu uses). x86_64: None (INTx routing needs ACPI _PRT;
    /// use MSI there).
    pub fn intx_line(&self) -> Option<u32> {
        let pin = self.read8(0x3D);
        if pin == 0 || pin > 4 { return None; }
        #[cfg(all(target_arch = "aarch64", not(any(feature = "rpi5", feature = "raspi4b"))))]
        { return Some(32 + 3 + ((self.dev as u32 + (pin as u32 - 1)) % 4)); }
        #[allow(unreachable_code)]
        None
    }
}

/// Byte write to config space at `offset` < 0x100 (a single byte access; no
/// read-modify-write of the neighbouring bytes).
pub unsafe fn pci_write_config_8(bus: u8, dev: u8, func: u8, offset: u8, val: u8) {
    PciFunction::new(bus, dev, func).write8(offset as u16, val)
}

/// First scanned function with this vendor/device id.
pub fn find_function(vendor_id: u16, device_id: u16) -> Option<PciFunction> {
    find_device(vendor_id, device_id).map(|d| d.function())
}

/// `/proc/pcipm`: the PCIe power-management and error-reporting state of
/// every function, one line each, for comparing a cold boot with a kexec
/// (lane kexecpm). Fields (hex, `-` = capability absent):
/// `lnkctl` (ASPM bits 1:0, CLKREQ bit 8), `devctl` (error reporting 3:0),
/// `devctl2` (LTR enable bit 10), `ltr` (LTR ext cap: no-snoop<<16 | snoop),
/// `l1ss` cap/ctl1/ctl2, `aer` uncor-status/mask/severity cor-status/mask
/// cap-ctl [root-cmd].
pub fn pm_report() -> Option<alloc::string::String> {
    use core::fmt::Write;
    let mut s = alloc::string::String::new();
    for d in scan().iter() {
        let f = d.function();
        let _ = write!(s, "{:02x}:{:02x}.{} {:04x}:{:04x} {:02x}{:02x}", d.bus, d.dev, d.func,
                       d.vendor_id, d.device_id, d.class, d.subclass);
        match f.find_capability(0x10) {
            Some(p) => { let _ = write!(s, " devctl={:04x} lnkctl={:04x} devctl2={:04x}",
                                        f.read16(p + 8), f.read16(p + 0x10), f.read16(p + 0x28)); }
            None => { s.push_str(" pcie=-"); }
        }
        match f.find_ext_capability(0x18) {
            Some(p) => { let _ = write!(s, " ltr={:08x}", f.read32(p + 4)); }
            None => { s.push_str(" ltr=-"); }
        }
        match f.find_ext_capability(0x1E) {
            Some(p) => { let _ = write!(s, " l1ss={:08x}/{:08x}/{:08x}", f.read32(p + 4), f.read32(p + 8), f.read32(p + 0xC)); }
            None => { s.push_str(" l1ss=-"); }
        }
        match f.find_ext_capability(0x01) {
            Some(p) => {
                let _ = write!(s, " aer={:08x}/{:08x}/{:08x} {:08x}/{:08x} {:08x}", f.read32(p + 4), f.read32(p + 8),
                               f.read32(p + 0xC), f.read32(p + 0x10), f.read32(p + 0x14), f.read32(p + 0x18));
                if d.class == 0x06 && d.subclass == 0x04 { let _ = write!(s, " rootcmd={:08x}", f.read32(p + 0x2C)); }
            }
            None => { s.push_str(" aer=-"); }
        }
        s.push('\n');
    }
    Some(s)
}
