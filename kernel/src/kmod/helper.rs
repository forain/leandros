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
/// The enumerator of a USB controller stands still meanwhile.
const USB_WAIT_NS: u64 = 10_000_000_000;

/// The real root file system is in place.
static READY: AtomicBool = AtomicBool::new(false);

pub fn wanted() -> bool { opt("kmod.helper") == Some("1") }

/// Init's `pivot_root` has succeeded.
pub fn root_ready() {
    if wanted() && !READY.swap(true, Ordering::AcqRel) { log("[kmod] modules are requested from modprobe from here on\n"); }
}

/// The helper answers requests now (what loads directly is only a helper that cannot be executed).
pub fn on() -> bool { READY.load(Ordering::Acquire) }

pub enum Answer {
    /// There is no helper (yet): the kernel looks for the module itself.
    Direct,
    /// modprobe has answered; true: it says that it has done what was asked.
    Asked(bool),
}

pub fn fs(fstype: &str) -> Answer { request(|| abi::fs_alias(fstype), WAIT_NS) }
pub fn char_dev(major: u32, minor: u32) -> Answer { request(|| abi::char_alias(major, minor), WAIT_NS) }
pub fn usb(vid: u16, pid: u16, class: u8, sub: u8, proto: u8) -> Answer {
    request(|| abi::usb_alias(vid, pid, class, sub, proto), USB_WAIT_NS)
}

fn request(alias: impl FnOnce() -> String, timeout: u64) -> Answer {
    if !on() || !sched::irqctx::might_sleep_lenient() { return Answer::Direct; }
    let (path, n) = sched::helper::modprobe_path();
    // As on Linux: an empty path turns the loading off.
    if n == 0 { return Answer::Asked(false); }
    let alias = alias();
    let Ok(path) = core::str::from_utf8(&path[..n]) else { return Answer::Direct };
    let deadline = sched::ksync::deadline_after(timeout);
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
    let Some(pid) = start(&slot, path, &alias) else {
        log(&alloc::format!("[kmod] {alias}: no helper could be started, loading directly\n"));
        return Answer::Direct;
    };
    match sched::helper::wait(&slot, pid, deadline) {
        End::Exited(0) => Answer::Asked(true),
        End::Exited(_) => Answer::Asked(false), // modprobe -q: an alias that nobody has is no message
        End::NoProgram => {
            log(&alloc::format!("[kmod] {alias}: {path} cannot be executed, loading directly\n"));
            Answer::Direct
        }
        End::Killed(s) => { log(&alloc::format!("[kmod] {alias}: {path} ended by signal {s}\n")); Answer::Asked(false) }
        End::Left => { log(&alloc::format!("[kmod] {alias}: no answer from {path}\n")); Answer::Asked(false) }
    }
}

/// A task that executes `path -q -- alias`.
fn start(slot: &sched::helper::Slot, path: &str, alias: &str) -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    let arch = abi::Arch::X86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = abi::Arch::Aarch64;
    let image = abi::starter(arch, &[path, "-q", "--", alias], &ENV)?;
    let root = unsafe { arch_alloc_page_table_root() };
    if root == 0 { return None; }
    let mut as_ = AddressSpace::new(root);
    let entry = elf::load(&image, &mut as_, 0).ok()?.entry;
    // The starter uses no stack; execve makes the real one.
    const TOP: usize = 0x1000_0000;
    if !as_.map_lazy(TOP - 4096, 4096, PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE, false) { return None; }
    as_.stack_top = TOP;
    match sched::helper::spawn(slot, entry, TOP - 64, as_, vfs_server::register_helper) {
        Ok(pid) => Some(pid),
        Err(0) => None,
        Err(pid) => {
            let msg = crate::syscall::make_vfs_msg(vfs_server::VFS_CLOSE_ALL, &[pid as u64]);
            let _ = vfs_server::handle(&msg, pid);
            None
        }
    }
}
