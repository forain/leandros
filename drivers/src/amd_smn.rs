//! AMD SMN (System Management Network) read access through the root complex 00:00.0 index/data pair
//! (config 0x60 / 0x64), as Linux `amd_smn_read` does. Read-only and allow-listed: the thermal registers
//! only (k10temp). One lock serialises the index/data pair. Node 0 (single socket) only.
use spin::Mutex;

const AMD: u16 = 0x1022;
const SMN_INDEX: u8 = 0x60;
const SMN_DATA: u8 = 0x64;

/// SMN addresses a caller may read: the reported temperature control block and the CCD temperature registers.
pub const ALLOWED: core::ops::Range<u32> = 0x0005_9800..0x0005_9c00;

static LOCK: Mutex<()> = Mutex::new(());

/// True when `addr` (4-byte aligned) may be read through the export.
pub fn allowed(addr: u32) -> bool { addr & 3 == 0 && ALLOWED.contains(&addr) }

/// Read one SMN register of node 0. `None`: not an AMD root complex, node != 0, or address not allowed.
pub fn read(node: u32, addr: u32) -> Option<u32> {
    if node != 0 || !allowed(addr) { return None; }
    // SAFETY: plain PCI config cycles to the host bridge.
    unsafe {
        if crate::pci::pci_read_config_16(0, 0, 0, 0x00) != AMD { return None; }
        let _g = LOCK.lock();
        crate::pci::pci_write_config_32(0, 0, 0, SMN_INDEX, addr);
        let v = crate::pci::pci_read_config_32(0, 0, 0, SMN_DATA);
        // Park the index on a harmless address so a stray data read elsewhere cannot hit a live register.
        crate::pci::pci_write_config_32(0, 0, 0, SMN_INDEX, 0);
        Some(v)
    }
}
