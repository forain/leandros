//! `kmod.helper=1`: the kernel's own module loading asks the modprobe program, as Linux does, so that `/etc/modprobe.d`
//! (options, blacklist, alias, install) counts for it. docs/kernel/modules.md, "The modprobe helper".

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

pub fn wanted() -> bool { opt("kmod.helper") == Some("1") }

/// Init's `pivot_root` has succeeded.
pub fn root_ready() {
    if wanted() && !READY.swap(true, Ordering::AcqRel) { log("[kmod] modules are requested from modprobe from here on\n"); }
}

/// The helper answers requests now (what still loads directly is only what there is no program for).
pub fn on() -> bool { READY.load(Ordering::Acquire) }

pub enum Answer {
    /// There is no helper (yet), or no such program: the kernel looks for the module itself. Never for a program that is
    /// there and did not run, so that no `blacklist` or `install` line is passed by.
    Direct,
    /// modprobe has answered; true: it says that it has done what was asked.
    Asked(bool),
}

pub fn fs(fstype: &str) -> Answer { request(|| abi::fs_alias(fstype)) }
pub fn char_dev(major: u32, minor: u32) -> Answer { request(|| abi::char_alias(major, minor)) }
pub fn usb(vid: u16, pid: u16, class: u8, sub: u8, proto: u8) -> Answer {
    request(|| abi::usb_alias(vid, pid, class, sub, proto))
}

fn request(alias: impl FnOnce() -> String) -> Answer {
    if !on() { return Answer::Direct; }
    // No caller is known to be in such a place; nothing could be loaded there either.
    if !sched::irqctx::might_sleep_lenient() { return Answer::Asked(false); }
    let (path, n) = sched::helper::modprobe_path();
    // As on Linux: an empty path turns the loading off.
    if n == 0 { return Answer::Asked(false); }
    let alias = alias();
    let Ok(path) = core::str::from_utf8(&path[..n]) else {
        log(&alloc::format!("[kmod] {alias}: not asked for: the path of the helper is not UTF-8\n"));
        return Answer::Asked(false);
    };
    let deadline = sched::ksync::deadline_after(WAIT_NS);
    // Only a kill ends the waits below: a stopped task, or one removed where it sleeps, would keep its place among the requests.
    let _stay = sched::ksync::must_finish();
    let slot = match sched::helper::slot() {
        Ok(s) => s,
        Err(why) => {
            let why = match why { Refused::Busy => "too many requests", Refused::TooDeep => "a request inside requests of helpers" };
            log(&alloc::format!("[kmod] {alias}: not asked for: {why}\n"));
            return Answer::Asked(false);
        }
    };
    if !start(&slot, path, &alias) {
        log(&alloc::format!("[kmod] {alias}: not loaded: no helper could be started\n"));
        return Answer::Asked(false);
    }
    match sched::helper::wait(&slot, deadline) {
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

/// Start a task that executes `path -q -- alias`.
fn start(slot: &sched::helper::Slot, path: &str, alias: &str) -> bool {
    #[cfg(target_arch = "x86_64")]
    let arch = abi::Arch::X86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = abi::Arch::Aarch64;
    let Some(image) = abi::starter(arch, &[path, "-q", "--", alias], &ENV) else { return false };
    let root = unsafe { arch_alloc_page_table_root() };
    if root == 0 { return false; }
    let mut as_ = AddressSpace::new(root);
    let Ok(elf) = elf::load(&image, &mut as_, 0) else { return false };
    // The starter uses no stack; execve makes the real one.
    const TOP: usize = 0x1000_0000;
    if !as_.map_lazy(TOP - 4096, 4096, PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE, false) { return false; }
    as_.stack_top = TOP;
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
