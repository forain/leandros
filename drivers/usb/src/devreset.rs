//! Reset of an enumerated device in place, kept apart from the hot-plug scan. Both work on whole root ports, because the
//! scan of a hub and the reset of a device behind it use the same hub.

use alloc::vec::Vec;
use spin::Mutex;

use crate::platform::{wait_until, Deadline};
use crate::xhci::isoch::UsbFunction;
use crate::xhci::{self, reset::Place};
use crate::{usb_log, Controller, CONTROLLERS, DEVICES, HUBS, PM_ACTIVE};

/// Longer than all steps of a reset together. A thread that is killed during a reset leaves its entry behind.
const RESET_MAX_MS: u32 = 60_000;
/// How long a reset waits for the scan to leave the port (it may be enumerating a device there), or for another reset.
const WAIT_MS: u32 = 10_000;

pub enum ResetErr {
    /// Not a device to be reset, or its port is in use. Nothing was done.
    Busy,
    /// The device left, or did not come back as it was: the next scan enumerates it again.
    Gone,
}

struct Active { bus: u8, port: u8, route: u32, ticket: u32, until: Deadline }

struct Ports {
    /// (bus, root port) the scan works on.
    scan: Vec<(u8, u8)>,
    resets: Vec<Active>,
    /// (bus, root port, route) of devices whose reset failed.
    failed: Vec<(u8, u8, u32)>,
    ticket: u32,
}

static PORTS: Mutex<Ports> = Mutex::new(Ports { scan: Vec::new(), resets: Vec::new(), failed: Vec::new(), ticket: 0 });

impl Ports {
    /// A reset that never ended failed.
    fn expire(&mut self) {
        while let Some(i) = self.resets.iter().position(|r| r.until.expired()) {
            let r = self.resets.swap_remove(i);
            self.failed.push((r.bus, r.port, r.route));
        }
    }
}

/// The scan works on this root port until this is dropped.
pub(crate) struct ScanPort(u8, u8);

impl ScanPort {
    /// None: a device on the root port is being reset.
    pub(crate) fn enter(bus: u8, port: u8) -> Option<ScanPort> {
        let mut p = PORTS.lock();
        p.expire();
        if p.resets.iter().any(|r| (r.bus, r.port) == (bus, port)) { return None; }
        p.scan.push((bus, port));
        Some(ScanPort(bus, port))
    }
}

impl Drop for ScanPort {
    fn drop(&mut self) {
        let mut p = PORTS.lock();
        if let Some(i) = p.scan.iter().position(|&s| s == (self.0, self.1)) { p.scan.swap_remove(i); }
    }
}

/// Whether the device at (bus, root port, route) has to be enumerated again after a failed reset. Asked once.
pub(crate) fn take_failed(bus: u8, port: u8, route: u32) -> bool {
    let mut p = PORTS.lock();
    let n = p.failed.len();
    p.failed.retain(|&f| f != (bus, port, route));
    p.failed.len() != n
}

/// The device at (bus, root port, route) and those behind it have left.
pub(crate) fn forget(bus: u8, port: u8, route: u32) {
    PORTS.lock().failed.retain(|&(b, p, r)| !(b == bus && p == port && crate::under(r, route)));
}

fn enter_reset(bus: u8, port: u8, route: u32) -> Option<u32> {
    let mut t = None;
    wait_until(WAIT_MS, || {
        let mut p = PORTS.lock();
        p.expire();
        if p.scan.contains(&(bus, port)) || p.resets.iter().any(|r| (r.bus, r.port) == (bus, port)) { return false; }
        p.ticket = p.ticket.wrapping_add(1);
        let ticket = p.ticket;
        p.resets.push(Active { bus, port, route, ticket, until: Deadline::after_ms(RESET_MAX_MS) });
        t = Some(ticket);
        true
    });
    t
}

/// Linux's `usb_reset_device` for the device of `f`: port reset, new address, the descriptors compared, the configuration
/// selected again. Slot and device number stay. Endpoints other than 0 are gone afterwards. The caller owns the whole
/// device and has ended its transfers. Hubs, and devices the built-in storage and HID drivers use, are refused. Task context.
pub fn reset_function(f: &UsbFunction) -> Result<(), ResetErr> {
    let bus = {
        let c: Vec<Controller> = CONTROLLERS.lock().clone();
        c.iter().position(|c| alloc::sync::Arc::ptr_eq(c, &f.hc)).ok_or(ResetErr::Gone)? as u8 + 1
    };
    let find = || DEVICES.lock().iter().find(|d| d.bus == bus && d.slot == f.slot).cloned();
    let i = find().ok_or(ResetErr::Gone)?;
    let ticket = enter_reset(bus, i.port, i.route).ok_or(ResetErr::Busy)?;
    let r = (|| {
        // Again: the device may have left while this waited.
        if !f.connected() { return Err(ResetErr::Gone); }
        let i = find().ok_or(ResetErr::Gone)?;
        let hub = HUBS.lock().iter().filter(|(b, h)| *b == bus && h.root_port == i.port)
            .find_map(|(_, h)| (1..=h.nports).find(|&p| h.child_route(p) == i.route).map(|p| (*h, p)));
        if PM_ACTIVE.load(core::sync::atomic::Ordering::Acquire) || i.class == 0x09
            || i.hid & !crate::hid::ROLE_HID_UNSUPPORTED != 0 || i.mass_storage {
            return Err(ResetErr::Busy);
        }
        if i.route != 0 && hub.is_none() { return Err(ResetErr::Gone); }
        xhci::reset::reset_device(f, &Place { port: i.port, route: i.route, hub }, &i.descriptors).map_err(|why| {
            usb_log!("[USB] Bus {:03} Device {:03}: reset failed: {}\n", bus, i.address, why);
            // Its transfers fail from now on; the scan tells the drivers.
            xhci::reset::mark_gone(f);
            let mut p = PORTS.lock();
            // Not there any more: `expire` has noted it.
            if p.resets.iter().any(|x| x.ticket == ticket) { p.failed.push((bus, i.port, i.route)); }
            ResetErr::Gone
        })
    })();
    PORTS.lock().resets.retain(|x| x.ticket != ticket);
    r
}
