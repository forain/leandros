//! Virtio PCI devices across a sleep.
//!
//! A suspend to RAM ends with a reset of every virtio device: features, queue addresses and vectors are gone, the
//! rings in memory are not. A driver keeps a `VirtioState` from before the sleep. After the wake, when `lost` says
//! that the device was reset, it calls `reset`, empties its rings (`ring_restart`), then `restore`, posts what the
//! device needs, `start`, and rings the doorbells. A device that kept its state (a freeze without a platform sleep)
//! is left alone.
//!
//! Offsets are those of `struct virtio_pci_common_cfg` (virtio 1.2, 4.1.4.3).

use crate::mmio::{read, write};

const DEVICE_FEATURE_SELECT: usize = 0x00;
const DEVICE_FEATURE: usize = 0x04;
const DRIVER_FEATURE_SELECT: usize = 0x08;
const DRIVER_FEATURE: usize = 0x0C;
const CONFIG_MSIX_VECTOR: usize = 0x10;
const NUM_QUEUES: usize = 0x12;
const DEVICE_STATUS: usize = 0x14;
const QUEUE_SELECT: usize = 0x16;
const QUEUE_SIZE: usize = 0x18;
const QUEUE_MSIX_VECTOR: usize = 0x1A;
const QUEUE_ENABLE: usize = 0x1C;
/// Six 32-bit words: descriptor table, driver area, device area (low word first).
const QUEUE_ADDR: usize = 0x20;

const ACKNOWLEDGE: u8 = 1;
const DRIVER: u8 = 2;
const DRIVER_OK: u8 = 4;
const FEATURES_OK: u8 = 8;

/// The drivers here use the first four queues at most.
const MAX_QUEUES: usize = 8;

#[derive(Clone, Copy)]
struct Queue { index: u16, size: u16, vector: u16, addr: [u32; 6] }

#[derive(Clone, Copy)]
pub struct VirtioState {
    features: [u32; 2],
    config_vector: u16,
    queues: [Queue; MAX_QUEUES],
    n: usize,
}

/// # Safety
/// `cfg` is the mapped common configuration of a virtio device, and no one else uses it during any call here (the
/// queue and feature selectors are shared). `ring_restart` needs a device that is reset.
impl VirtioState {
    /// What the driver has programmed, read back from the running device.
    pub unsafe fn save(cfg: usize) -> Self {
        let mut s = VirtioState {
            features: [0; 2], config_vector: read((cfg + CONFIG_MSIX_VECTOR) as *const u16),
            queues: [Queue { index: 0, size: 0, vector: 0, addr: [0; 6] }; MAX_QUEUES], n: 0,
        };
        for (i, f) in s.features.iter_mut().enumerate() {
            write((cfg + DRIVER_FEATURE_SELECT) as *mut u32, i as u32);
            *f = read((cfg + DRIVER_FEATURE) as *const u32);
        }
        let n = read((cfg + NUM_QUEUES) as *const u16).min(MAX_QUEUES as u16);
        for index in 0..n {
            write((cfg + QUEUE_SELECT) as *mut u16, index);
            if read((cfg + QUEUE_ENABLE) as *const u16) != 1 { continue; }
            let mut q = Queue { index, size: read((cfg + QUEUE_SIZE) as *const u16),
                                vector: read((cfg + QUEUE_MSIX_VECTOR) as *const u16), addr: [0; 6] };
            for (i, a) in q.addr.iter_mut().enumerate() { *a = read((cfg + QUEUE_ADDR + 4 * i) as *const u32); }
            s.queues[s.n] = q;
            s.n += 1;
        }
        s
    }

    /// Program the reset device as it was. It does not run yet (`start`). False: it refused the features.
    pub unsafe fn restore(&self, cfg: usize) -> bool {
        let status = (cfg + DEVICE_STATUS) as *mut u8;
        write(status, ACKNOWLEDGE);
        write(status, ACKNOWLEDGE | DRIVER);
        for (i, f) in self.features.iter().enumerate() {
            write((cfg + DRIVER_FEATURE_SELECT) as *mut u32, i as u32);
            write((cfg + DRIVER_FEATURE) as *mut u32, *f);
        }
        write(status, ACKNOWLEDGE | DRIVER | FEATURES_OK);
        if read(status) != ACKNOWLEDGE | DRIVER | FEATURES_OK { return false; }
        write((cfg + CONFIG_MSIX_VECTOR) as *mut u16, self.config_vector);
        for q in &self.queues[..self.n] {
            write((cfg + QUEUE_SELECT) as *mut u16, q.index);
            if read((cfg + QUEUE_SIZE) as *const u16) < q.size { return false; }
            write((cfg + QUEUE_SIZE) as *mut u16, q.size);
            write((cfg + QUEUE_MSIX_VECTOR) as *mut u16, q.vector);
            for (i, a) in q.addr.iter().enumerate() { write((cfg + QUEUE_ADDR + 4 * i) as *mut u32, *a); }
            write((cfg + QUEUE_ENABLE) as *mut u16, 1);
        }
        true
    }
}

/// The device no longer runs with the driver's setup: it was reset, or does not answer.
///
/// # Safety
/// `cfg` is the mapped common configuration of a virtio device.
pub unsafe fn lost(cfg: usize) -> bool {
    let s = read((cfg + DEVICE_STATUS) as *const u8);
    s == 0xFF || s & DRIVER_OK == 0
}

/// Reset, with a bounded wait until the device says that it is done. False: it does not answer.
///
/// # Safety
/// As `lost`.
pub unsafe fn reset(cfg: usize) -> bool {
    let status = (cfg + DEVICE_STATUS) as *mut u8;
    write(status, 0);
    for _ in 0..1_000_000 {
        match read(status) { 0 => return true, 0xFF => return false, _ => core::hint::spin_loop() }
    }
    false
}

/// DRIVER_OK: the device may use the queues from now on.
///
/// # Safety
/// As `lost`, after a `restore` that returned true.
pub unsafe fn start(cfg: usize) {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    write((cfg + DEVICE_STATUS) as *mut u8, ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
}

/// Feature negotiation of a driver that uses none of the device's own features: accept VIRTIO_F_VERSION_1 (bit 32)
/// when the device offers it, and nothing else. A driver of a modern device has to accept that bit (virtio 1.2, 6.1);
/// without it QEMU takes the device for a legacy one and cannot load its saved state. FEATURES_OK and its read-back
/// stay with the caller.
///
/// # Safety
/// As `lost`; the device status holds ACKNOWLEDGE and DRIVER.
pub unsafe fn accept_version_1(cfg: usize) {
    write((cfg + DRIVER_FEATURE_SELECT) as *mut u32, 0);
    write((cfg + DRIVER_FEATURE) as *mut u32, 0);
    write((cfg + DEVICE_FEATURE_SELECT) as *mut u32, 1);
    let high = read((cfg + DEVICE_FEATURE) as *const u32);
    write((cfg + DRIVER_FEATURE_SELECT) as *mut u32, 1);
    write((cfg + DRIVER_FEATURE) as *mut u32, high & 1);
}

/// Begin both rings of a queue again at index 0, as the reset device does. The first `posted` slots of the available
/// ring get the descriptors 0, 1, ... and are offered. The flags stay.
///
/// # Safety
/// `avail` and `used` are the rings of a queue with at least `posted` entries, and the device does not use them.
pub unsafe fn ring_restart(avail: *mut u8, used: *mut u8, posted: u16) {
    for i in 0..posted { (avail.add(4) as *mut u16).add(i as usize).write_volatile(i); }
    (used.add(2) as *mut u16).write_volatile(0);
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    (avail.add(2) as *mut u16).write_volatile(posted);
}

/// What a virtio input device is, from the event types it reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputKind { Keyboard, Tablet, Mouse }

/// `abs_size`: size of the device's EV_ABS bitmap. `rel0`: first byte of its EV_REL bitmap
/// (bit 0 REL_X, bit 1 REL_Y). Absolute axes make a tablet (which may report a wheel too),
/// relative motion on both axes a mouse, anything else a keyboard.
pub fn input_kind(abs_size: u8, rel0: u8) -> InputKind {
    if abs_size != 0 { InputKind::Tablet }
    else if rel0 & 3 == 3 { InputKind::Mouse }
    else { InputKind::Keyboard }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_devices_are_told_apart_by_their_event_types() {
        assert_eq!(input_kind(0, 0), InputKind::Keyboard);
        assert_eq!(input_kind(1, 0), InputKind::Tablet);
        assert_eq!(input_kind(1, 0x03), InputKind::Tablet);
        assert_eq!(input_kind(0, 0x03), InputKind::Mouse);
        // A wheel or one axis alone is not a pointing device.
        assert_eq!(input_kind(0, 0x01), InputKind::Keyboard);
        assert_eq!(input_kind(0, 0x40), InputKind::Keyboard);
    }

    #[test]
    fn save_and_restore_name_the_same_registers() {
        // Plain memory in place of the device: one queue is enough to see every offset.
        let mut dev = [0u32; 16];
        let cfg = dev.as_mut_ptr() as usize;
        unsafe {
            write((cfg + NUM_QUEUES) as *mut u16, 1);
            write((cfg + CONFIG_MSIX_VECTOR) as *mut u16, 0xFFFF);
            write((cfg + QUEUE_SIZE) as *mut u16, 64);
            write((cfg + QUEUE_MSIX_VECTOR) as *mut u16, 3);
            write((cfg + QUEUE_ENABLE) as *mut u16, 1);
            for i in 0..6 { write((cfg + QUEUE_ADDR + 4 * i) as *mut u32, 0x1000 + i as u32); }
            write((cfg + DEVICE_STATUS) as *mut u8, 0xF);
            assert!(!lost(cfg));
            let s = VirtioState::save(cfg);
            assert_eq!(s.n, 1);
            let before: [u32; 6] = core::array::from_fn(|i| read((cfg + QUEUE_ADDR + 4 * i) as *const u32));
            for i in 0..6 { write((cfg + QUEUE_ADDR + 4 * i) as *mut u32, 0); }
            write((cfg + QUEUE_MSIX_VECTOR) as *mut u16, 0xFFFF);
            write((cfg + QUEUE_ENABLE) as *mut u16, 0);
            assert!(reset(cfg) && lost(cfg));
            assert!(s.restore(cfg));
            assert!(lost(cfg));
            start(cfg);
            assert!(!lost(cfg));
            assert_eq!(before, core::array::from_fn(|i| read((cfg + QUEUE_ADDR + 4 * i) as *const u32)));
            assert_eq!(read((cfg + QUEUE_MSIX_VECTOR) as *const u16), 3);
            assert_eq!(read((cfg + QUEUE_ENABLE) as *const u16), 1);
            // A device that offers a smaller queue than before is not set up.
            write((cfg + QUEUE_SIZE) as *mut u16, 32);
            assert!(!s.restore(cfg));
        }
    }

    #[test]
    fn only_version_1_is_accepted() {
        // Plain memory shows the last write of each register: the high word of the features.
        for (offered, accepted) in [(0xFFFF_FFFFu32, 1u32), (0x0000_0002, 0)] {
            let mut dev = [0u32; 16];
            dev[DEVICE_FEATURE / 4] = offered;
            unsafe { accept_version_1(dev.as_mut_ptr() as usize); }
            assert_eq!(dev[DEVICE_FEATURE_SELECT / 4], 1);
            assert_eq!(dev[DRIVER_FEATURE_SELECT / 4], 1);
            assert_eq!(dev[DRIVER_FEATURE / 4], accepted);
        }
    }

    #[test]
    fn a_restarted_ring_offers_the_buffers_in_order() {
        let (mut avail, mut used) = ([0xAAAAu16; 12], [0xAAAAu16; 12]);
        avail[0] = 1;
        unsafe { ring_restart(avail.as_mut_ptr() as *mut u8, used.as_mut_ptr() as *mut u8, 4); }
        assert_eq!(avail[..7], [1, 4, 0, 1, 2, 3, 0xAAAA]);
        assert_eq!(used[1], 0);
        unsafe { ring_restart(avail.as_mut_ptr() as *mut u8, used.as_mut_ptr() as *mut u8, 0); }
        assert_eq!(avail[1], 0);
    }
}
