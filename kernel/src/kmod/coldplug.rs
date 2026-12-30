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
//! Each stage is one `modprobe -q -a` for all its devices (more only when they do not fit one), and one wait: a device
//! that has no module costs nothing, and a stage whose modprobe does not end holds the next one up once, not once for each
//! device. Init waits for stages 1 and 2 with one limit of its own, so the login screen finds display and keyboard.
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

/// Requests that had not ended when their stage was over, the USB devices that are kept for them, and until when.
type Late = Vec<(Vec<Request>, Vec<Arc<UsbKind>>, u64)>;

fn run() {
    let t0 = sched::monotonic_ns();
    let pci = pci_devices();
    let usb = USB_WAITING.lock().take().unwrap_or_default();
    let (usb_input, usb_rest): (Vec<_>, Vec<_>) = usb.into_iter().partition(|k| abi::usb_stage(&k.ifs) == Stage::Input);
    let of_stage = |s: Stage| pci.iter().filter(|d| d.0 == s).map(|d| d.1.clone()).collect::<Vec<String>>();
    let mut late: Late = Vec::new();

    stage("display", of_stage(Stage::Display), Vec::new(), &mut late);
    let mut input = of_stage(Stage::Input);
    usb_names(&usb_input, &mut input);
    stage("input", input, usb_input, &mut late);
    early_done();
    stage("pci", of_stage(Stage::Rest), Vec::new(), &mut late);
    let plat: Vec<String> = drivers::platform::unclaimed().iter().map(|c| abi::of_alias(c)).collect();
    stage("platform", plat, Vec::new(), &mut late);
    let mut rest = Vec::new();
    usb_names(&usb_rest, &mut rest);
    stage("usb", rest, usb_rest, &mut late);
    log(&alloc::format!("[kmod] coldplug: done after {} ms\n", (sched::monotonic_ns() - t0) / 1_000_000));

    // What still runs: its USB devices stay kept for it as long as those of a device that is plugged in.
    for (reqs, kinds, limit) in late {
        if kinds.is_empty() { continue; } // nothing waits for these: the helpers end by themselves
        let mut slow = Vec::new();
        for r in reqs { if let Err(r) = r.answer_by(limit) { slow.push(r); } }
        if !slow.is_empty() {
            for k in &kinds {
                let Some(t) = USB_ASKED.lock().over(k) else { continue };
                log(&alloc::format!("[kmod] usb {:04x}:{:04x}: modprobe takes too long, any driver may have the device now\n", k.vid, k.pid));
                autoload::usb_report(t);
            }
            for r in slow { let _ = r.answer(); }
        }
        usb_end(&kinds);
    }
}

/// One stage: ask for `names`, wait once, and give the USB devices `kinds` free when modprobe has ended.
fn stage(what: &str, mut names: Vec<String>, kinds: Vec<Arc<UsbKind>>, late: &mut Late) {
    dedup(&mut names);
    if names.is_empty() { usb_end(&kinds); return; }
    let t0 = sched::monotonic_ns();
    let limit = sched::ksync::deadline_after(autoload::USB_LIMIT_NS);
    log(&alloc::format!("[kmod] coldplug {}: modprobe is asked for {} devices\n", what, names.len()));
    let reqs = helper::several(&alloc::format!("coldplug {what}"), &names);
    // The requests of a stage start together, so their limits end together: one wait.
    let (mut slow, mut direct) = (Vec::new(), false);
    for r in reqs {
        match r.answer_soon() {
            Ok(Answer::Direct) => direct = true,
            Ok(Answer::Asked(_)) => {}
            Err(r) => slow.push(r),
        }
    }
    if direct {
        // No modprobe program: what the kernel can load by itself is in the initrd.
        for k in &kinds { for &i in &k.ifs { let _ = autoload::usb_direct(k.vid, k.pid, i); } } // bounded: interfaces of the kept devices
    }
    let ms = (sched::monotonic_ns() - t0) / 1_000_000;
    if slow.is_empty() {
        log(&alloc::format!("[kmod] coldplug {}: done after {} ms\n", what, ms));
        usb_end(&kinds);
    } else {
        log(&alloc::format!("[kmod] coldplug {}: modprobe has not ended after {} ms, the next devices are asked for\n", what, ms));
        if late.try_reserve(1).is_ok() { late.push((slow, kinds, limit)); } else { usb_end(&kinds); }
    }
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
