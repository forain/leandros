//! Generic bulk and interrupt endpoints of a class-claimed function (the usbfs module, CONFIG_USB_DEVIO).
//!
//! `config_eps` gives every bulk/interrupt endpoint of one interface alternate setting a transfer ring
//! (Configure Endpoint) and `xfer` runs one synchronous transfer on any of them: the same TD machinery
//! as the mass-storage `bulk`, which does not care whether the endpoint is bulk or interrupt. The caller
//! serialises transfers on one endpoint (they share the endpoint's bounce buffer).

use alloc::vec::Vec;

use super::isoch::UsbFunction;
use super::*;

/// One endpoint descriptor of an interface alternate setting.
#[derive(Clone, Copy, Debug)]
pub struct EpDesc { pub addr: u8, pub attr: u8, pub mps: u16, pub interval: u8, pub burst: u8 }

/// The endpoints of interface `iface`, alternate setting `alt` in a configuration descriptor.
pub fn scan_eps(cfg: &[u8], iface: u8, alt: u8) -> Vec<EpDesc> {
    let mut out = Vec::new();
    let (mut i, mut inside) = (0usize, false);
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() { break; }
        let d = &cfg[i..i + len];
        match d[1] {
            0x04 if len >= 9 => inside = d[2] == iface && d[3] == alt,
            0x05 if inside && len >= 7 => out.push(EpDesc {
                addr: d[2], attr: d[3], mps: u16::from_le_bytes([d[4], d[5]]), interval: d[6], burst: 0,
            }),
            0x30 if inside && len >= 3 => { if let Some(e) = out.last_mut() { e.burst = d[2]; } }
            _ => {}
        }
        i += len;
    }
    out
}

/// Configure the bulk and interrupt endpoints of `iface` / `alt` that are not configured yet, then send
/// SET_INTERFACE when `set_alt` (or `alt` != 0). Task context.
pub fn config_eps(f: &UsbFunction, iface: u8, alt: u8, set_alt: bool) -> Result<(), &'static str> {
    let hc = &f.hc;
    let eps: Vec<EpDesc> = scan_eps(&f.cfg, iface, alt).into_iter().filter(|e| matches!(e.attr & 3, 2 | 3)).collect();
    let dma32 = hc.lock().dma32;
    let mut mask = 0u32;
    {
        let mut x = hc.lock();
        let s = x.slot_mut(f.slot).ok_or("slot vanished")?;
        for e in &eps {
            let dci = dci_of(e.addr);
            if s.eps.get(dci).map_or(true, |x| x.is_some()) { continue; }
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
            s.eps[dci] = Some(ep);
            mask |= 1 << dci;
        }
    }
    if mask != 0 {
        let in_phys = hc.lock().build_configure_input(f.slot, 0, mask).ok_or("slot vanished")?;
        let (cc, _) = run_cmd(hc, Trb::new(TRB_CONFIGURE_EP, in_phys, 0, (f.slot as u32) << 24))
            .map_err(|_| "Configure Endpoint timed out")?;
        if cc != CC_SUCCESS { return Err("Configure Endpoint failed"); }
    }
    if set_alt || alt != 0 {
        control(hc, f.slot, 0x01, 11, alt as u16, iface as u16, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
            .map_err(|_| "SET_INTERFACE failed")?;
    }
    Ok(())
}

/// Whether endpoint `ep` has a transfer ring.
pub fn configured(f: &UsbFunction, ep: u8) -> bool {
    f.hc.lock().ep_mut(f.slot, dci_of(ep)).is_some()
}

/// One synchronous transfer (IN when bit 7 of `ep` is set). Ok(bytes). A short packet ends it.
pub fn xfer(f: &UsbFunction, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbErr> {
    let dci = dci_of(ep);
    if ep & 0x80 != 0 { bulk(&f.hc, f.slot, dci, None, Some(buf), timeout_ms) }
    else { bulk(&f.hc, f.slot, dci, Some(&*buf), None, timeout_ms) }
}

/// Reset the endpoint on the host side and CLEAR_FEATURE(ENDPOINT_HALT) on the device.
pub fn clear_halt(f: &UsbFunction, ep: u8) -> Result<(), UsbErr> {
    reset_ep_toggle(&f.hc, f.slot, dci_of(ep))?;
    control(&f.hc, f.slot, 0x02, 1, 0, ep as u16, CtrlData::None, CLASS_CTRL_TIMEOUT_MS)?;
    Ok(())
}
