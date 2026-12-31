//! The kernel's own module loading asks the modprobe program, as Linux does, so that `/etc/modprobe.d`
//! (options, blacklist, alias, install) counts for it. On in a build with modules; `kmod.helper=0` turns it off and
//! `kmod.helper=1` on also without modules. docs/kernel/modules.md, "The modprobe helper".

use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};
use kmod_abi::helper as abi;
use mm::{paging::PageFlags, vmm::AddressSpace};
use sched::helper::{End, Refused};
use super::autoload::{log, opt};

extern "C" { fn arch_alloc_page_table_root() -> usize; }

const ENV: [&str; 3] = ["HOME=/", "TERM=linux", "PATH=/sbin:/usr/sbin:/bin:/usr/bin"];
const WAIT_NS: u64 = 30_000_000_000;

/// The real root file system is in place.
static READY: AtomicBool = AtomicBool::new(false);

pub(super) fn wanted() -> bool { abi::wanted(opt("kmod.helper"), super::autoload::has_modules()) }

/// Init's `pivot_root` has succeeded. With modules on the root file system the devices that were found before are asked
/// for now, and init goes on when display and input have been (`coldplug`).
pub fn root_ready() {
    if wanted() && !READY.swap(true, Ordering::AcqRel) {
        log("[kmod] modules are requested from modprobe from here on\n");
        super::coldplug::start();
    }
}

/// The helper answers requests now (what still loads directly is only what there is no program for).
pub fn on() -> bool { READY.load(Ordering::Acquire) }

pub enum Answer {
    /// There is no helper (yet), or its program file does not exist: the kernel looks for the module itself. Never for a program that is
    /// there and did not run, so that no `blacklist` or `install` line is passed by.
    Direct,
    /// modprobe has answered; true: it says that it has done what was asked.
    Asked(bool),
}

pub fn fs(fstype: &str) -> Answer { request(|| abi::fs_alias(fstype)) }
pub fn char_dev(major: u32, minor: u32) -> Answer { request(|| abi::char_alias(major, minor)) }
pub fn of(compat: &str) -> Answer { request(|| abi::of_alias(compat)) }
/// Err: no answer in time. The helper still runs, and [`Request::answer`] waits for it.
pub fn usb(vid: u16, pid: u16, class: u8, sub: u8, proto: u8) -> Result<Answer, Request> {
    let r = match begin(|| abi::usb_alias(vid, pid, class, sub, proto)) { Ok(r) => r, Err(a) => return Ok(a) };
    match sched::helper::wait(&r.slot, r.deadline) {
        End::Left => { log(&alloc::format!("[kmod] {}: no answer from {} yet, still waiting\n", r.alias, r.path())); Err(r) }
        end => Ok(r.finish(end)),
    }
}

/// A helper that was started. Dropping it leaves the helper to itself.
pub struct Request {
    slot: sched::helper::Slot,
    alias: String,
    path: ([u8; sched::helper::PATH_MAX], usize),
    deadline: u64,
    /// Only a kill ends the waits for a request: a stopped task, or one removed where it sleeps, would keep its place among
    /// the requests. The last field: it goes after `slot`.
    _stay: sched::ksync::MustFinish,
}

impl Request {
    fn path(&self) -> &str { core::str::from_utf8(&self.path.0[..self.path.1]).unwrap_or("") }

    /// Wait as long as a request waits, counted from its start. Err: the helper still runs.
    pub fn answer_soon(self) -> Result<Answer, Request> { let d = self.deadline; self.answer_by(d) }

    /// Wait until `deadline` (`monotonic_ns`). Err: the helper still runs.
    pub fn answer_by(self, deadline: u64) -> Result<Answer, Request> {
        match sched::helper::wait(&self.slot, deadline) { End::Left => Err(self), end => Ok(self.finish(end)) }
    }

    /// Wait until the helper has ended, however long that takes.
    pub fn answer(self) -> Answer {
        let end = sched::helper::wait(&self.slot, u64::MAX);
        self.finish(end)
    }

    fn finish(self, end: End) -> Answer {
        let (alias, path) = (&self.alias, self.path());
        match end {
            End::Exited(0) => Answer::Asked(true),
            End::Exited(_) => Answer::Asked(false), // modprobe -q: an alias that nobody has is no message
            End::NoProgram => {
                log(&alloc::format!("[kmod] {alias}: {path} cannot be executed (no such file), loading directly\n"));
                Answer::Direct
            }
            End::NotRun(errno, sig) => {
                log(&alloc::format!("[kmod] {alias}: not loaded: {path} did not run (error {errno}, signal {sig})\n"));
                Answer::Asked(false)
            }
            End::Killed(s) => { log(&alloc::format!("[kmod] {alias}: {path} ended by signal {s}\n")); Answer::Asked(false) }
            End::Left => { log(&alloc::format!("[kmod] {alias}: no answer from {path}\n")); Answer::Asked(false) }
        }
    }
}

/// Ask for all of `names` at once (`modprobe -q -a`), with as few helpers as the names need. `what` names the request in
/// the log. Returns the helpers that run; what could not be asked for is in the log.
pub fn several(what: &str, names: &[String]) -> alloc::vec::Vec<Request> {
    let mut out = alloc::vec::Vec::new();
    if !on() || names.is_empty() { return out; }
    let (buf, n) = sched::helper::modprobe_path();
    if n == 0 { return out; } // the loading is turned off
    let path = core::str::from_utf8(&buf[..n]).unwrap_or("");
    for r in abi::batches(&[path, "-q", "-a", "--"], &ENV, names) {
        let part = &names[r];
        // Nobody asks for these devices later: when all places for helpers are taken, try once more.
        for again in [true, false] {
            let mut list = alloc::vec::Vec::new();
            if list.try_reserve_exact(part.len()).is_err() || out.try_reserve(1).is_err() {
                log(&alloc::format!("[kmod] {what}: not asked for: no memory\n"));
                break;
            }
            list.extend(part.iter().cloned());
            if let Ok(req) = launch(|| (alloc::format!("{what} ({} names)", list.len()), list), true) { out.push(req); break; }
            if again { sched::kthread::sleep_ns(1_000_000_000); }
        }
    }
    out
}

fn request(alias: impl FnOnce() -> String) -> Answer {
    match begin(alias) {
        Ok(r) => { let end = sched::helper::wait(&r.slot, r.deadline); r.finish(end) }
        Err(a) => a,
    }
}

/// Start a helper for one alias. Err: the answer without one.
fn begin(alias: impl FnOnce() -> String) -> Result<Request, Answer> {
    launch(|| { let a = alias(); (a.clone(), alloc::vec![a]) }, false)
}

/// Start a helper. `what`: its name in the log and the names it is to load; `all`: every one of them (`-a`), not the first
/// with the others as its parameters. Err: the answer without one.
fn launch(what: impl FnOnce() -> (String, alloc::vec::Vec<String>), all: bool) -> Result<Request, Answer> {
    if !on() { return Err(Answer::Direct); }
    // No caller is known to be in such a place; nothing could be loaded there either.
    if !sched::irqctx::might_sleep_lenient() { return Err(Answer::Asked(false)); }
    let (buf, n) = sched::helper::modprobe_path();
    // As on Linux: an empty path turns the loading off.
    if n == 0 { return Err(Answer::Asked(false)); }
    let (alias, names) = what();
    let Ok(path) = core::str::from_utf8(&buf[..n]) else {
        log(&alloc::format!("[kmod] {alias}: not asked for: the path of the helper is not UTF-8\n"));
        return Err(Answer::Asked(false));
    };
    let deadline = sched::ksync::deadline_after(WAIT_NS);
    let _stay = sched::ksync::must_finish();
    let slot = match sched::helper::slot() {
        Ok(s) => s,
        Err(why) => {
            let why = match why { Refused::Busy => "too many requests", Refused::TooDeep => "a request inside requests of helpers" };
            log(&alloc::format!("[kmod] {alias}: not asked for: {why}\n"));
            return Err(Answer::Asked(false));
        }
    };
    if !start(&slot, path, all, &names) {
        log(&alloc::format!("[kmod] {alias}: not loaded: no helper could be started\n"));
        return Err(Answer::Asked(false));
    }
    Ok(Request { slot, alias, path: (buf, n), deadline, _stay })
}

/// Start a task that executes `path -q [-a] -- names`.
fn start(slot: &sched::helper::Slot, path: &str, all: bool, names: &[String]) -> bool {
    #[cfg(target_arch = "x86_64")]
    let arch = abi::Arch::X86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = abi::Arch::Aarch64;
    let mut argv = alloc::vec::Vec::new();
    if argv.try_reserve_exact(names.len() + 4).is_err() { return false; }
    argv.extend_from_slice(&[path, "-q"]);
    if all { argv.push("-a"); }
    argv.push("--");
    argv.extend(names.iter().map(|s| s.as_str()));
    let Some(image) = abi::starter(arch, &argv, &ENV) else { return false };
    let root = unsafe { arch_alloc_page_table_root() };
    if root == 0 { return false; }
    let mut as_ = AddressSpace::new(root);
    let Ok(elf) = elf::load(&image, &mut as_, 0) else { return false };
    // The starter uses no stack; execve makes the real one.
    const TOP: usize = 0x1000_0000;
    if !as_.map_lazy(TOP - 4096, 4096, PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE, false) { return false; }
    as_.set_main_stack(TOP);
    match sched::helper::spawn(slot, elf.entry, TOP - 64, as_, vfs_server::register_helper) {
        Ok(_) => true,
        Err(0) => false,
        Err(pid) => {
            let msg = crate::syscall::make_vfs_msg(vfs_server::VFS_CLOSE_ALL, &[pid as u64]);
            let _ = vfs_server::handle(&msg, pid);
            false
        }
    }
}
