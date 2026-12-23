//! Test knob `stop.test_hold=<gpu|fb|console|heap|irqoff>[,...]`: another CPU holds
//! the named locks at the moment the machine stops it (reboot, power-off,
//! kexec, `panic.test` and `fault.test`). Whatever runs after the stop must not wait for
//! them. Without the knob `arm` parses the command line and returns, and the
//! rest is one atomic load on paths that end the machine anyway.
//!
//!   gpu      `VIRTIO_GPU`, the device behind the console's flush
//!   fb       `KERNEL_FB`, inside a `FlushBatch`
//!   console  `CONSOLE_OUT_LOCK` and `FB_IN_WRITE`
//!   heap     the buddy free lists and the slab caches
//!   irqoff   no lock: the CPU spins with interrupts masked, outside every lock's
//!            wait loop. An NMI stops it (x86_64); the aarch64 SGI does not, and
//!            the report must name it and be complete without it
//!   irqmask  as irqoff, but masked the way every lock does it (aarch64: I alone), so
//!            that `stop.fiq=1` can stop the CPU
//!   panic    alone, no lock: the other CPU panics, and the stop reaches it
//!            once it has announced itself as the panicking CPU
//!
//! `stop.test_fault=<begin|report|restart>[,...]`: the way out of a panic or a fatal
//! fault faults itself, once at each named place: before anything is stopped, at the
//! start of the first report, or right before the reset of `panic=<s>`.

use core::mem::forget;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Test knob `stop.test_hang=sync`: the shutdown sleeps for ever before its first
/// sync, as it does on storage that no longer answers.
pub fn hang(at: &str) {
    let on = crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace()
        .any(|t| t.strip_prefix("stop.test_hang=") == Some(at)));
    if !on { return; }
    crate::serial_print_str("[STOPTEST] shutdown hangs here (stop.test_hang)\n");
    loop { sched::kthread::msleep(1000); }
}

/// CPU + 1 the holder spins on, 0 = not armed.
static READY: AtomicUsize = AtomicUsize::new(0);
static GO: AtomicBool = AtomicBool::new(false);
/// CPU + 1 of a holder that waits for `arm` to take it; 0: none, or taken.
static OFFER: AtomicUsize = AtomicUsize::new(0);
static HELD: AtomicBool = AtomicBool::new(false);

fn list() -> Option<&'static str> {
    crate::boot_cmdline()?.split_ascii_whitespace()
        .filter_map(|t| t.strip_prefix("stop.test_hold=")).last().filter(|l| !l.is_empty())
}

/// `stop.test_fault`: a store to a page that is never mapped, once per `place`.
pub fn fault_here(place: &str) {
    static DONE: AtomicUsize = AtomicUsize::new(0);
    let Some(list) = crate::boot_cmdline().and_then(|c| c.split_ascii_whitespace()
        .filter_map(|t| t.strip_prefix("stop.test_fault=")).last()) else { return };
    let bit = match place { "begin" => 1, "report" => 2, _ => 4 };
    if !list.split(',').any(|t| t == place) || DONE.fetch_or(bit, Ordering::AcqRel) & bit != 0 { return; }
    unsafe { core::ptr::write_volatile(0xffff_ffff_ffff_e000usize as *mut u64, 1); }
}

/// Park a thread on another CPU, ready to take the locks. Task context.
pub fn arm() {
    static ARMED: AtomicBool = AtomicBool::new(false);
    let Some(list) = list() else { return };
    if ARMED.swap(true, Ordering::AcqRel) { return; }
    let _ = sched::kthread::spawn("stop-test", move || holder(list));
    // The holder never leaves its CPU once its offer is taken, and we run now, so it is not on ours.
    for _ in 0..2_000 {
        let cpu = OFFER.swap(0, Ordering::AcqRel);
        if cpu != 0 { READY.store(cpu, Ordering::Release); return; }
        sched::kthread::msleep(1);
    }
}

fn holder(list: &'static str) {
    // Offer this CPU. The task that arms sleeps between its looks and may belong to this very CPU: then it cannot take the offer
    // while we keep the CPU, so an offer not taken soon is withdrawn, the CPU given up, and the next one made.
    loop {
        sched::preempt_disable();
        OFFER.store(unsafe { sched::cpu_id() } + 1, Ordering::Release);
        let t0 = sched::monotonic_ns();
        while OFFER.load(Ordering::Acquire) != 0 && sched::monotonic_ns().saturating_sub(t0) < 20_000_000 { core::hint::spin_loop(); }
        if OFFER.swap(0, Ordering::AcqRel) == 0 { break; } // taken
        sched::preempt_enable();
        sched::kthread::msleep(3);
    }
    while !GO.load(Ordering::Acquire) { core::hint::spin_loop(); }
    let has = |n: &str| list.split(',').any(|t| t == n);
    if has("panic") { panic!("stop.test_hold=panic: deliberate panic during the stop"); }
    if has("gpu") { forget(drivers::vgpu::lock_held()); }
    if has("fb") { drivers::framebuffer::test_hold(); }
    if has("console") { crate::console_test_hold(); }
    if has("heap") { mm::slab::test_hold(); mm::buddy::test_hold(); }
    if has("irqoff") || has("irqmask") {
        #[cfg(target_arch = "aarch64")]
        if has("irqoff") { unsafe { core::arch::asm!("msr daifset, #0xd", options(nomem, nostack)); } }
        unsafe {
            #[cfg(target_arch = "x86_64")]
            core::arch::asm!("cli", options(nomem, nostack));
            #[cfg(target_arch = "aarch64")]
            core::arch::asm!("msr daifset, #2", options(nomem, nostack));
        }
        HELD.store(true, Ordering::Release);
        loop { core::hint::spin_loop(); }
    }
    HELD.store(true, Ordering::Release);
    // Interrupts on: the aarch64 stop is an SGI, and with them masked a real
    // holder would have released its lock before taking it.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("sti", options(nomem, nostack));
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("msr daifclr, #2", options(nomem, nostack));
    }
    loop { core::hint::spin_loop(); }
}

/// Right before the other CPUs are stopped: have the locks taken now.
pub fn go() {
    let cpu = READY.load(Ordering::Acquire);
    if cpu == 0 || cpu == unsafe { sched::cpu_id() } + 1 { return; }
    GO.store(true, Ordering::Release);
    let t0 = sched::monotonic_ns();
    while !HELD.load(Ordering::Acquire) && sched::monotonic_ns().saturating_sub(t0) < 1_000_000_000 {
        core::hint::spin_loop();
    }
}

/// `panic`: the stop has been sent to every other CPU.
static SENT: AtomicBool = AtomicBool::new(false);
pub fn stop_sent() { SENT.store(true, Ordering::Release); }

/// `panic`: called by a panicking CPU between naming itself and stopping the
/// others. The holder waits here for the stop that the reboot sends it.
pub fn panic_published() {
    if READY.load(Ordering::Acquire) != unsafe { sched::cpu_id() } + 1 { return; }
    HELD.store(true, Ordering::Release);
    let t0 = sched::monotonic_ns();
    while !SENT.load(Ordering::Acquire) && sched::monotonic_ns().saturating_sub(t0) < 1_000_000_000 {
        core::hint::spin_loop();
    }
    sched::kthread::udelay(1000); // the NMI itself may still be on its way
}

/// Say on the UART alone (`KERNEL_FB` and the GPU may be held) that the locks are held. Only once line staging is off.
/// Best after the stop: nothing takes turns on the UART then, and the bytes of another CPU landed inside this line.
/// Before a kexec the others still run, so the console lock is taken; the wait for it is bounded, as the holder may have it.
pub fn report() {
    let cpu = READY.load(Ordering::Acquire);
    if cpu == 0 { return; }
    let put = |s: &str| for &b in s.as_bytes() { unsafe { crate::serial_write_byte_direct(b); } };
    crate::with_console_lock(|| {
        put("[STOPTEST] cpu");
        put(core::str::from_utf8(&[b'0' + ((cpu - 1) / 10) as u8, b'0' + ((cpu - 1) % 10) as u8]).unwrap_or("?"));
        put(if HELD.load(Ordering::Acquire) { " holds " } else { " did NOT take " });
        put(list().unwrap_or(""));
        put("\n");
    });
}
