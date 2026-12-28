//! kapi exports: USB class drivers and function handles
use super::*;

// ── USB function and isochronous handle tables ──
//
// A module never sees an xhci type. A claimed interface is a `u64` handle into FUNCS; an open
// isochronous endpoint is a `u64` handle into PIPES. Handles count up and are never reused, so a
// stale one fails with -19 instead of hitting somebody else's function. The table locks are never held
// across a call into xhci or into a module; each pipe has a lock of its own for that.

use usb::xhci::isoch::{IsochPipe, Poll as IsoPoll, StreamFormat, UsbFunction};

/// (handle, owning driver's registration pointer, function)
pub(super) static FUNCS: spin::Mutex<alloc::vec::Vec<(u64, usize, Arc<UsbFunction>)>> = spin::Mutex::new(alloc::vec::Vec::new());
/// A pipe the timer tick polls. The device can leave while the tick, or a thread of the module, is
/// inside the pipe: whoever closes it takes it out under its lock, and frees the rest only when
/// nobody holds a reference any more, so nothing is freed in the tick.
pub(super) type TickPipe<T> = Arc<spin::Mutex<Option<T>>>;
/// (pipe handle, function handle, pipe).
pub(super) static PIPES: spin::Mutex<alloc::vec::Vec<(u64, u64, TickPipe<IsochPipe>)>> = spin::Mutex::new(alloc::vec::Vec::new());
/// Open interrupt-IN pipes: (pipe handle, function handle, pipe).
pub(super) static INTRS: spin::Mutex<alloc::vec::Vec<(u64, u64, TickPipe<IntrEntry>)>> = spin::Mutex::new(alloc::vec::Vec::new());

enum Find<T> { Busy, Gone, Pipe(TickPipe<T>) }

/// Look a pipe up without waiting. A busy table is not a closed pipe.
fn find<T>(t: &spin::Mutex<alloc::vec::Vec<(u64, u64, TickPipe<T>)>>, ph: u64) -> Find<T> {
    let Some(g) = t.try_lock() else { return Find::Busy };
    g.iter().find(|e| e.0 == ph).map_or(Find::Gone, |e| Find::Pipe(e.2.clone()))
}

/// Take the pipes that match out of a table. Task context.
fn take_pipes<T>(t: &spin::Mutex<alloc::vec::Vec<(u64, u64, TickPipe<T>)>>, is: impl Fn(&(u64, u64, TickPipe<T>)) -> bool)
                 -> alloc::vec::Vec<T> {
    let mut out = alloc::vec::Vec::new();
    {
        let mut g = t.lock();
        let mut i = 0;
        while i < g.len() { if is(&g[i]) { out.push(g.swap_remove(i).2); } else { i += 1; } }
    }
    out.into_iter().filter_map(|a| {
        let p = a.lock().take();
        // Whoever still has a reference is in a short call that never sleeps. A thread that died there
        // keeps its reference for good: the wait ends, only the empty shell stays.
        let end = sched::monotonic_ns() + 1_000_000_000;
        while Arc::strong_count(&a) > 1 && sched::monotonic_ns() < end { usb::platform::relax(); }
        p
    }).collect()
}
pub(super) static NEXT_HANDLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// Number of USB functions held by module class drivers (ktest).
pub fn usb_claimed() -> usize { FUNCS.lock().len() }
/// Number of open isochronous pipes held by modules (ktest).
pub fn usb_pipes() -> usize { PIPES.lock().len() }

/// Pipes and transports modules hold, and claimed functions, for /proc/kobjcount: back to the old counts after an unplug.
pub fn usb_counts(w: &mut dyn core::fmt::Write) {
    let _ = write!(w, "usb_func {}\nusb_isoch {}\nusb_intr {}\nusb_bulk {}\nusb_bt {}\n", usb_claimed(), usb_pipes(),
        INTRS.lock().len(), BULKS.lock().len(), super::hci::bt_pipes());
}

pub(super) fn func(h: u64) -> Option<Arc<UsbFunction>> { FUNCS.lock().iter().find(|e| e.0 == h).map(|e| e.2.clone()) }

pub(super) fn usb_errno(e: usb::UsbErr) -> i32 {
    match e {
        usb::UsbErr::Stall => -32,
        usb::UsbErr::Timeout => -110,
        usb::UsbErr::Babble => -75,
        usb::UsbErr::Disconnected => -19,
        usb::UsbErr::Other(_) => -5,
    }
}

/// Forget function `h` and close the pipes still open on it.
pub(super) fn drop_func(h: u64) {
    FUNCS.lock().retain(|e| e.0 != h);
    for p in take_pipes(&PIPES, |e| e.1 == h) { p.close(); }
    // Interrupt and bulk pipes die with the device (the slot is disabled by the hot-plug scan).
    drop(take_pipes(&INTRS, |e| e.1 == h));
    let bulk: alloc::vec::Vec<_> = { let mut g = BULKS.lock(); let (b, k) = g.drain(..).partition(|e| e.1 == h); *g = k; b };
    drop(bulk);
    super::hci::drop_bt(h);
}

/// USB control transfer on the claimed function. The direction is bit 7 of `setup.request_type`;
/// `buf` must hold `setup.length` bytes. Returns the bytes transferred (IN) / 0 (OUT), or -errno.
/// Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_ctrl(handle: u64, setup: *const kmod_abi::KUsbSetup, buf: *mut u8, len: usize,
                                timeout_ms: u32) -> i32 {
    if setup.is_null() { return -22; }
    let s = unsafe { *setup };
    let n = s.length as usize;
    if n > len || (n != 0 && buf.is_null()) { return -22; }
    let Some(f) = func(handle) else { return -19 };
    let to = if timeout_ms == 0 { 5000 } else { timeout_ms };
    let (rt, rq, v, i) = (s.request_type, s.request, s.value, s.index);
    if rt & 0x80 != 0 {
        let b: &mut [u8] = if n == 0 { &mut [] } else { unsafe { core::slice::from_raw_parts_mut(buf, n) } };
        match f.control_in_t(rt, rq, v, i, b, to) { Ok(k) => k as i32, Err(e) => usb_errno(e) }
    } else {
        let b: &[u8] = if n == 0 { &[] } else { unsafe { core::slice::from_raw_parts(buf, n) } };
        match f.control_out_t(rt, rq, v, i, b, to) { Ok(()) => 0, Err(e) => usb_errno(e) }
    }
}

/// SET_INTERFACE on a claimed function. 0 or -errno. Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_set_alt(handle: u64, iface: u8, alt: u8) -> i32 {
    let Some(f) = func(handle) else { return -19 };
    match f.set_interface(iface, alt) { Ok(()) => 0, Err(e) => usb_errno(e) }
}

/// Copy the function's configuration descriptor into `buf` (up to `len` bytes). Returns the full
/// descriptor length (call with `len` 0 to size it), or -errno.
#[no_mangle]
pub extern "C" fn kapi_usb_cfg(handle: u64, buf: *mut u8, len: usize) -> i32 {
    let Some(f) = func(handle) else { return -19 };
    let k = f.cfg.len().min(len);
    if k != 0 {
        if buf.is_null() { return -22; }
        unsafe { core::ptr::copy_nonoverlapping(f.cfg.as_ptr(), buf, k); }
    }
    f.cfg.len() as i32
}

/// Open the isochronous endpoint `ep_addr` of alternate setting `alt` of interface `iface` (it must
/// be in the configuration descriptor): bandwidth is configured and SET_INTERFACE is issued. `framed`
/// keeps one FIFO record per service interval (read back with `kapi_usb_isoch_reap`). Returns the pipe
/// handle (> 0) or -errno. Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_isoch_open(handle: u64, iface: u8, alt: u8, ep_addr: u8, fifo_bytes: usize,
                                      ntds: usize, framed: bool) -> i64 {
    let Some(f) = func(handle) else { return -19 };
    let Some(d) = usb::isocdesc::scan_isoch(&f.cfg).into_iter()
        .find(|d| d.iface == iface && d.alt == alt && d.ep_addr == ep_addr) else { return -22 };
    match IsochPipe::open_ex(&f, &d, StreamFormat { rate: 0, frame_bytes: 0 }, fifo_bytes, ntds, framed) {
        Ok(p) => {
            let ph = NEXT_HANDLE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            PIPES.lock().push((ph, handle, Arc::new(spin::Mutex::new(Some(p)))));
            // The device may have left meanwhile, and `drop_func` with it: then nobody would close this.
            if func(handle).is_none() { for p in take_pipes(&PIPES, |e| e.0 == ph) { p.close(); } return -19; }
            ph as i64
        }
        Err(_) => -5,
    }
}

/// Retire completed transfers and keep the endpoint's ring full (IRQ-safe: never blocks).
/// 0 ok, 1 controller busy (try next tick), 2 device gone or pipe closed.
#[no_mangle]
pub extern "C" fn kapi_usb_isoch_submit(pipe: u64) -> i32 {
    let p = match find(&PIPES, pipe) { Find::Busy => return 1, Find::Gone => return 2, Find::Pipe(p) => p };
    let Some(mut g) = p.try_lock() else { return 1 };
    let Some(iso) = g.as_mut() else { return 2 };
    match iso.poll() { IsoPoll::Ok => 0, IsoPoll::Busy => 1, IsoPoll::Gone => 2 }
}

/// Take the oldest framed packet. Returns its length (it may exceed `len`; the excess is dropped),
/// -11 when none is queued, -19 for a bad handle. Never blocks.
#[no_mangle]
pub extern "C" fn kapi_usb_isoch_reap(pipe: u64, buf: *mut u8, len: usize) -> i32 {
    let Find::Pipe(p) = find(&PIPES, pipe) else { return -11 };
    if buf.is_null() && len != 0 { return -22; }
    let out: &mut [u8] = if len == 0 { &mut [] } else { unsafe { core::slice::from_raw_parts_mut(buf, len) } };
    let Some(mut g) = p.try_lock() else { return -11 };
    match g.as_mut().and_then(|p| p.read_packet(out)) { Some(n) => n as i32, None => -11 }
}

/// Stop the endpoint, select alternate setting 0 and free the pipe. Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_isoch_close(pipe: u64) {
    for p in take_pipes(&PIPES, |e| e.0 == pipe) { p.close(); }
}

/// Remove a camera registered with `kapi_v4l2_register` (the device went away).
#[no_mangle]
pub extern "C" fn kapi_v4l2_unregister(ctx: usize) { crate::syscall::v4l2::unregister_camera(ctx); }

/// What a registered class driver's `ctx` points at.
pub(super) struct UsbCls {
    probe: KUsbProbeFn, detach: Option<KUsbDetachFn>, ctx: usize,
    gate: Option<Arc<crate::kmod::gate::Gate>>, owner: KmodId,
}

use usb::binding::{Bind, Unload};

/// The `Match` each claimed function was probed with (a reload re-offers the function), and its state.
static MATCHES: spin::Mutex<alloc::vec::Vec<(u64, usb::class::Match, Bind)>> = spin::Mutex::new(alloc::vec::Vec::new());

/// The device of `h` left. True: the caller runs the driver's detach. False: the probe still runs and
/// does it when it is done, or somebody else already does.
fn claim_detach(h: u64) -> bool {
    MATCHES.lock().iter_mut().find(|e| e.0 == h).is_some_and(|e| e.2.leave())
}

/// The probe of `h` succeeded. True: the device left meanwhile, the caller runs the detach.
fn probe_done(h: u64, connected: bool) -> bool {
    MATCHES.lock().iter_mut().find(|e| e.0 == h).is_some_and(|e| e.2.probed(connected))
}

pub(super) fn usb_probe_tramp(f: UsbFunction, m: &usb::class::Match, p: usize) -> Result<(), UsbFunction> {
    let b = unsafe { &*(p as *const UsbCls) };
    let h = NEXT_HANDLE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let f = Arc::new(f);
    // The probe talks to the device through the handle, so it must exist before the call.
    FUNCS.lock().push((h, p, f.clone()));
    // The probe may ask where the device sits (`kapi_usb_dev_info`), which reads this record.
    MATCHES.lock().push((h, *m, Bind::Probing));
    let intf = KUsbIf {
        handle: h, vid: m.vid, pid: m.pid, slot: f.slot,
        class: m.class, subclass: m.subclass, protocol: m.protocol, iface: m.iface, _pad: [0; 7],
    };
    let rc = match &b.gate {
        None => (b.probe)(&intf, b.ctx),
        Some(g) => g.call(crate::kmod::gate::Class::Upper, || (b.probe)(&intf, b.ctx)).unwrap_or(-19),
    };
    if rc == 0 {
        if probe_done(h, f.connected()) { detach_handle(b, h); }
        return Ok(());
    }
    MATCHES.lock().retain(|e| e.0 != h);
    drop_func(h);
    match Arc::try_unwrap(f) {
        Ok(f) => {
            // The next driver must find no endpoint of this one.
            usb::xhci::release_eps(&f);
            Err(f)
        }
        Err(_) => Ok(()),
    }
}

/// Handles whose device left while the owner's Upper gate was closed (a refused unload in flight):
/// the driver's `detach` has not run yet; it is replayed after the gate reopens, or by the teardown.
static PENDING_GONE: spin::Mutex<alloc::vec::Vec<u64>> = spin::Mutex::new(alloc::vec::Vec::new());

fn run_detach(b: &UsbCls, h: u64) {
    if let Some(d) = b.detach { d(h, b.ctx); }
    MATCHES.lock().retain(|e| e.0 != h);
    drop_func(h);
}

/// The device on (`hc`, `slot`) left: tell the driver, then drop its handles. With the gate closed the
/// handle is parked instead (detach must not be skipped while the handle is dropped).
pub(super) fn usb_detach_tramp(hc: &usb::xhci::Hc, slot: u8, p: usize) {
    let b = unsafe { &*(p as *const UsbCls) };
    let hs: alloc::vec::Vec<u64> = FUNCS.lock().iter()
        .filter(|e| e.1 == p && core::ptr::eq(&*e.2.hc, hc) && e.2.slot == slot).map(|e| e.0).collect();
    for h in hs { if claim_detach(h) { detach_handle(b, h); } }
}

/// Run the driver's detach for `h` and drop the handle, once (`claim_detach`, `probe_done`).
fn detach_handle(b: &UsbCls, h: u64) {
    let Some(g) = &b.gate else { return run_detach(b, h) };
    let ran = match b.detach {
        Some(d) => g.call(crate::kmod::gate::Class::Upper, || d(h, b.ctx)).is_some(),
        None => true,
    };
    if ran {
        MATCHES.lock().retain(|e| e.0 != h);
        drop_func(h);
    } else {
        let mut pg = PENDING_GONE.lock();
        if !pg.contains(&h) { pg.push(h); }
    }
}

/// An unload was refused and the Upper gate reopened: replay the detaches that arrived while it was
/// closed, and re-offer the functions whose probe was declined meanwhile.
pub fn usb_class_reopened(p: u64) {
    let p = p as usize;
    let b = unsafe { &*(p as *const UsbCls) };
    let mine: alloc::vec::Vec<u64> = {
        let funcs = FUNCS.lock();
        let mut pg = PENDING_GONE.lock();
        let m: alloc::vec::Vec<u64> = pg.iter().copied().filter(|h| funcs.iter().any(|e| e.0 == *h && e.1 == p)).collect();
        pg.retain(|h| !m.contains(h));
        m
    };
    for h in mine {
        if let (Some(d), Some(g)) = (b.detach, &b.gate) { g.call(crate::kmod::gate::Class::Upper, || d(h, b.ctx)); }
        MATCHES.lock().retain(|e| e.0 != h);
        drop_func(h);
    }
    usb::class::reoffer_owner(b.owner);
}

/// Register a USB class driver for the given USB id-table entries. Interfaces that were
/// enumerated earlier and left unclaimed are offered to it before this returns. `detach` runs when
/// a claimed device leaves the bus. 0 ok, -22 bad arguments.
#[no_mangle]
pub extern "C" fn kapi_usb_class_register(owner: KmodId, ids: *const KmodDevId, nids: usize,
                                          probe: KUsbProbeFn, detach: Option<KUsbDetachFn>, ctx: usize) -> i32 {
    if ids.is_null() || nids == 0 || nids > 64 { return -22; }
    let v: alloc::vec::Vec<usb::class::IdEntry> = unsafe { core::slice::from_raw_parts(ids, nids) }
        .iter().filter(|e| e.bus == BUS_USB)
        .map(|e| usb::class::IdEntry { vid: e.a, pid: e.b, class: e.class, mask: e.class_mask }).collect();
    if v.is_empty() { return -22; }
    // Every entry a wildcard (any vid/pid, no class bits): a catch-all driver (usbfs), tried last.
    let fallback = v.iter().all(|e| e.vid == 0xffff && e.pid == 0xffff && e.mask == 0);
    let owner = crate::kmod::gate::owner(owner);
    // Owner 0 = built into the kernel: no gate, probe and detach are called directly.
    let gate = if owner.0 == 0 { None } else { match crate::kmod::gate::get(owner) { Some(g) => Some(g), None => return -19 } };
    let p = Box::into_raw(Box::new(UsbCls { probe, detach, ctx, gate, owner })) as usize;
    if owner.0 != 0 { crate::kmod::registry::note_registration(owner, RegKind::USB_CLASS, p as u64); }
    usb::class::register(usb::class::Driver {
        owner, ids: usb::class::leak_ids(v), probe: usb_probe_tramp, detach: Some(usb_detach_tramp), ctx: p,
        fallback,
    });
    0
}


// ── interrupt-IN pipes (boot HID) ──

/// An open interrupt pipe with the reports its last poll harvested.
pub(super) struct IntrEntry { pipe: usb::xhci::intr::IntrPipe, reports: usb::xhci::intr::Reports, next: usize }

/// Open the interrupt-IN endpoint `ep` (a boot HID interface in the function's configuration):
/// the endpoint is configured and report TDs are queued. Protocol, idle and LED requests are the
/// driver's, over `kapi_usb_ctrl`. `max` is the largest report the caller reads (<= 64).
/// Returns the pipe handle (> 0) or -errno. Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_intr_open(handle: u64, ep: u8, max: usize) -> i64 {
    if max == 0 || max > usb::xhci::intr::REPORT_MAX { return -22; }
    let Some(f) = func(handle) else { return -19 };
    let Some(d) = usb::hid::parse_config(&f.cfg).boot.into_iter().find(|d| d.ep_addr == ep) else { return -22 };
    match usb::xhci::intr::open_on(&f, &d) {
        Ok(pipe) => {
            let ph = NEXT_HANDLE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let e = IntrEntry { pipe, reports: usb::xhci::intr::Reports::new(), next: 0 };
            INTRS.lock().push((ph, handle, Arc::new(spin::Mutex::new(Some(e)))));
            if func(handle).is_none() { drop(take_pipes(&INTRS, |e| e.0 == ph)); return -19; }
            ph as i64
        }
        Err(_) => -5,
    }
}

/// Take the next report (IRQ-safe: never blocks). Returns its length, -11 when none is queued,
/// -16 when the controller was busy (retry next tick), -19 when the device is gone or the handle
/// is bad. A report longer than `cap` is truncated.
#[no_mangle]
pub extern "C" fn kapi_usb_intr_poll(pipe: u64, buf: *mut u8, cap: usize) -> isize {
    if buf.is_null() && cap != 0 { return -22; }
    let p = match find(&INTRS, pipe) { Find::Busy => return -16, Find::Gone => return -19, Find::Pipe(p) => p };
    let Some(mut g) = p.try_lock() else { return -16 };
    let Some(e) = g.as_mut() else { return -19 };
    if e.next >= e.reports.n {
        e.reports.n = 0;
        e.next = 0;
        match e.pipe.poll(&mut e.reports) {
            usb::xhci::intr::Poll::Busy => return -16,
            usb::xhci::intr::Poll::Gone => return -19,
            usb::xhci::intr::Poll::Ok => {}
        }
        if e.reports.n == 0 { return -11; }
    }
    let r = e.reports.get(e.next);
    e.next += 1;
    let k = r.len().min(cap);
    if k != 0 { unsafe { core::ptr::copy_nonoverlapping(r.as_ptr(), buf, k); } }
    r.len() as isize
}

/// Send a HID output report (SET_REPORT, report id 0) to the pipe's interface without waiting
/// (IRQ-safe). 0 queued, -16 one is still in flight (retry), -95 the device cannot take it,
/// -19 bad handle.
#[no_mangle]
pub extern "C" fn kapi_usb_intr_out(pipe: u64, buf: *const u8, len: usize) -> i32 {
    if buf.is_null() || len == 0 || len > 8 { return -22; }
    let p = match find(&INTRS, pipe) { Find::Busy => return -16, Find::Gone => return -19, Find::Pipe(p) => p };
    let Some(mut g) = p.try_lock() else { return -16 };
    let Some(e) = g.as_mut() else { return -19 };
    if !e.pipe.leds_usable() { return -95; }
    if e.pipe.set_report_nowait(unsafe { core::slice::from_raw_parts(buf, len) }) { 0 } else { -16 }
}

/// Forget the pipe. The endpoint stays configured until the driver gives the function back or the device leaves.
#[no_mangle]
pub extern "C" fn kapi_usb_intr_close(pipe: u64) {
    drop(take_pipes(&INTRS, |e| e.0 == pipe));
}

// ── bulk pipes (mass storage) ──

/// A pipe only threads use: a transfer sleeps with the lock, and the last user frees it.
pub(super) type TaskPipe<T> = Arc<sched::ksync::KMutex<T>>;
/// Open bulk-only transports: (pipe, function handle, transport).
static BULKS: spin::Mutex<alloc::vec::Vec<(u64, u64, TaskPipe<usb::XhciBulk>)>> = spin::Mutex::new(alloc::vec::Vec::new());

/// Configure the bulk-only interface `iface` of the function's configuration (SET_CONFIGURATION is
/// done): both bulk endpoints get rings and the alternate setting is selected. Returns the pipe
/// handle (> 0) or -errno. Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_bulk_open(handle: u64, iface: u8) -> i64 {
    let Some(f) = func(handle) else { return -19 };
    match usb::xhci::open_bulk_on(&f, iface) {
        Ok(b) => {
            let ph = NEXT_HANDLE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            BULKS.lock().push((ph, handle, Arc::new(sched::ksync::KMutex::new(b))));
            if func(handle).is_none() { kapi_usb_bulk_close(ph); return -19; }
            ph as i64
        }
        Err(_) => -5,
    }
}

/// One transfer on an open bulk pipe. `op`: 0 bulk OUT, 1 bulk IN, 2 clear-halt IN, 3 clear-halt OUT,
/// 4 class control OUT, 5 class control IN (for 4/5 `arg` = request | value << 8 | index << 24; the
/// request goes to the pipe's interface). Returns the byte count or -errno (-32 stall, -110 timeout,
/// -19 gone). Task context (sleeps).
#[no_mangle]
pub extern "C" fn kapi_usb_bulk(pipe: u64, op: u32, arg: u64, buf: *mut u8, len: usize, timeout_ns: u64) -> isize {
    use usb::BulkTransport;
    if buf.is_null() && len != 0 { return -22; }
    let Some(p) = BULKS.lock().iter().find(|e| e.0 == pipe).map(|e| e.2.clone()) else { return -19 };
    let mut b = p.lock();
    let ms = (timeout_ns / 1_000_000).clamp(1, u32::MAX as u64) as u32;
    let (req, val, idx) = (arg as u8, (arg >> 8) as u16, (arg >> 24) as u16);
    let sl_mut = || unsafe { core::slice::from_raw_parts_mut(buf, len) };
    let r = match op {
        0 => b.bulk_out(unsafe { core::slice::from_raw_parts(buf, len) }, ms),
        1 => b.bulk_in(sl_mut(), ms),
        2 => b.clear_halt_in().map(|_| 0),
        3 => b.clear_halt_out().map(|_| 0),
        4 => b.class_control_out(req, val, idx, unsafe { core::slice::from_raw_parts(buf, len) }).map(|_| 0),
        5 => b.class_control_in(req, val, idx, sl_mut()),
        _ => return -22,
    };
    match r { Ok(n) => n as isize, Err(e) => usb_errno(e) as isize }
}

/// Forget the pipe. The endpoints stay configured until the driver gives the function back or the device leaves.
#[no_mangle]
pub extern "C" fn kapi_usb_bulk_close(pipe: u64) {
    let old = { let mut g = BULKS.lock(); g.iter().position(|e| e.0 == pipe).map(|i| g.swap_remove(i)) };
    drop(old);
}

/// The unload wants to detach `h`. None: another thread did it. Otherwise its match, and whether the device left.
fn claim_unload(h: u64) -> Option<(usb::class::Match, bool)> {
    // The module's gates are closed and drained, so another thread at work on `h` has only table entries left to change.
    let end = sched::monotonic_ns() + 2_000_000_000;
    loop {
        {
            let mut g = MATCHES.lock();
            let e = g.iter_mut().find(|e| e.0 == h)?;
            let mut pg = PENDING_GONE.lock();
            match e.2.unload(pg.contains(&h)) {
                Unload::Detach => return Some((e.1, false)),
                Unload::DetachLeft => { pg.retain(|x| *x != h); return Some((e.1, true)); }
                Unload::Wait => {}
            }
        }
        if sched::monotonic_ns() >= end {
            crate::kmod::log("[kmod] usb teardown: a detach does not end\n");
            return None;
        }
        usb::platform::relax();
    }
}

/// Unload, on the exit thread before the module's `exit()` (its gates are closed and drained, so the
/// module runs only here): stop new probes, run the driver's `detach` for every function it claimed,
/// drop the handles, and hand each function back to the unclaimed list so a reload binds it again.
pub fn usb_class_teardown(p: u64) {
    let p = p as usize;
    let b = unsafe { &*(p as *const UsbCls) };
    usb::class::unregister_owner(b.owner);
    let hs: alloc::vec::Vec<u64> = FUNCS.lock().iter().filter(|e| e.1 == p).map(|e| e.0).collect();
    for h in hs {
        let Some((m, left)) = claim_unload(h) else { drop_func(h); continue };
        if let Some(d) = b.detach { d(h, b.ctx); }
        MATCHES.lock().retain(|e| e.0 != h);
        let f = func(h);
        drop_func(h);
        if left { continue; } // nothing to hand back
        match f.map(Arc::try_unwrap) {
            Some(Ok(f)) => {
                usb::xhci::release_eps(&f);
                if !usb::class::requeue(m, f) { crate::kmod::log("[kmod] usb teardown: device already left, function dropped\n"); }
            }
            Some(Err(_)) => crate::kmod::log("[kmod] usb teardown: function still referenced, not requeued\n"),
            None => {}
        }
    }
}

// ── generic bulk / interrupt endpoints (usbfs) ──

/// Place in /sys/devices, vendor and model for a disk on the interface `handle` was probed with (`usb::disk_place`).
pub(super) fn disk_place(handle: u64) -> Option<(alloc::string::String, alloc::string::String, alloc::string::String)> {
    let slot = func(handle)?.slot;
    let m = MATCHES.lock().iter().find(|e| e.0 == handle).map(|e| e.1)?;
    usb::disk_place(m.bus, slot, m.iface)
}

/// Where the function's device sits: bus number, USB address, speed. 0 or -errno.
#[no_mangle]
pub extern "C" fn kapi_usb_dev_info(handle: u64, out: *mut kmod_abi::KUsbDevInfo) -> i32 {
    if out.is_null() { return -22; }
    let Some(f) = func(handle) else { return -19 };
    let Some(m) = MATCHES.lock().iter().find(|e| e.0 == handle).map(|e| e.1) else { return -19 };
    let devnum = usb::device_address(m.bus, f.slot).unwrap_or(0);
    unsafe { *out = kmod_abi::KUsbDevInfo { bus: m.bus, devnum, speed: f.speed, slot: f.slot, config_value: f.config_value, _pad: [0; 3] }; }
    0
}

/// Configure the bulk and interrupt endpoints of `iface` alternate setting `alt` (and send SET_INTERFACE
/// when `set_alt` or `alt` != 0). 0 or -errno. Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_ep_config(handle: u64, iface: u8, alt: u8, set_alt: bool) -> i32 {
    let Some(f) = func(handle) else { return -19 };
    if !f.connected() { return -19; }
    match usb::xhci::ep::config_eps(&f, iface, alt, set_alt) { Ok(()) => 0, Err(_) => -5 }
}

/// One synchronous bulk or interrupt transfer on a configured endpoint `ep` (direction = bit 7). Returns the
/// byte count or -errno (-32 stall, -110 timeout, -75 babble, -19 gone, -2 endpoint not configured).
/// The caller serialises transfers on one endpoint. The kill of the calling process ends it as a timeout
/// does. Task context (sleeps).
#[no_mangle]
pub extern "C" fn kapi_usb_xfer(handle: u64, ep: u8, buf: *mut u8, len: usize, timeout_ms: u32) -> isize {
    if buf.is_null() && len != 0 { return -22; }
    let Some(f) = func(handle) else { return -19 };
    if !usb::xhci::ep::configured(&f, ep) { return if f.connected() { -2 } else { -19 }; }
    let b: &mut [u8] = if len == 0 { &mut [] } else { unsafe { core::slice::from_raw_parts_mut(buf, len) } };
    match usb::xhci::ep::xfer(&f, ep, b, timeout_ms.max(1), &sched::signal::ending_signal_pending) { Ok(n) => n as isize, Err(e) => usb_errno(e) as isize }
}

/// Reset the host-side endpoint state and CLEAR_FEATURE(ENDPOINT_HALT). 0 or -errno.
#[no_mangle]
pub extern "C" fn kapi_usb_ep_clear_halt(handle: u64, ep: u8) -> i32 {
    let Some(f) = func(handle) else { return -19 };
    match usb::xhci::ep::clear_halt(&f, ep) { Ok(()) => 0, Err(e) => usb_errno(e) }
}

/// Reset the device of `handle` in place (`usb::reset_function`): the handle stays valid, the device is configured again,
/// and of its endpoints only 0 is left until `kapi_usb_ep_config`. The caller has ended its transfers. 0 or -errno:
/// -16 another driver uses the device or its port is busy, nothing was done; -19 the device left or changed, its
/// detach follows. Task context.
#[no_mangle]
pub extern "C" fn kapi_usb_reset(handle: u64) -> i32 {
    let (f, shared) = {
        let v = FUNCS.lock();
        let Some(e) = v.iter().find(|e| e.0 == handle) else { return -19 };
        (e.2.clone(), v.iter().any(|o| o.1 != e.1 && Arc::ptr_eq(&o.2.hc, &e.2.hc) && o.2.slot == e.2.slot))
    };
    if shared { return -16; }
    match usb::reset_function(&f) { Ok(()) => 0, Err(usb::ResetErr::Busy) => -16, Err(usb::ResetErr::Gone) => -19 }
}
