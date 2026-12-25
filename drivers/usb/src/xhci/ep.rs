//! Generic bulk and interrupt endpoints of a class-claimed function (the usbfs module, CONFIG_USB_DEVIO).
//!
//! `config_eps` gives every bulk/interrupt endpoint of one interface alternate setting a transfer ring
//! (Configure Endpoint) and `xfer` runs one synchronous transfer on any of them: the same TD machinery
//! as the mass-storage `bulk`, which does not care whether the endpoint is bulk or interrupt. The caller
//! serialises transfers on one endpoint (they share the endpoint's bounce buffer).

use alloc::vec::Vec;

use super::isoch::UsbFunction;
use super::*;

pub use crate::cfgdesc::{scan_eps, EpDesc};

/// A new endpoint for descriptor `e`, with an empty ring.
fn endpoint_for(f: &UsbFunction, e: &EpDesc, dma32: bool) -> Result<(usize, Endpoint), &'static str> {
    let (intr, inp) = (e.attr & 3 == 3, e.addr & 0x80 != 0);
    let ty = match (intr, inp) {
        (false, true) => EP_TYPE_BULK_IN, (false, false) => EP_TYPE_BULK_OUT,
        (true, true) => EP_TYPE_INTR_IN, (true, false) => EP_TYPE_INTR_OUT,
    };
    let mps = e.mps & 0x7FF;
    let burst = if f.speed >= SPEED_SS { e.burst } else if f.speed == SPEED_HS && intr { ((e.mps >> 11) & 3) as u8 } else { 0 };
    let interval = if intr { interval_field(f.speed, false, e.interval) } else { 0 };
    let ring = ProducerRing::new(dma32).ok_or("oom: endpoint ring")?;
    let mut ep = Endpoint::new(ring, ty, mps, burst, interval, if intr { mps.max(8) } else { 3072 });
    if intr { ep.esit = mps as u32 * (burst as u32 + 1); }
    Ok((dci_of(e.addr), ep))
}

fn bulk_or_intr(e: &EpDesc) -> bool { matches!(e.attr & 3, 2 | 3) }

/// Configure the bulk and interrupt endpoints of `iface` / `alt`. With `set_alt` this is SET_INTERFACE:
/// the endpoints of the setting before leave first, because the same address can have another packet
/// size or type now. Without it, endpoints that are configured already stay. The caller has ended the
/// transfers on the endpoints of the interface. Task context.
pub fn config_eps(f: &UsbFunction, iface: u8, alt: u8, set_alt: bool) -> Result<(), &'static str> {
    f.check()?;
    let dma32 = f.hc.lock().dma32;
    let new: Vec<EpDesc> = scan_eps(&f.cfg, iface, Some(alt)).into_iter().filter(bulk_or_intr).collect();
    if set_alt { return set_interface(f, iface, alt, &new, dma32); }
    let mut add: Vec<(usize, Endpoint)> = Vec::new();
    for e in &new {
        if f.hc.lock().ep_of(f.slot, f.serial, dci_of(e.addr)).is_some() { continue; }
        add.push(endpoint_for(f, e, dma32)?);
    }
    configure_eps(&f.hc, f.slot, f.serial, add)?;
    if alt != 0 {
        control_on(&f.hc, f.slot, f.serial, 0x01, 11, alt as u16, iface as u16, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
            .map_err(|_| "SET_INTERFACE failed")?;
    }
    Ok(())
}

fn set_interface(f: &UsbFunction, iface: u8, alt: u8, new: &[EpDesc], dma32: bool) -> Result<(), &'static str> {
    let hc = &f.hc;
    // Everything that can fail for lack of memory comes before the first change: the new endpoints, and
    // fresh copies of the old ones for the way back.
    let mut add = Vec::with_capacity(new.len());
    for e in new { add.push(endpoint_for(f, e, dma32)?); }
    let mut old: Vec<(usize, Endpoint)> = Vec::new();
    let mut old_mask = 0u32;
    for e in scan_eps(&f.cfg, iface, None) {
        let dci = dci_of(e.addr);
        if dci < 2 || old_mask & (1 << dci) != 0 { continue; }
        let Some((ty, mps, burst, interval, avg, esit)) = hc.lock().ep_of(f.slot, f.serial, dci)
            .map(|o| (o.ep_type, o.mps, o.burst, o.interval, o.avg_trb, o.esit)) else { continue };
        let mut c = Endpoint::new(ProducerRing::new(dma32).ok_or("oom: endpoint ring")?, ty, mps, burst, interval, avg);
        c.esit = esit;
        old.push((dci, c));
        old_mask |= 1 << dci;
    }
    for (dci, _) in &old { let _ = run_cmd_on(hc, f.slot, f.serial, ep_cmd(TRB_STOP_EP, f.slot, *dci)); } // an error means it does not run
    if old_mask != 0 { drop_eps(hc, f.slot, f.serial, old_mask)?; }
    let new_mask = add.iter().fold(0u32, |m, (d, _)| m | 1 << d);
    let mut r = configure_eps(hc, f.slot, f.serial, add);
    if r.is_ok() {
        r = match control_on(hc, f.slot, f.serial, 0x01, 11, alt as u16, iface as u16, CtrlData::None, ENUM_CTRL_TIMEOUT_MS) {
            Ok(_) => return Ok(()),
            // A device with one setting may refuse the request; the data toggles start over by hand then.
            Err(UsbErr::Stall) if crate::cfgdesc::alt_settings(&f.cfg, iface) == 1 => {
                for e in new { clear_toggle(f, e.addr); }
                return Ok(());
            }
            Err(_) => Err("SET_INTERFACE failed"),
        };
        if new_mask != 0 { drop_eps(hc, f.slot, f.serial, new_mask)?; }
    }
    // Back to the setting before, which the device still has.
    let addrs: Vec<u8> = old.iter().map(|(d, _)| (*d / 2) as u8 | if d & 1 != 0 { 0x80 } else { 0 }).collect();
    if configure_eps(hc, f.slot, f.serial, old).is_ok() { for a in addrs { clear_toggle(f, a); } }
    r
}

/// The host's side of `ep` is new: let the device start with DATA0 as well.
fn clear_toggle(f: &UsbFunction, ep: u8) {
    let _ = control_on(&f.hc, f.slot, f.serial, 0x02, 1, 0, ep as u16, CtrlData::None, CLASS_CTRL_TIMEOUT_MS);
}

/// Whether endpoint `ep` has a transfer ring. Never true for endpoint 0,
/// which has only control transfers.
pub fn configured(f: &UsbFunction, ep: u8) -> bool {
    dci_of(ep) >= 2 && f.check().is_ok() && f.hc.lock().ep_of(f.slot, f.serial, dci_of(ep)).is_some()
}

/// One synchronous transfer (IN when bit 7 of `ep` is set). Ok(bytes). A short packet ends it. `stop` ends it
/// early, as the timeout does: the controller has let go of the buffer when this returns.
pub fn xfer(f: &UsbFunction, ep: u8, buf: &mut [u8], timeout_ms: u32, stop: &dyn Fn() -> bool) -> Result<usize, UsbErr> {
    let dci = dci_of(ep);
    if dci < 2 || f.check().is_err() { return Err(UsbErr::Disconnected); }
    if ep & 0x80 != 0 { bulk_or(&f.hc, f.slot, f.serial, dci, None, Some(buf), timeout_ms, stop) }
    else { bulk_or(&f.hc, f.slot, f.serial, dci, Some(&*buf), None, timeout_ms, stop) }
}

/// Reset the endpoint on the host side and CLEAR_FEATURE(ENDPOINT_HALT) on the device.
pub fn clear_halt(f: &UsbFunction, ep: u8) -> Result<(), UsbErr> {
    f.check().map_err(|_| UsbErr::Disconnected)?;
    if dci_of(ep) >= 2 { reset_ep_toggle(&f.hc, f.slot, f.serial, dci_of(ep))?; }
    control_on(&f.hc, f.slot, f.serial, 0x02, 1, 0, ep as u16, CtrlData::None, CLASS_CTRL_TIMEOUT_MS)?;
    Ok(())
}
