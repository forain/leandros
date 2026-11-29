//! Minimal Rust module: proves the build pipeline (alloc, fmt, spin hook, kapi logging).
#![no_std]
extern crate alloc;

use alloc::format;
use alloc::vec::Vec;
use kmod_rt::{kinfo, kerr};

kmod_rt::module! { name: "hello", init: init, exit: exit, of: ["leandros,test"] }

fn exit() {
    kinfo!("hello exit");
}

extern "C" {
    fn kapi_spin_held_count() -> u32;
}

static LOCK: spin::Mutex<u32> = spin::Mutex::new(0);
static WQ_RAN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
extern "C" fn wq_work(ctx: usize) { WQ_RAN.fetch_add(ctx, core::sync::atomic::Ordering::SeqCst); }

/// The GPU-module kapi group, through a real module: a private work queue round trip, the owner checks
/// (a handle the kernel never issued is refused, `nvrm_state` answers only to `nvidia`), task info.
fn nv_group() -> i32 {
    use kmod_rt::kmod_abi::sys;
    let me = kmod_rt::owner();
    unsafe {
        let q = sys::kapi_wq_create(me, b"hello-wq".as_ptr(), 8);
        if q == 0 { kerr!("wq_create failed"); return -5; }
        if sys::kapi_wq_queue(me, q, Some(wq_work), 7) != 0 || sys::kapi_wq_flush(me, q) != 0 {
            kerr!("wq queue/flush failed"); return -5;
        }
        if WQ_RAN.load(core::sync::atomic::Ordering::SeqCst) != 7 { kerr!("wq work did not run"); return -5; }
        if sys::kapi_wq_queue(me, q ^ 0x1000, Some(wq_work), 1) != -1 { kerr!("wq_queue accepted a foreign handle"); return -5; }
        if sys::kapi_nvrm_state_set(me, 2) != -1 { kerr!("nvrm_state_set accepted a module not named nvidia"); return -5; }
        if sys::kapi_in_irq() || !sys::kapi_can_sleep() { kerr!("irq context query wrong in init"); return -5; }
        let _ = (sys::kapi_current_euid(), sys::kapi_current_tgid(), sys::kapi_active_cpu_count());
        if sys::kapi_wq_destroy(me, q) != 0 { kerr!("wq_destroy failed"); return -5; }
        if sys::kapi_wq_queue(me, q, Some(wq_work), 1) != -1 { kerr!("wq_queue after destroy accepted"); return -5; }
    }
    kinfo!("nv kapi group ok");
    0
}

fn init() -> i32 {
    kinfo!("hello from rust");
    let mut v: Vec<u32> = Vec::new();
    for i in 0..16 {
        v.push(i * i);
    }
    let s = format!("vec sum={} len={}", v.iter().sum::<u32>(), v.len());
    kinfo!("{}", s);
    let mut g = LOCK.lock();
    *g += 1;
    let held = unsafe { kapi_spin_held_count() };
    kinfo!("spin held count={}", held);
    drop(g);
    if held < 1 {
        kerr!("spin hook did not account the lock");
        return -5;
    }
    nv_group()
}
