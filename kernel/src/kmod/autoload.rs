//! Boot-time module policy: `kmod=0`, `modules.load=`, `modules.blacklist=`, and the
//! initrd lookup `lib/modules/<build-id>/<name>.kmod`.

use alloc::{string::String, sync::Arc};
use super::helper::{self, Answer};
use super::load::{load_image, KmodErr, Source};
use alloc::vec::Vec;
use kmod_abi::{helper::{Join, UsbKind, UsbRequests}, KmodId, BUS_USB};

pub(super) fn log(s: &str) { drivers::pci::serial_debug(s); }

pub(super) fn cmdline() -> &'static str { crate::boot_cmdline().unwrap_or("") }

/// The value of `key=` on the command line (last occurrence wins).
pub(super) fn opt(key: &str) -> Option<&'static str> {
    let mut v = None;
    for tok in cmdline().split_ascii_whitespace() {
        if let Some(r) = tok.strip_prefix(key) {
            if let Some(r) = r.strip_prefix('=') { v = Some(r); }
        }
    }
    v
}

fn list_has(key: &str, name: &str) -> bool {
    opt(key).map_or(false, |l| l.split(',').any(|n| n == name))
}

/// `modules.blacklist=`, and `modprobe.blacklist=` as on Linux (every occurrence, `-` and `_` are the same).
pub fn blacklisted(name: &str) -> bool {
    list_has("modules.blacklist", name)
        || cmdline().split_ascii_whitespace().filter_map(|t| t.strip_prefix("modprobe.blacklist=")).flat_map(|l| l.split(','))
            .any(|n| kmod_abi::params::same(n, name))
}

use kmod_abi::alias::valid_name;

/// Soft dependencies of `name` from the initrd's `modules.softdep` (lines `name: dep dep`).
fn softdeps(name: &str) -> Vec<String> {
    let bi = crate::BOOT_INFO_PTR.load(core::sync::atomic::Ordering::SeqCst);
    if bi == 0 { return Vec::new(); }
    let bi = unsafe { &*(bi as *const boot::BootInfo) };
    let path = alloc::format!("lib/modules/{}/modules.softdep", super::buildid::build_id_hex());
    let Some(b) = crate::init::extract_binary_from_initrd(&path, bi) else { return Vec::new() };
    let text = String::from_utf8_lossy(b);
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((n, rest)) = line.split_once(':') else { continue };
        if n.trim() == name { out.extend(rest.split_ascii_whitespace().map(String::from)); }
    }
    out
}

const SOFTDEP_DEPTH: usize = 4;

/// Modules compiled into this kernel (Linux `modules.builtin`): a soft dependency on one is already satisfied, so it is
/// neither loaded nor reported as NotFound.
fn is_builtin(name: &str) -> bool {
    match name {
        "thermal" => cfg!(feature = "drv-thermal"),
        "thermal_sim" => cfg!(feature = "drv-thermal-sim"),
        "wifi_stack" => cfg!(feature = "drv-wifi-stack"),
        _ => false,
    }
}

/// Load `name`'s soft dependencies first (depth-limited, cycle-guarded via `stack`), then `name`
/// itself. A dependency that fails or is already loaded never fails the requested load.
fn load_with_deps(name: &str, src: Source, stack: &mut Vec<String>) -> Result<KmodId, KmodErr> {
    if stack.len() < SOFTDEP_DEPTH && !stack.iter().any(|n| n == name) {
        stack.push(String::from(name));
        for d in softdeps(name) {
            if stack.iter().any(|n| *n == d) { continue; }
            if is_builtin(&d) { continue; }
            match load_with_deps(&d, src, stack) {
                Ok(_) => log(&alloc::format!("[kmod] softdep {} -> {}\n", name, d)),
                Err(KmodErr::Exists) => {}
                Err(e) => log(&alloc::format!("[kmod] softdep {} -> {}: {:?}\n", name, d, e)),
            }
        }
        stack.pop();
    }
    load_one(name, src)
}

/// Load `<name>.kmod` (after its `modules.softdep` dependencies) from the initrd.
pub fn load_by_name(name: &str, src: Source) -> Result<KmodId, KmodErr> {
    load_with_deps(name, src, &mut Vec::new())
}

/// Load `<name>.kmod` from this kernel's build-id directory in the initrd.
fn load_one(name: &str, src: Source) -> Result<KmodId, KmodErr> {
    if super::disabled() { return Err(KmodErr::Disabled); }
    if blacklisted(name) {
        log(&alloc::format!("[kmod] {} Blacklisted\n", name));
        return Err(KmodErr::Blacklisted);
    }
    if !valid_name(name) { return Err(KmodErr::NotFound); }
    let path: String = alloc::format!("lib/modules/{}/{}.kmod", super::buildid::build_id_hex(), name);
    let bi = crate::BOOT_INFO_PTR.load(core::sync::atomic::Ordering::SeqCst);
    if bi == 0 { return Err(KmodErr::NotFound); }
    let bi = unsafe { &*(bi as *const boot::BootInfo) };
    match crate::init::extract_binary_from_initrd(&path, bi) {
        Some(img) => load_image(img, src),
        None => {
            log(&alloc::format!("[kmod] {} not found in initrd ({})\n", name, path));
            Err(KmodErr::NotFound)
        }
    }
}

/// Called once from `init.rs`, after `netdev::init` and before userspace starts.
pub fn boot() {
    if opt("kmod") == Some("0") {
        super::disable();
        log("[kmod] disabled by kmod=0\n");
    }
    if super::disabled() {
        // M6: a direct-boot (kexec/Pi) kernel can lose the window; with boot modules listed that
        // means no root disk, so say so loudly instead of a silent mount timeout.
        let bi = crate::BOOT_INFO_PTR.load(core::sync::atomic::Ordering::SeqCst);
        if bi != 0 {
            let bi = unsafe { &*(bi as *const boot::BootInfo) };
            let path = alloc::format!("lib/modules/{}/modules.load", super::buildid::build_id_hex());
            if let Some(b) = crate::init::extract_binary_from_initrd(&path, bi) {
                let t = String::from_utf8_lossy(b);
                if !t.trim().is_empty() {
                    log(&alloc::format!("[kmod] ERROR: kmod is disabled but modules.load lists: {}\n", t.trim().replace('\n', " ")));
                }
            }
        }
        return;
    }
    // modules.load= wins; without it, the initrd's lib/modules/<build-id>/modules.load
    // (names separated by commas or whitespace) is the default list. Direct aarch64
    // boots receive no command line, so this is their only route.
    let file: Option<String> = if opt("modules.load").is_some() { None } else {
        let bi = crate::BOOT_INFO_PTR.load(core::sync::atomic::Ordering::SeqCst);
        if bi == 0 { None } else {
            let bi = unsafe { &*(bi as *const boot::BootInfo) };
            let path = alloc::format!("lib/modules/{}/modules.load", super::buildid::build_id_hex());
            crate::init::extract_binary_from_initrd(&path, bi).map(|b| String::from_utf8_lossy(b).into_owned())
        }
    };
    let list: &str = match (&file, opt("modules.load")) { (_, Some(l)) => l, (Some(f), None) => f.as_str(), _ => "" };
    for n in list.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|n| !n.is_empty()) {
        if let Err(e) = load_by_name(n, Source::Initrd) {
            log(&alloc::format!("[kmod] modules.load {}: {:?}\n", n, e));
        }
    }
    autoload_aliases();
    make_devnodes();
    usb_selftest();
    plat_selftest();
    // Boot-path modules (root disks) register disks late: re-check for the boot-log partition.
    crate::klog::on_disk_registered();
}

pub use kmod_abi::alias::{match_char, match_fs, match_of, match_pci, parse_aliases, Alias};

/// The initrd's parsed `modules.alias`, read once on first use.
static ALIASES: spin::Mutex<Option<Vec<Alias>>> = spin::Mutex::new(None);

fn with_aliases<R>(f: impl FnOnce(&[Alias]) -> R) -> Option<R> {
    let mut g = ALIASES.lock();
    if g.is_none() {
        let bi = crate::BOOT_INFO_PTR.load(core::sync::atomic::Ordering::SeqCst);
        if bi == 0 { return None; }
        let bi = unsafe { &*(bi as *const boot::BootInfo) };
        let path = alloc::format!("lib/modules/{}/modules.alias", super::buildid::build_id_hex());
        let text = crate::init::extract_binary_from_initrd(&path, bi)
            .map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
        *g = Some(parse_aliases(&text));
    }
    Some(f(g.as_ref().unwrap()))
}

/// A file of this kernel's module directory in the initrd.
pub(super) fn initrd_file(name: &str) -> Option<&'static [u8]> {
    let bi = crate::BOOT_INFO_PTR.load(core::sync::atomic::Ordering::SeqCst);
    if bi == 0 { return None; }
    let bi = unsafe { &*(bi as *const boot::BootInfo) };
    crate::init::extract_binary_from_initrd(&alloc::format!("lib/modules/{}/{}", super::buildid::build_id_hex(), name), bi)
}

/// This kernel has modules: its initrd carries some, or says that the root file system does.
pub(super) fn has_modules() -> bool { with_aliases(|al| !al.is_empty()) == Some(true) || super::coldplug::root_modules() }

/// True when the module is (now) loaded, false when it was refused or failed.
fn load_logged(what: &str, name: &str) -> bool {
    match load_by_name(name, Source::Initrd) {
        Ok(_) => { log(&alloc::format!("[kmod] {} -> {}\n", what, name)); true }
        Err(KmodErr::Exists) => true,
        Err(e) => { log(&alloc::format!("[kmod] alias {} {}: {:?}\n", what, name, e)); false }
    }
}

/// For every PCI function, load the first matching alias name once (vendor/device or class).
/// USB lines are matched at interface enumerate by [`usb_hook`]; `of` lines by [`of_hook`].
/// Policy (kmod=0, blacklist) is enforced by `load_by_name`; an already-loaded name is skipped.
fn autoload_aliases() {
    if super::disabled() || opt("kmod") == Some("0") { return; }
    let mut tried: Vec<String> = Vec::new();
    for d in drivers::pci::scan() {
        let class = (d.class as u32) << 16 | (d.subclass as u32) << 8 | d.prog_if as u32;
        let Some(Some(name)) = with_aliases(|al| match_pci(al, d.vendor_id, d.device_id, class).map(String::from)) else { continue };
        if tried.iter().any(|t| *t == name) { continue; }
        tried.push(name.clone());
        load_logged(&alloc::format!("pci {:04x}:{:04x}", d.vendor_id, d.device_id), &name);
    }
}

/// The disk that `root=` names is not there (yet). With modules on the root file system, say once which disk controllers have
/// no driver from the initrd: their module may lie on the disk that is missing.
pub fn root_missing() {
    static SAID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if !super::coldplug::root_modules() || SAID.swap(true, core::sync::atomic::Ordering::Relaxed) { return; }
    for d in drivers::pci::scan() {
        let class = (d.class as u32) << 16 | (d.subclass as u32) << 8 | d.prog_if as u32;
        if !kmod_abi::helper::disk_controller(class) { continue; }
        let name = with_aliases(|al| match_pci(al, d.vendor_id, d.device_id, class).map(String::from)).flatten();
        let why = match &name {
            None => String::from("the initrd has no module for it (it needs a built-in driver, or a name in CONFIG_INITRD_MODULES)"),
            Some(n) if super::disabled() => alloc::format!("its module {n} is not loaded: modules are turned off"),
            Some(n) if blacklisted(n) => alloc::format!("its module {n} is not loaded: blacklisted"),
            Some(n) => {
                let mut nm = [0u8; 32];
                let l = n.len().min(32);
                nm[..l].copy_from_slice(&n.as_bytes()[..l]);
                if super::registry::find_by_name(&nm).map_or(false, |m| m.state == super::registry::State::Live) { continue; }
                alloc::format!("its module {n} is not loaded")
            }
        };
        log(&alloc::format!("[kmod] root disk not found yet: disk controller {:02x}:{:02x}.{} {:04x}:{:04x} class {:06x}: {}\n",
                            d.bus, d.dev, d.func, d.vendor_id, d.device_id, class, why));
    }
}

/// USB alias autoload, called by the xhci enumerator for a device with an interface that no specific driver wants yet
/// (task context, before the device is configured). `ifs`: class, subclass, protocol of each interface.
/// Without the modprobe helper the modules are loaded here: they register their class drivers from `init`, so the
/// enumerator's next `wants` succeeds (false is returned). With it, the enumerator does not wait: a thread of its own asks
/// modprobe and then reports `ticket` done, and the kept functions are bound by then or at that point (true). A device of a kind
/// that is being asked for joins that request.
pub fn usb_hook(vid: u16, pid: u16, ifs: &[(u8, u8, u8)], ticket: u32) -> bool {
    // The hook can fire before `boot()` has parsed kmod=0, so honour it here too.
    if super::disabled() || opt("kmod") == Some("0") { return false; }
    if !helper::on() {
        let mut all = true;
        for &i in ifs { all &= usb_direct(vid, pid, i); }
        // Modules on the root file system: an interface that the initrd has no module for is kept until modprobe can be asked.
        if all { return false; }
        match super::coldplug::usb_defer(vid, pid, ifs, ticket) {
            super::coldplug::Defer::Kept => return true,
            super::coldplug::Defer::No => return false,
            super::coldplug::Defer::Late => {} // the root came meanwhile: ask now
        }
    }
    let say = |what: &str| log(&alloc::format!("[kmod] usb {:04x}:{:04x}: not asked for: {}\n", vid, pid, what));
    let Some(kind) = UsbKind::new(vid, pid, ifs).map(Arc::new) else { say("no memory"); return false };
    let joined = USB_ASKED.lock().join(&kind, ticket);
    match joined {
        Join::New => {}
        Join::Joined => return true,
        Join::Over => { say("an earlier request still runs"); return false; }
        Join::NoMemory => { say("no memory"); return false; }
    }
    let k = kind.clone();
    if sched::kthread::spawn("usb-modprobe", move || usb_ask(&k)).is_some() { return true; }
    say("no thread");
    let t = USB_ASKED.lock().end(&kind);
    usb_report(t);
    false
}

pub(super) static USB_ASKED: spin::Mutex<UsbRequests> = spin::Mutex::new(UsbRequests::new());
/// So long the functions of a device are kept for its modules (udev gives its programs the same time).
pub(super) const USB_LIMIT_NS: u64 = 180_000_000_000;

pub(super) fn usb_report(tickets: Vec<u32>) { for t in tickets { usb::class::request_done(t); } }

/// Ask modprobe for the modules of a kind of device, and stay until its helpers have ended: while one runs, no other is started
/// for such a device.
fn usb_ask(k: &UsbKind) {
    // A helper may run longer than the usual wait. The functions are kept until all of them have ended: given back earlier they
    // would be dropped, and the module that comes at last would find nothing. An `install` line that never ends must not keep
    // them from the catch-all drivers for ever, though.
    let limit = sched::ksync::deadline_after(USB_LIMIT_NS);
    let over = || {
        let Some(t) = USB_ASKED.lock().over(k) else { return };
        log(&alloc::format!("[kmod] usb {:04x}:{:04x}: modprobe takes too long, any driver may have the device now\n", k.vid, k.pid));
        usb_report(t);
    };
    let mut late = Vec::new();
    for &i in &k.ifs { // bounded: interfaces of a device
        if let Some(r) = usb_interface(k.vid, k.pid, i) { late.push((i, r)); }
        if sched::monotonic_ns() >= limit { over(); }
    }
    for (i, r) in late {
        let a = match r.answer_by(limit) { Ok(a) => a, Err(r) => { over(); r.answer() } };
        if let Answer::Direct = a { let _ = usb_direct(k.vid, k.pid, i); }
    }
    let t = USB_ASKED.lock().end(k);
    usb_report(t);
}

/// Load what an interface needs. Some: modprobe was asked and has not answered yet.
fn usb_interface(vid: u16, pid: u16, i: (u8, u8, u8)) -> Option<helper::Request> {
    match helper::usb(vid, pid, i.0, i.1, i.2) {
        Ok(Answer::Asked(_)) => None,
        Ok(Answer::Direct) => { let _ = usb_direct(vid, pid, i); None }
        Err(late) => Some(late),
    }
}

/// Load the module for an interface without modprobe. true: one of its modules is loaded.
pub(super) fn usb_direct(vid: u16, pid: u16, (class, sub, proto): (u8, u8, u8)) -> bool {
    let intf = (class as u32) << 16 | (sub as u32) << 8 | proto as u32;
    // Every matching alias in order, specific ones first; a module that is blacklisted or fails to load
    // hands the interface to the next one (the catch-all usbfs comes last).
    let names: Vec<String> = with_aliases(|al| {
        let mut hit: Vec<_> = al.iter().filter(|al| al.id.bus == BUS_USB
            && (al.id.a == 0xffff || al.id.a == vid) && (al.id.b == 0xffff || al.id.b == pid)
            && (intf & al.id.class_mask) == (al.id.class & al.id.class_mask)).collect();
        // The file is sorted by text, which can put the line that takes anything first.
        hit.sort_by_key(|al| al.id.a == 0xffff && al.id.b == 0xffff && al.id.class_mask == 0);
        hit.iter().map(|al| al.name.clone()).collect()
    }).unwrap_or_default();
    let what = alloc::format!("usb {:04x}:{:04x} {:02x}{:02x}{:02x}", vid, pid, class, sub, proto);
    for name in names {
        if load_logged(&what, &name) { return true; }
    }
    false
}

/// Platform-registry hook: an announced device with this `compatible` found no built-in driver.
pub fn of_hook(compat: &str) {
    if super::disabled() || opt("kmod") == Some("0") { return; }
    if let Answer::Asked(_) = helper::of(compat) { return; }
    let Some(Some(name)) = with_aliases(|al| match_of(al, compat).map(String::from)) else { return };
    load_logged(&alloc::format!("of {}", compat), &name);
}

/// `usb.alias_selftest=1`: run the enumerate-time hook against a synthetic video-streaming
/// interface (QEMU has no UVC device), the way the xhci enumerator does for a real camera.
fn usb_selftest() {
    // `=bt`: a synthetic Bluetooth HCI interface (e0/01/01), QEMU has no USB BT controller.
    let bt = opt("usb.alias_selftest") == Some("bt");
    if opt("usb.alias_selftest") != Some("1") && !bt { return; }
    let cfg: [u8; 9] = if bt { [9, 4, 0, 0, 3, 0xE0, 0x01, 0x01, 0] } else { [9, 4, 1, 0, 0, 0x0E, 0x02, 0x00, 0] };
    let r = usb::class::wants_or_load(&cfg, 0x1234, 0x5678, (0, 0)).0;
    log(&alloc::format!("[kmod] usb alias selftest: class driver wants the interface: {:?}\n", r));
}

/// `plat.alias_selftest=1`: announce a synthetic platform device with compatible
/// `leandros,test` that no built-in driver claims, the way the DT walker would.
fn plat_selftest() {
    if opt("plat.alias_selftest") != Some("1") { return; }
    drivers::platform::announce("leandros,test", drivers::platform::PlatDev::default());
    log("[kmod] plat alias selftest: announced leandros,test\n");
}

/// File-system autoload (lane fsautoload): mount(2)/fsopen named a type nobody registered. Loads the module
/// the `fs <type> <module>` alias names; true when a load happened (or the module is already there), so the
/// caller retries the lookup once. The allow-list is `modules.alias` itself: a name without an `fs` row loads
/// nothing, whatever the caller passed. Callers invoke this only after the may_mount capability check.
/// Policy (kmod=0, blacklist) is enforced by `load_by_name`.
pub fn fs_hook(fstype: &str) -> bool {
    if super::disabled() || opt("kmod") == Some("0") { return false; }
    if !kmod_abi::alias::valid_fstype(fstype) { return false; }
    // One module can have several types (fat: vfat, exfat): the blacklist also takes the name of a type, which modprobe,
    // that knows module names, would not see.
    if blacklisted(fstype) { log(&alloc::format!("[kmod] fs {} Blacklisted\n", fstype)); return false; }
    if let Answer::Asked(r) = helper::fs(fstype) { return r; }
    let Some(Some(name)) = with_aliases(|al| match_fs(al, fstype).map(String::from)) else { return false };
    match load_by_name(&name, Source::Initrd) {
        Ok(_) => { log(&alloc::format!("[kmod] fs {} -> {}\n", fstype, name)); true }
        Err(KmodErr::Exists) => true,
        Err(e) => { log(&alloc::format!("[kmod] alias fs {} {}: {:?}\n", fstype, name, e)); false }
    }
}

/// Static device nodes for aliases that declare a `devnode` (Linux `modules.devname`): the node exists
/// before the module does, and the first open of it loads the module through `char_hook`.
fn make_devnodes() {
    if super::disabled() { return; }
    let nodes: alloc::vec::Vec<(String, u16, u16, u16)> = with_aliases(|al| kmod_abi::alias::devnodes(al).into_iter()
        .map(|(n, ma, mi, m)| (String::from(n), ma, mi, m)).collect()).unwrap_or_default();
    for (n, ma, mi, m) in nodes {
        let r = vfs_server::create_boot_chardev(&n, m, ma as u32, mi as u32);
        if r != 0 && r != -17 { log(&alloc::format!("[kmod] devnode /dev/{} {}:{}: error {}\n", n, ma, mi, r)); }
        else if r == 0 { log(&alloc::format!("[kmod] devnode /dev/{} c {}:{} {:o}\n", n, ma, mi, m)); }
    }
}

/// Character-device autoload: an open of a node whose major:minor nothing claims. Same policy as `fs_hook`.
pub fn char_hook(major: u32, minor: u32) -> bool {
    if super::disabled() || opt("kmod") == Some("0") { return false; }
    if major > 0xffff || minor > 0xffff { return false; }
    if let Answer::Asked(r) = helper::char_dev(major, minor) { return r; }
    let Some(Some(name)) = with_aliases(|al| match_char(al, major as u16, minor as u16).map(String::from)) else { return false };
    match load_by_name(&name, Source::Initrd) {
        Ok(_) => { log(&alloc::format!("[kmod] char {}:{} -> {}\n", major, minor, name)); true }
        Err(KmodErr::Exists) => true,
        Err(e) => { log(&alloc::format!("[kmod] alias char {}:{} {}: {:?}\n", major, minor, name, e)); false }
    }
}
