//! Modules on the root file system (`CONFIG_MODULES_ON_ROOT`): the initrd carries only the modules of the start, and its
//! `modules.root` names those that lie in `/lib/modules/<build-id>/` on the root alone. The buses are enumerated before
//! that file system is there, so a device whose module is one of those has no driver then. When init has the root in
//! place ([`start`]) modprobe is asked for every such device, in this order:
//!
//! 1. display: PCI display controllers;
//! 2. input: PCI input devices, USB devices with a HID interface;
//! 3. the other PCI functions, in the order of the scan;
//! 4. platform devices (device tree, ACPI and board announcements) that nobody claimed, in the order they were announced;
//! 5. the other USB devices that were kept, in the order they were found.
//!
//! Each stage is one `modprobe -q -a` for all its devices (more only when they do not fit one), so a device that has no
//! module costs nothing and drivers load in the order of the scan. modprobe loads one module after the other: when it has
//! not ended after the time of a request (30 s), one driver holds up all that come after it, so every device of the stage
//! is asked for again with a request of its own, and the next stage begins. Display and input are asked for at the same
//! time: a slow display driver takes nothing from the keyboard. Init waits for both, with one limit, so the login screen
//! finds them.
//! docs/kernel/modules.md, "Modules on the root file system".

use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use kmod_abi::helper::{self as abi, Join, Stage, UsbKind};
use super::autoload::{self, log, USB_ASKED};
use super::helper::{self, Answer, Request};

/// So long init waits for display and input (the time one request gets).
const EARLY_NS: u64 = 30_000_000_000;

/// 0: not looked yet, 1: no, 2: yes.
static ROOT_MODULES: AtomicU8 = AtomicU8::new(0);

/// The initrd says that modules lie on the root file system alone.
pub fn root_modules() -> bool {
    match ROOT_MODULES.load(Ordering::Acquire) {
        0 => {
            // Asked before the kernel knows its initrd: no, and look again next time.
            if crate::BOOT_INFO_PTR.load(Ordering::SeqCst) == 0 { return false; }
            let yes = autoload::initrd_file("modules.root").map_or(false, |b| b.iter().any(|c| !c.is_ascii_whitespace()));
            ROOT_MODULES.store(if yes { 2 } else { 1 }, Ordering::Release);
            yes
        }
        v => v == 2,
    }
}

/// Devices are kept for modprobe, and asked for once the root is there.
fn active() -> bool { root_modules() && helper::wanted() }

/// USB devices that wait for the root file system, in the order they were found. None: they have been asked for; a device
/// that comes now is asked for at once.
static USB_WAITING: spin::Mutex<Option<Vec<Arc<UsbKind>>>> = spin::Mutex::new(Some(Vec::new()));

pub enum Defer {
    /// The device is kept; its ticket is reported when modprobe has been asked.
    Kept,
    /// Nothing waits for the root file system here, or the device cannot be noted.
    No,
    /// The root file system is there by now.
    Late,
}

/// A USB device that was found before the root file system has an interface without a driver.
/// Lock order: USB_WAITING, then USB_ASKED.
pub fn usb_defer(vid: u16, pid: u16, ifs: &[(u8, u8, u8)], ticket: u32) -> Defer {
    if !active() { return Defer::No; }
    let Some(kind) = UsbKind::new(vid, pid, ifs).map(Arc::new) else { return Defer::No };
    let mut w = USB_WAITING.lock();
    let Some(list) = w.as_mut() else { return Defer::Late };
    if list.try_reserve(1).is_err() { return Defer::No; }
    let joined = USB_ASKED.lock().join(&kind, ticket);
    match joined {
        Join::New => {
            log(&alloc::format!("[kmod] usb {:04x}:{:04x}: kept until the root file system is there\n", vid, pid));
            list.push(kind);
            Defer::Kept
        }
        Join::Joined => Defer::Kept,
        Join::Over | Join::NoMemory => Defer::No,
    }
}

static EARLY_DONE: AtomicBool = AtomicBool::new(false);
static EARLY: sched::ksync::KWaitQueue = sched::ksync::KWaitQueue::new();

fn early_done() {
    EARLY_DONE.store(true, Ordering::Release);
    EARLY.wake_all();
}

/// Init has the root file system in place and modprobe answers. Runs once, in init's `pivot_root`; returns when display
/// and input have been asked for, or after [`EARLY_NS`].
pub fn start() {
    if !root_modules() { return; }
    if super::disabled() {
        log("[kmod] coldplug: modules are turned off, no device is asked for\n");
        return;
    }
    let t0 = sched::monotonic_ns();
    if sched::kthread::spawn("kmod-coldplug", run).is_none() {
        log("[kmod] coldplug: no thread, the devices are asked for before init goes on\n");
        run();
    }
    EARLY.wait_event_killable_deadline(|| EARLY_DONE.load(Ordering::Acquire), sched::ksync::deadline_after(EARLY_NS));
    let ms = (sched::monotonic_ns() - t0) / 1_000_000;
    if EARLY_DONE.load(Ordering::Acquire) {
        log(&alloc::format!("[kmod] coldplug: display and input asked for after {} ms, init goes on\n", ms));
    } else {
        log(&alloc::format!("[kmod] coldplug: display and input not ready after {} ms, init goes on without them\n", ms));
    }
}

/// At most so many requests that did not end are left behind before asking for single devices stops.
const EACH_MAX: usize = 8;
/// So long a stage waits for a place among those.
const EACH_NS: u64 = 30_000_000_000;

/// Requests for one device that had not ended when their stage was over.
struct Pending {
    reqs: Vec<Request>,
    /// The USB device that is kept for them, until `limit`.
    kind: Option<Arc<UsbKind>>,
    limit: u64,
    /// `limit` has passed: any driver may have the device.
    over: bool,
}
type Late = Vec<Pending>;

/// A stage that has been asked for.
struct Asked { what: &'static str, names: Vec<String>, kinds: Vec<Arc<UsbKind>>, reqs: Vec<Request>, t0: u64, limit: u64 }

fn run() {
    let t0 = sched::monotonic_ns();
    let pci = pci_devices();
    let usb = USB_WAITING.lock().take().unwrap_or_default();
    let (usb_input, usb_rest): (Vec<_>, Vec<_>) = usb.into_iter().partition(|k| abi::usb_stage(&k.ifs) == Stage::Input);
    let of_stage = |s: Stage| pci.iter().filter(|d| d.0 == s).map(|d| d.1.clone()).collect::<Vec<String>>();
    let mut late: Late = Vec::new();

    let display = ask("display", of_stage(Stage::Display), Vec::new());
    let mut input = of_stage(Stage::Input);
    usb_names(&usb_input, &mut input);
    let input = ask("input", input, usb_input);
    let display = settle(display);
    let input = settle(input);
    // Before the devices of a request that did not end are asked for again: init does not wait for that.
    early_done();
    for s in [display, input].into_iter().flatten() { ask_each(s, &mut late); }

    let whole = |s: Asked, late: &mut Late| { if let Some(s) = settle(s) { ask_each(s, late); } reap(late); };
    whole(ask("pci", of_stage(Stage::Rest), Vec::new()), &mut late);
    let plat: Vec<String> = drivers::platform::unclaimed().iter().map(|c| abi::of_alias(c)).collect();
    whole(ask("platform", plat, Vec::new()), &mut late);
    let mut rest = Vec::new();
    usb_names(&usb_rest, &mut rest);
    whole(ask("usb", rest, usb_rest), &mut late);
    log(&alloc::format!("[kmod] coldplug: done after {} ms\n", (sched::monotonic_ns() - t0) / 1_000_000));

    // What still runs: its USB device stays kept for it as long as that of a device that is plugged in. Nothing waits for
    // the others: those helpers end by themselves.
    late.retain(|p| p.kind.is_some());
    loop {
        reap(&mut late);
        if late.is_empty() { return; }
        // After the limit only the record of the request is left to be taken back.
        sched::kthread::sleep_ns(if late.iter().all(|p| p.over) { 5_000_000_000 } else { 200_000_000 });
    }
}

/// Start the requests of a stage.
fn ask(what: &'static str, mut names: Vec<String>, kinds: Vec<Arc<UsbKind>>) -> Asked {
    dedup(&mut names);
    let (t0, limit) = (sched::monotonic_ns(), sched::ksync::deadline_after(autoload::USB_LIMIT_NS));
    let reqs = if names.is_empty() { Vec::new() } else {
        log(&alloc::format!("[kmod] coldplug {}: modprobe is asked for {} devices\n", what, names.len()));
        helper::several(&alloc::format!("coldplug {what}"), &names)
    };
    Asked { what, names, kinds, reqs, t0, limit }
}

/// Wait once for the requests of a stage, and give its USB devices free when all have ended. Some: one has not.
fn settle(mut s: Asked) -> Option<Asked> {
    if s.names.is_empty() { usb_end(&s.kinds); return None; }
    // The requests of a stage start together, so their limits end together: one wait.
    let mut direct = false;
    let mut slow = Vec::new();
    for r in core::mem::take(&mut s.reqs) {
        match r.answer_soon() {
            Ok(Answer::Direct) => direct = true,
            Ok(Answer::Asked(_)) => {}
            Err(r) => slow.push(r),
        }
    }
    if direct {
        // No modprobe program: what the kernel can load by itself is in the initrd.
        for k in &s.kinds { for &i in &k.ifs { let _ = autoload::usb_direct(k.vid, k.pid, i); } } // bounded: interfaces of the kept devices
    }
    let ms = (sched::monotonic_ns() - s.t0) / 1_000_000;
    if slow.is_empty() {
        log(&alloc::format!("[kmod] coldplug {}: done after {} ms\n", s.what, ms));
        usb_end(&s.kinds);
        return None;
    }
    log(&alloc::format!("[kmod] coldplug {}: modprobe has not ended after {} ms, each device is asked for by itself\n", s.what, ms));
    Some(s)
}

/// The request of stage `s` hangs in one of its modules: ask for each device with a request of its own. A device whose
/// module is there is answered at once; the one that hangs again keeps only its own request.
fn ask_each(s: Asked, late: &mut Late) {
    let mut usb = Vec::new();
    usb_names(&s.kinds, &mut usb);
    let pci = s.names.iter().filter(|n| !usb.contains(n)).map(|n| (alloc::vec![n.clone()], None));
    let kinds = s.kinds.iter().map(|k| {
        let mut n = Vec::new();
        usb_names(core::slice::from_ref(k), &mut n);
        (n, Some(k.clone()))
    });
    let end = sched::ksync::deadline_after(EACH_NS);
    let mut left = 0;
    for (names, kind) in pci.chain(kinds) {
        // bounded: `end` is one limit for the whole stage
        while running(late) >= EACH_MAX && sched::monotonic_ns() < end { sched::kthread::sleep_ns(20_000_000); }
        if running(late) >= EACH_MAX || late.try_reserve(1).is_err() {
            left += 1;
            if let Some(k) = kind { usb_end(&[k]); }
            continue;
        }
        let reqs = helper::several(&alloc::format!("coldplug {}: {}", s.what, names[0]), &names);
        late.push(Pending { reqs, kind, limit: s.limit, over: false });
    }
    if left > 0 {
        log(&alloc::format!("[kmod] coldplug {}: {} devices were not asked for again, {} requests hang\n", s.what, left, EACH_MAX));
    }
}

/// The requests that still run, after [`reap`].
fn running(late: &mut Late) -> usize { reap(late); late.len() }

/// Take out the requests that have ended and give their USB devices to the drivers that are there now; a device that has
/// waited until its limit is open to any driver.
fn reap(late: &mut Late) {
    late.retain_mut(|p| {
        let reqs = core::mem::take(&mut p.reqs);
        p.reqs.extend(reqs.into_iter().filter_map(|r| r.answer_by(0).err()));
        let Some(k) = &p.kind else { return !p.reqs.is_empty() };
        if p.reqs.is_empty() { usb_end(core::slice::from_ref(k)); return false; }
        if !p.over && sched::monotonic_ns() >= p.limit {
            p.over = true;
            let t = USB_ASKED.lock().over(k);
            if let Some(t) = t {
                log(&alloc::format!("[kmod] usb {:04x}:{:04x}: modprobe takes too long, any driver may have the device now\n", k.vid, k.pid));
                autoload::usb_report(t);
            }
        }
        true
    });
}

/// The requests for these devices are over: their functions go to the drivers that are there now.
fn usb_end(kinds: &[Arc<UsbKind>]) {
    for k in kinds {
        let t = USB_ASKED.lock().end(k);
        autoload::usb_report(t);
    }
}

fn usb_names(kinds: &[Arc<UsbKind>], out: &mut Vec<String>) {
    for k in kinds { for &(c, s, p) in &k.ifs { out.push(abi::usb_alias(k.vid, k.pid, c, s, p)); } } // bounded: interfaces of the kept devices
}

/// Drop repeated names and keep the order (several functions of one kind).
fn dedup(names: &mut Vec<String>) {
    let mut seen: alloc::collections::BTreeSet<String> = alloc::collections::BTreeSet::new();
    names.retain(|n| seen.insert(n.clone()));
}

/// Every PCI function with its stage, in the order of the scan. The kernel keeps no record of which built-in driver has
/// which function, so all are asked for: modprobe finds no module for a function that has a built-in driver, and a
/// module that is loaded is not loaded again.
fn pci_devices() -> Vec<(Stage, String)> {
    drivers::pci::scan().iter().map(|d| {
        let class = (d.class as u32) << 16 | (d.subclass as u32) << 8 | d.prog_if as u32;
        let f = d.function();
        // Only a plain function (header type 0) has subsystem ids at 0x2c.
        let (sv, sd) = if f.read8(0x0e) & 0x7f == 0 { (f.read16(0x2c), f.read16(0x2e)) } else { (0, 0) };
        (abi::pci_stage(class), abi::pci_alias(d.vendor_id, d.device_id, sv, sd, class))
    }).collect()
}
