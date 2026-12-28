//! Port reset of a device that stays in place (Linux's `usb_reset_device`): the slot, its serial and the device number stay,
//! the controller's state of the device and the device itself start afresh.

use super::isoch::UsbFunction;
use super::*;

/// Where a device sits: root port, route string, and the hub with its port when it is not on the root port.
pub struct Place { pub port: u8, pub route: u32, pub hub: Option<(HubPorts, u8)> }

/// Hot reset of a root port that is in use. Unlike [`reset_port`] a USB3 port is reset too when its link is up.
fn reset_live_port(regs: &Regs, port: u8, rev: u8) -> Result<u8, &'static str> {
    let sc = regs.portsc(port);
    let ss = rev == 3 || (rev == 0 && ((sc >> PORTSC_SPEED_SHIFT) & 0xF) as u8 >= SPEED_SS);
    if ss && sc & PORTSC_CCS != 0 {
        // The latch of an earlier reset must not end the wait.
        regs.set_portsc(port, (sc & PORTSC_PRESERVE) | (sc & (PORTSC_PRC | PORTSC_WRC)));
        regs.set_portsc(port, (sc & PORTSC_PRESERVE) | PORTSC_PR);
        if !wait_until(500, || {
            let s = regs.portsc(port);
            s & PORTSC_PRC != 0 && s & PORTSC_PR == 0
        }) {
            return Err("USB3 port reset timed out");
        }
        // `reset_port` waits for the link, and does a warm reset when it does not come up.
    }
    reset_port(regs, port, rev)
}

/// Reset the device of `f` at `at` and select its configuration again. `dd` is the device descriptor it was enumerated with.
/// Afterwards only endpoint 0 exists: the caller configures the endpoints it wants. The caller has ended all transfers and
/// keeps others away, endpoint 0 included, and keeps the hot-plug scan off the root port. After an error the state of the
/// device is unknown: it has to be enumerated again. Task context.
pub(crate) fn reset_device(f: &UsbFunction, at: &Place, dd: &[u8]) -> Result<(), &'static str> {
    let (hc, slot, serial) = (&*f.hc, f.slot, f.serial);
    f.check()?;
    let ctx = InputCtx::claim(hc, slot, serial)?;
    let (regs, rev, csz, tt, mask) = {
        let x = hc.lock();
        let s = x.slot(slot).filter(|s| s.serial == serial).ok_or("slot vanished")?;
        s.out_ctx.sync_for_cpu();
        // DW2 without the interrupter target: hub slot, hub port and think time of the transaction translator.
        let tt = Ctx::output(&s.out_ctx, x.csz).slot(2) & 0x3_FFFF;
        let mask = (1..32usize).filter(|&d| s.eps.get(d).is_some_and(|e| e.is_some())).fold(0u32, |m, d| m | 1 << d);
        (x.regs, x.port_rev[at.port as usize - 1], x.csz, tt, mask)
    };
    for dci in (1..32usize).filter(|d| mask & (1 << d) != 0) {
        // Any completion code will do: an endpoint that does not run cannot be stopped.
        run_cmd_on(hc, slot, serial, ep_cmd(TRB_STOP_EP, slot, dci)).map_err(|_| "Stop Endpoint timed out")?;
    }

    let speed = match &at.hub {
        None => reset_live_port(&regs, at.port, rev)?,
        Some((hub, p)) => reset_hub_port(&f.hc, hub, *p)?,
    };
    if speed != f.speed { return Err("speed changed"); }

    match run_cmd_on(hc, slot, serial, Trb::new(TRB_RESET_DEVICE, 0, 0, (slot as u32) << 24)) {
        Ok((CC_SUCCESS, _)) => {}
        Ok(_) => return Err("Reset Device failed"),
        Err(_) => return Err("Reset Device timed out"),
    }
    // The controller has let go of every endpoint but 0. Freed without the lock.
    let old = take_eps(&mut hc.lock(), slot, serial, !0b11);
    drop(old);

    let in_phys = {
        let mut x = hc.lock();
        let s = x.slot_mut(slot).filter(|s| s.serial == serial).ok_or("slot vanished")?;
        let ep0 = s.eps[1].as_mut().ok_or("no EP0")?;
        ep0.ring.reset();
        ep0.events.clear();
        let (mps, deq) = (ep0.mps, ep0.ring.dequeue_ptr());
        let inp = Ctx::input(&s.in_ctx, csz);
        inp.clear();
        inp.set_add(0b11);
        inp.set_slot(0, slot_dw0(at.route, speed, 1));
        inp.set_slot(1, slot_dw1(at.port));
        inp.set_slot(2, tt);
        inp.write_ep(1, EP_TYPE_CTRL, mps, 0, 0, 8, 0, deq);
        s.in_ctx.sync_for_device();
        s.in_ctx.phys()
    };
    match run_cmd_on(hc, slot, serial, Trb::new(TRB_ADDRESS_DEVICE, in_phys, 0, (slot as u32) << 24)) {
        Ok((CC_SUCCESS, _)) => {}
        Ok(_) => return Err("Address Device failed"),
        Err(_) => return Err("Address Device timed out"),
    }
    drop(ctx);
    sleep_ms(2);

    let mut now = [0u8; 18];
    let n = control_on(hc, slot, serial, 0x80, 6, 0x0100, 0, CtrlData::In(&mut now), ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "GET_DESCRIPTOR(device) failed")?;
    if n < 18 || Some(&now[..]) != dd.get(..18) { return Err("device descriptor changed"); }
    let mut hdr = [0u8; 9];
    control_on(hc, slot, serial, 0x80, 6, 0x0200, 0, CtrlData::In(&mut hdr), ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "GET_DESCRIPTOR(config, 9) failed")?;
    let sent = read_config(hc, slot, serial, u16::from_le_bytes([hdr[2], hdr[3]]) as usize)?;
    if crate::cfgdesc::clean(&sent, desc_speed(speed)).as_ref() != Some(&f.cfg) { return Err("configuration descriptor changed"); }
    control_on(hc, slot, serial, 0x00, 9, f.config_value as u16, 0, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "SET_CONFIGURATION failed")?;
    Ok(())
}

/// Every further transfer of the device of `f` fails.
pub(crate) fn mark_gone(f: &UsbFunction) {
    if let Some(s) = f.hc.lock().slot_mut(f.slot).filter(|s| s.serial == f.serial) { s.gone = true; }
}
