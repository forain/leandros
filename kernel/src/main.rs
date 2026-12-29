//! Leandros kernel entry point.

#![no_std]
#![no_main]

extern crate alloc;

mod buildtag;
mod init;
#[cfg(feature = "drv-i2c-chardev")]
mod i2c_dev;
mod kmod;
#[cfg(feature = "drv-usb-devio")]
mod usbfs_builtin;
mod kvm_slot;
#[cfg(all(target_arch = "aarch64", any(feature = "drv-kvm", feature = "mod-kvm")))]
mod kvm_gicdt;
mod klog;
mod klogpos;
mod keptlog;
mod kmsg;
mod iostat;
mod hungtask;
mod hb;
mod softdog;
#[cfg(target_arch = "x86_64")]
mod lappower;
mod thermal_glue;
#[cfg(all(target_arch = "x86_64", any(feature = "drv-acpi-thermal", feature = "mod-acpi-thermal")))]
mod thermal_acpi;
#[cfg(all(target_arch = "x86_64", any(feature = "drv-intel-rapl", feature = "mod-intel-rapl")))]
mod powercap_rapl;
mod power;
mod stoptest;
mod pm;
mod pm2;
#[cfg(target_arch = "x86_64")]
mod pm_s3;
mod kexec;
#[cfg(target_arch = "x86_64")]
mod direct_hhdm;
mod netwatch;
mod tryboot;
mod f2fsfs;
mod fstype;
mod fsdetach;
mod loopdisk;
mod syscall;
mod vdso;
mod timex;
mod bpf;
mod seccomp_fd;
mod mem;
mod firmware;
mod ktest;
mod pauses;

// Physical MMIO address of the PL011 the entry stub's EARLY_PUTC markers write
// to, mirroring `arch_aarch64::uart::BASE`. Emitted as an absolute assembler
// symbol ahead of the stub so the stub itself needs no cfg of its own.
//
// The markers run with the MMU off (physical addressing) and again immediately
// after it comes on, where the identity half of `early_pgtables` covers them —
// which is why the entry stub maps the BCM2712 MMIO blocks itself rather than
// waiting for `paging::map_4k`.
// EARLY_LOWMEM_DESC is the block descriptor the entry stub installs for
// physical 0..1GiB. 0x701 is Normal memory, 0x705 is Device (MAIR index 1) --
// the two differ only in the attribute index at bits [4:2]. QEMU virt has
// nothing but MMIO down there, so Device is right; a Pi has ordinary RAM there
// and now runs the kernel image itself from it, where Device would be fatal:
// instruction fetch from a Device mapping is not architecturally permitted.
//
#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
core::arch::global_asm!(
    ".set EARLY_UART_BASE, 0x107D001000",
    ".set EARLY_LOWMEM_DESC, 0x701",   // RAM: the kernel itself lives at 0x200000
);
#[cfg(all(target_arch = "aarch64", feature = "raspi4b"))]
core::arch::global_asm!(
    ".set EARLY_UART_BASE, 0xFE201000",
    ".set EARLY_LOWMEM_DESC, 0x705",   // BCM2711 peripherals
);
#[cfg(all(target_arch = "aarch64", not(any(feature = "rpi5", feature = "raspi4b"))))]
core::arch::global_asm!(
    ".set EARLY_UART_BASE, 0x09000000",
    ".set EARLY_LOWMEM_DESC, 0x705",   // QEMU virt: 0..1GiB is all MMIO
);
// KVM_VHE selects the entry behaviour at EL2 (entry_aarch64.s): 0 = drop to EL1
// (the only behaviour of a default build), 1 = stay at EL2 with VHE when the
// CPU has it (Kconfig KVM_HOST / feature drv-kvm-host).
#[cfg(all(target_arch = "aarch64", feature = "drv-kvm-host"))]
core::arch::global_asm!(".equ KVM_VHE, 1");
#[cfg(all(target_arch = "aarch64", not(feature = "drv-kvm-host")))]
core::arch::global_asm!(".equ KVM_VHE, 0");
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(include_str!("entry_aarch64.s"));
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(include_str!("entry_x86_64.s"));

#[repr(C, align(4096))]
pub struct PageAligned<const N: usize>([u8; N]);

/// The boot CPU's stack for its whole life (kernel_main -> init -> the
/// scheduler loop and every IRQ taken on it). It was 64 KiB and overflowed
/// (lane cmdlinegarb, 2026-12-08): the stack ran 3.3 KiB below its start into
/// the statics laid out before it, the timer IRQ's frames overwrote
/// BOOT_CMDLINE (/proc/cmdline showed kernel pointers in 1 boot in 3) and
/// whatever else sits there. Keep it in step with the two entry stubs
/// (`entry_aarch64.s`, `entry_x86_64.s`: size added to the symbol).
pub const EARLY_STACK_SIZE: usize = 0x40000;
/// One page below the stack that `early_stack_guard_install` unmaps. The
/// whole block is `EARLY_STACK_TOTAL` bytes and the entry stubs start `sp` at
/// its end (0x41000, in `entry_aarch64.s` / `entry_x86_64.s` and in the
/// aarch64 vector stubs' guard test).
pub const EARLY_STACK_GUARD: usize = 0x1000;
pub const EARLY_STACK_TOTAL: usize = EARLY_STACK_SIZE + EARLY_STACK_GUARD;
#[no_mangle]
pub static mut EARLY_STACK: PageAligned<0x41000> = PageAligned([0u8; 0x41000]);

/// Lowest usable byte of the boot stack (just above the guard page).
#[inline]
fn early_stack_lo() -> usize { core::ptr::addr_of!(EARLY_STACK) as usize + EARLY_STACK_GUARD }

/// Unmap the guard page below the boot stack, so that an overflow faults
/// instead of running into the statics laid out before it. Needs the kernel
/// image mapped with 4 KiB pages at this spot (Limine does; a large-page
/// direct-boot image does not, and is reported as unguarded). BSP only, before
/// any other CPU is up.
pub fn early_stack_guard_install() {
    let g = core::ptr::addr_of!(EARLY_STACK) as usize;
    if mm::paging::unmap_image_guard(g) {
        mm::kstack::set_early_guard(g, EARLY_STACK_GUARD);
        serial_print_str("[KERN] boot CPU stack guard page installed\n");
    } else {
        serial_print_str("[KERN] boot CPU stack guard page NOT installed (image not mapped with 4 KiB pages)\n");
    }
}

/// Fill the unused part of `EARLY_STACK` with a pattern (first thing in
/// `kernel_main`), so `early_stack_report` can say how deep the boot CPU's
/// stack ever went.
fn early_stack_paint() {
    const PAT: u8 = 0xA5;
    let base = early_stack_lo();
    let probe = 0u8;
    let sp = core::ptr::addr_of!(probe) as usize;
    if sp <= base || sp > base + EARLY_STACK_SIZE { return; } // not on it (kexec/other entry)
    let end = sp.saturating_sub(1024);
    let mut a = base;
    while a < end { unsafe { core::ptr::write_volatile(a as *mut u8, PAT); } a += 1; }
}

/// Bytes of the boot stack ever used (the paint is gone below that).
pub fn early_stack_depth() -> usize {
    let base = early_stack_lo();
    let mut a = base;
    while a < base + EARLY_STACK_SIZE && unsafe { core::ptr::read_volatile(a as *const u8) } == 0xA5 { a += 1; }
    base + EARLY_STACK_SIZE - a
}

/// Extra lines of `/proc/kstackstat`: the boot CPU's static stack and (x86_64) the IST stacks.
fn kstack_extra_render(out: &mut alloc::string::String) {
    use core::fmt::Write;
    let _ = writeln!(out, "boot_stack_size {}", EARLY_STACK_SIZE);
    let _ = writeln!(out, "boot_stack_max_depth {}", early_stack_depth());
    #[cfg(target_arch = "x86_64")]
    {
        let (d, n, m) = arch_x86_64::gdt::ist_max_depths();
        let _ = writeln!(out, "ist_df_max_depth {}", d);
        let _ = writeln!(out, "ist_nmi_max_depth {}", n);
        let _ = writeln!(out, "ist_mc_max_depth {}", m);
    }
}

/// Log the boot CPU stack's high-water mark once the scheduler is about to
/// start; a warning at more than half of it, so a regrowth is seen long before
/// it reaches the guard again.
pub fn early_stack_report() {
    let base = early_stack_lo();
    let mut a = base;
    // The lowest byte that is no longer the paint is the deepest use.
    while a < base + EARLY_STACK_SIZE && unsafe { core::ptr::read_volatile(a as *const u8) } == 0xA5 { a += 1; }
    let used = base + EARLY_STACK_SIZE - a;
    if a == base { serial_print_str("[KERN] WARNING: boot CPU stack hit its limit (EARLY_STACK overflowed)\n"); return; }
    if used > EARLY_STACK_SIZE / 2 {
        serial_print_str(&alloc::format!("[KERN] WARNING: boot CPU stack used {} of {} bytes\n", used, EARLY_STACK_SIZE));
    } else {
        serial_print_str(&alloc::format!("[KERN] boot CPU stack high-water {} of {} bytes\n", used, EARLY_STACK_SIZE));
    }
}

/// Set to 1 by the aarch64 entry stub when the kernel was entered at EL2.
/// Read by arch-aarch64's PSCI code to pick the HVC vs SMC conduit.
/// Placed in .data explicitly: it is written before the BSS-zero loop runs.
#[cfg(target_arch = "aarch64")]
#[no_mangle]
#[used]
#[link_section = ".data"]
pub static mut boot_entered_el2: u64 = 0;

/// Set to 1 by the BSP's EL2 -> EL1 drop (entry_aarch64.s) once the EL2
/// hypervisor stub is VBAR_EL2 (arch/aarch64/src/el2stub.s). Boot-time
/// knowledge for kexec; never probed. .data for the same reason as above.
#[cfg(target_arch = "aarch64")]
#[no_mangle]
#[used]
#[link_section = ".data"]
pub static mut el2_stub_present: u64 = 0;

#[no_mangle]
pub static mut early_pgtables: PageAligned<32768> = PageAligned([0u8; 32768]);

#[global_allocator]
static ALLOCATOR: mm::slab::SlabAllocator = mm::slab::SlabAllocator;

// ── Limine Revision 6 Requests ───────────────────────────────────────────────

#[used]
#[link_section = ".limine_reqs"]
static BASE_REVISION: limine::BaseRevision = limine::BaseRevision::with_revision(6);

#[used]
#[link_section = ".limine_reqs_start"]
static START_MARKER: limine::RequestsStartMarker = limine::RequestsStartMarker::new();

#[used]
#[link_section = ".limine_reqs_end"]
static END_MARKER: limine::RequestsEndMarker = limine::RequestsEndMarker::new();

#[used]
#[link_section = ".limine_reqs"]
static HHDM_REQUEST: limine::request::HhdmRequest = limine::request::HhdmRequest::new();

#[used]
#[link_section = ".limine_reqs"]
static MEMMAP_REQUEST: limine::request::MemmapRequest = limine::request::MemmapRequest::new();

#[used]
#[no_mangle]
#[link_section = ".limine_reqs"]
pub static FRAMEBUFFER_REQUEST: limine::request::FramebufferRequest = limine::request::FramebufferRequest::new();

#[used]
#[link_section = ".limine_reqs"]
static MODULE_REQUEST: limine::request::ModulesRequest = limine::request::ModulesRequest::new();

#[used]
#[link_section = ".limine_reqs"]
static SMBIOS_REQUEST: limine::request::SmbiosRequest = limine::request::SmbiosRequest::new();

#[used]
#[link_section = ".limine_reqs"]
static RSDP_REQUEST: limine::request::RsdpRequest = limine::request::RsdpRequest::new();

#[used]
#[no_mangle]
#[link_section = ".limine_reqs"]
pub static KERNEL_ADDR_REQUEST: limine::request::ExecutableAddressRequest = limine::request::ExecutableAddressRequest::new();

#[used]
#[link_section = ".limine_reqs"]
static DTB_REQUEST: limine::request::DtbRequest = limine::request::DtbRequest::new();

/// The `cmdline:` of the Limine boot entry (`root=` is read from it).
#[used]
#[link_section = ".limine_reqs"]
static CMDLINE_REQUEST: limine::request::ExecutableCmdlineRequest =
    limine::request::ExecutableCmdlineRequest::new();

/// Where the kernel file itself was loaded from: its disk's MBR signature or
/// GPT GUID breaks `/dev/root` ties in favour of the disk we booted from.
#[used]
#[link_section = ".limine_reqs"]
static EXEC_FILE_REQUEST: limine::request::ExecutableFileRequest =
    limine::request::ExecutableFileRequest::new();

/// Copies of the two responses above, taken in `kernel_main` before the
/// bootloader-reclaimable memory they live in can be reused. Written once,
/// before any other CPU or thread runs; read-only afterwards.
static mut BOOT_CMDLINE: [u8; boot::COMMAND_LINE_SIZE] = [0; boot::COMMAND_LINE_SIZE];
/// `(kept, total)` bytes when the command line was cut at `COMMAND_LINE_SIZE`.
static CMDLINE_TRUNC: [core::sync::atomic::AtomicUsize; 2] = [core::sync::atomic::AtomicUsize::new(0), core::sync::atomic::AtomicUsize::new(0)];
static BOOT_CMDLINE_LEN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static mut BOOT_DISK: Option<drivers::blkdev::BootDisk> = None;

static BOOT_CMDLINE_SCRUBBED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Copy `src` into `BOOT_CMDLINE` without its secret knobs (`wifi.psk=...`,
/// see `cmdline_redact::is_secret_key`): their values are parked in
/// `drivers::cmdline_secrets` for the one consumer that asks by name, so no
/// copy of the command line (/proc/cmdline, console/klog echo, kexec
/// `--reuse-cmdline`, driver copies) ever holds them. Whitespace runs
/// collapse to one space. Called once, before any other CPU or thread runs.
fn store_scrubbed_cmdline(src: &[u8]) {
    // Direct boot: the boot parser may already have cut the line; its full length is recorded.
    let total = src.len().max(boot::cmdline_src_len());
    let src = &src[..src.len().min(boot::CMDLINE_MAX)];
    let s = match core::str::from_utf8(src) { Ok(s) => s, Err(e) => unsafe { core::str::from_utf8_unchecked(&src[..e.valid_up_to()]) } };
    let dst = unsafe { &mut *core::ptr::addr_of_mut!(BOOT_CMDLINE) };
    let mut n = 0;
    let mut cut = false;
    for tok in s.split_ascii_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            if !v.is_empty() && vfs_server::cmdline_redact::is_secret_key(k) {
                let _ = drivers::cmdline_secrets::stash(k.as_bytes(), v.as_bytes());
                continue;
            }
        }
        let need = if n != 0 { tok.len() + 1 } else { tok.len() };
        if n + need > boot::CMDLINE_MAX { cut = true; break; }
        if n != 0 { dst[n] = b' '; n += 1; }
        dst[n..n + tok.len()].copy_from_slice(tok.as_bytes());
        n += tok.len();
    }
    if cut || total > boot::CMDLINE_MAX {
        CMDLINE_TRUNC[0].store(n, core::sync::atomic::Ordering::Relaxed);
        CMDLINE_TRUNC[1].store(total, core::sync::atomic::Ordering::Relaxed);
    }
    BOOT_CMDLINE_LEN.store(n, core::sync::atomic::Ordering::Release);
    BOOT_CMDLINE_SCRUBBED.store(true, core::sync::atomic::Ordering::Release);
}

/// Log `cmdline truncated at N of M bytes` if the bootloader's command line
/// did not fit `boot::COMMAND_LINE_SIZE`. Call once the console is up.
pub fn warn_cmdline_truncated() {
    let total = CMDLINE_TRUNC[1].load(core::sync::atomic::Ordering::Relaxed);
    if total == 0 { return; }
    let kept = CMDLINE_TRUNC[0].load(core::sync::atomic::Ordering::Relaxed);
    serial_print_str(&alloc::format!("[KERN] WARNING: cmdline truncated at {} of {} bytes (limit {}): later knobs are lost\n", kept, total, boot::COMMAND_LINE_SIZE - 1));
}

/// The bootloader's kernel command line (secret knobs removed).
pub fn boot_cmdline() -> Option<&'static str> {
    if !BOOT_CMDLINE_SCRUBBED.load(core::sync::atomic::Ordering::Acquire) {
        // Direct boot (no Limine): the DTB `bootargs` / multiboot2 / PVH command
        // line the boot parser copied into its own static buffer.
        let raw = unsafe { (*core::ptr::addr_of!(BOOT_INFO)).cmdline() }?;
        store_scrubbed_cmdline(raw.as_bytes());
    }
    let n = BOOT_CMDLINE_LEN.load(core::sync::atomic::Ordering::Acquire);
    let bytes = unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(BOOT_CMDLINE) as *const u8, n) };
    core::str::from_utf8(bytes).ok()
}

/// Identity of the disk the kernel was loaded from, when Limine reported one.
pub fn boot_disk() -> Option<drivers::blkdev::BootDisk> {
    unsafe { *core::ptr::addr_of!(BOOT_DISK) }
}

/// SMBIOS identity strings (`/sys/class/dmi/id`): read the tables Limine points at while the HHDM is
/// still the loader's. A range Limine's map leaves unmapped (reserved/bad) is never dereferenced.
fn capture_dmi() {
    let (Some(r), Some(h)) = (SMBIOS_REQUEST.response(), HHDM_REQUEST.response()) else {
        serial_print_str("[dmi] no SMBIOS entry point from the bootloader\n");
        return;
    };
    let hhdm = h.offset;
    // Base revision >= 5 reports virtual (HHDM) addresses, earlier ones physical.
    let norm = |p: *const ()| { let a = p as u64; if a != 0 && hhdm != 0 && a >= hhdm { a - hhdm } else { a } };
    let (e32, e64) = (norm(r.entry_32), norm(r.entry_64));
    let entries = match MEMMAP_REQUEST.response() { Some(m) => m.entries(), None => return };
    let mapped = |p: u64, len: usize| {
        let end = p.saturating_add(len as u64);
        entries.iter().any(|e| e.type_ != 1 && e.type_ != 4 && p >= e.base && end <= e.base.saturating_add(e.length))
    };
    let to_virt = |p: u64, len: usize| -> Option<u64> {
        if p == 0 || len == 0 || !mapped(p, len) { return None; }
        // x86: confirm every page is present in the live tables (a fault here is a silent reset).
        #[cfg(target_arch = "x86_64")]
        {
            let mut a = (hhdm + p) & !0xFFF;
            let end = hhdm + p + len as u64;
            while a < end {
                if arch_x86_64::early_idt::walk(a).page == 0 { return None; }
                a += 4096;
            }
        }
        Some(hhdm + p)
    };
    unsafe { boot::dmi::init(e32, e64, &to_virt); }
    match boot::dmi::get() {
        Some(d) => { serial_print_str("[dmi] SMBIOS "); print_number((d.ver >> 8) as u32); serial_print_str("."); print_number((d.ver & 0xff) as u32); serial_print_str(" identity read\n"); }
        None => serial_print_str("[dmi] SMBIOS tables not readable (unmapped or malformed)\n"),
    }
}

fn capture_boot_identity() {
    if let Some(r) = CMDLINE_REQUEST.response() {
        let c = r.cmdline().as_bytes();
        if !c.is_empty() { store_scrubbed_cmdline(c); }
    }
    if let Some(r) = EXEC_FILE_REQUEST.response() {
        // Read `struct limine_file` at the protocol's own offsets rather than
        // through `limine::file::File`: limine 0.6.3 leaves out the `unused`
        // and `tftp_port` words (so its `mbr_disk_id` is really `tftp_port`,
        // always 0) and its `Uuid` is not `repr(C)` (the GUID comes back
        // scrambled). Verified against a raw dump of Limine 11.4.1's response
        // on a QEMU USB stick, 2026-10-05.
        //   40 media_type u32 | 44 unused | 48 tftp_ip | 52 tftp_port
        //   56 partition_index u32 | 60 mbr_disk_id u32
        //   64 gpt_disk_uuid [16] (on-disk byte order) | 80 gpt_part_uuid | 96 part_uuid
        let p = r.executable_file() as *const _ as *const u8;
        let rd32 = |off: usize| unsafe { core::ptr::read_unaligned(p.add(off) as *const u32) };
        let media_type = rd32(40);
        let mbr_disk_id = rd32(60);
        let mut guid = [0u8; 16];
        unsafe { core::ptr::copy_nonoverlapping(p.add(64), guid.as_mut_ptr(), 16); }
        if media_type == limine::file::LIMINE_MEDIA_TYPE_GENERIC {
            let disk = if guid != [0u8; 16] {
                Some(drivers::blkdev::BootDisk::Gpt(guid))
            } else if mbr_disk_id != 0 {
                Some(drivers::blkdev::BootDisk::Mbr(mbr_disk_id))
            } else {
                None
            };
            unsafe { *core::ptr::addr_of_mut!(BOOT_DISK) = disk; }
        }
    }
}

use core::sync::atomic::{AtomicUsize, Ordering};

pub static BOOT_INFO_PTR: AtomicUsize = AtomicUsize::new(0);
static mut BOOT_INFO: boot::BootInfo = boot::BootInfo {
    memory_map:          core::ptr::null(),
    memory_map_len:      0,
    framebuffer_base:    0,
    framebuffer_width:   0,
    framebuffer_height:  0,
    framebuffer_pitch:   0,
    framebuffer_size:    0,
    rsdp_addr:           0,
    uart_base:           0,
    pci_ecam_base:       0,
    initrd_base:         0,
    initrd_size:         0,
    hhdm_offset:         0,
    cmdline_ptr:         0,
    cmdline_len:         0,
    efi_system_table:    0,
};


extern "C" {
    pub fn arch_flush_cache_range(addr: usize, len: usize);
}

#[no_mangle]
pub static KERNEL_CONSOLE_ENABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

#[no_mangle]
pub extern "C" fn serial_write_byte(b: u8) {
    klog::push(b);
    // Always write to serial, it's fast and safe
    #[cfg(target_arch = "x86_64")]
    unsafe { arch_x86_64::putc(b); }
    #[cfg(target_arch = "aarch64")]
    unsafe { arch_aarch64::uart::putc(b); }
    console_mirror_byte(b);
}

/// `serial_write_byte` for a byte already recorded in the klog ring (a staged
/// kernel line, pushed whole when it was queued).
fn serial_write_byte_noklog(b: u8) {
    unsafe { uart_putc_ctx(b) };
    console_mirror_byte(b);
}

/// One UART byte for the staged/urgent console writers. Task context (staging
/// on, so not boot or panic, and not inside an interrupt handler) takes the
/// PATIENT putc: a burst of kernel lines (`pci::serial_debug` test verdicts and
/// diagnostics all land here through the outbox drain) used to hit the 5 ms
/// IRQ-context bound under host back-pressure, latch TX_WEDGED and lose the
/// rest of the burst, `[... PASS]` lines included (lane conburst; same cure as
/// ktest `log()`). Interrupt handlers, boot and the panic path keep the
/// non-blocking `putc`.
#[inline]
unsafe fn uart_putc_ctx(b: u8) {
    let patient = STAGING_ON.load(core::sync::atomic::Ordering::Relaxed)
        && !sched::irqctx::in_interrupt();
    #[cfg(target_arch = "x86_64")]
    { if patient { arch_x86_64::putc_patient(b) } else { arch_x86_64::putc(b) } }
    #[cfg(target_arch = "aarch64")]
    { if patient { arch_aarch64::uart::putc_patient(b) } else { arch_aarch64::uart::putc(b) } }
}

/// `serial_write_byte_direct` (UART only) for a byte already in the klog ring.
unsafe fn serial_write_byte_direct_noklog(b: u8) {
    uart_putc_ctx(b);
}

/// `serial_write_byte` for process context only (user console writes): waits
/// out host back-pressure on the UART for up to 200 ms instead of 5-10 ms
/// before dropping bytes. See `arch_x86_64::putc_patient`. The caller records
/// the bytes in the klog ring (one run per write, `serial_write_raw`).
fn serial_write_byte_patient_noklog(b: u8) {
    #[cfg(target_arch = "x86_64")]
    unsafe { arch_x86_64::putc_patient(b); }
    #[cfg(target_arch = "aarch64")]
    unsafe { arch_aarch64::uart::putc_patient(b); }
    console_mirror_byte(b);
}

/// The VT / framebuffer half of a console byte.
fn console_mirror_byte(b: u8) {
    // Mirror every console byte into the active VT's screen buffer before the
    // enabled gate below: an off-screen VT must keep accumulating its text, or
    // switching to it later shows a stale screen.
    tty_server::vt::console_out(b);

    if !KERNEL_CONSOLE_ENABLED.load(core::sync::atomic::Ordering::Relaxed) {
        return;
    }
    // The console is the session on VT 1. While another VT is on screen its
    // own session draws there (`kernel_vt_fb_write`), and console bytes only
    // reach VT 1's text plane, mirrored above, for the switch back.
    if !tty_server::vt::console_on_screen() {
        return;
    }

    // Re-entrancy guard to avoid deadlocks/character loss
    let in_write = &FB_IN_WRITE;

    if !in_write.swap(true, core::sync::atomic::Ordering::SeqCst) {
        drivers::framebuffer::fb_putc(b);
        // Flushing here is what keeps a lone character — a shell prompt, a
        // keystroke echo — visible without waiting for a newline. It is NOT
        // cheap: each call is two synchronous virtqueue round-trips to the host.
        // Callers that already hold a whole buffer take a
        // `framebuffer::FlushBatch` so this collapses to one flush per write()
        // instead of one per byte; see `serial_print` and `serial_write_raw`.
        // On x86 the framebuffer is a host-visible linear surface and fb_flush
        // is a no-op.
        drivers::framebuffer::fb_flush();
        in_write.store(false, core::sync::atomic::Ordering::SeqCst);
    }
}

/// Held while one writer drives `fb_putc`: the console's byte writer (any
/// context, which skips drawing rather than wait) or a VT text session
/// (`kernel_vt_fb_write`, task context, which waits).
static FB_IN_WRITE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Draw a VT text session's output (see "Text sessions" in
/// `servers/tty/src/vt.rs`) through the framebuffer console's VT emulator and
/// flush once. Task context only. A no-op while the console is gated off — a
/// DRM client holds the scanout, or the VT is in `KD_GRAPHICS`.
#[no_mangle]
pub extern "C" fn kernel_vt_fb_write(p: *const u8, len: usize) {
    use core::sync::atomic::Ordering;
    if p.is_null() || len == 0 { return; }
    if !KERNEL_CONSOLE_ENABLED.load(Ordering::Relaxed) { return; }
    let mut spins = 0u32;
    if sched::lockdep::on() { sched::lockdep::acquire_handrolled(&FB_IN_WRITE as *const _ as usize, true); }
    while FB_IN_WRITE.swap(true, Ordering::SeqCst) {
        // Only ever held for one byte by the console path, or one write by a
        // session; bounded so a wedged holder costs a missed paint (the
        // mirror still has the text), never a hung writer.
        spins += 1;
        if spins > (1 << 24) { sched::lockdep::release(&FB_IN_WRITE as *const _ as usize); return; }
        core::hint::spin_loop();
    }
    {
        let _batch = drivers::framebuffer::FlushBatch::new();
        for i in 0..len {
            drivers::framebuffer::fb_putc(unsafe { *p.add(i) });
        }
    }
    if sched::lockdep::on() { sched::lockdep::release(&FB_IN_WRITE as *const _ as usize); }
    FB_IN_WRITE.store(false, Ordering::SeqCst);
}

/// Direct serial write bypassing the framebuffer to avoid recursion.
#[no_mangle]
pub unsafe extern "C" fn serial_write_byte_direct(b: u8) {
    klog::push(b);
    // Early framebuffer text (earlyfb.log=1 / earlyfb.memmap=1): until the
    // console starts, every early serial byte is also drawn on screen.
    if boot::earlyfb::tee_on() { boot::earlyfb::putc(b); }
    #[cfg(target_arch = "x86_64")]
    arch_x86_64::putc(b);
    #[cfg(target_arch = "aarch64")]
    arch_aarch64::uart::putc(b);
}

#[no_mangle]
pub unsafe extern "C" fn arch_serial_putc(c: u8) {
    note_line_route(true, c != b'\n');
    match stage_cpu() {
        Some(cpu) => stage_bytes(cpu, &[c], true),
        None => serial_write_byte_direct(c),
    }
}

/// `arch_serial_putc` for a whole string: a line in it is not split by other writers (`sched::conline`).
#[no_mangle]
pub unsafe extern "C" fn arch_serial_write(s: *const u8, len: usize) {
    let bytes = core::slice::from_raw_parts(s, len);
    let Some(&last) = bytes.last() else { return };
    note_line_route(true, last != b'\n');
    match stage_cpu() {
        Some(cpu) => stage_bytes(cpu, bytes, true),
        None => for &b in bytes { serial_write_byte_direct(b) },
    }
}

/// One console byte for `sched::wedge`: the UART data register after a
/// bounded FIFO wait, with no klog, stage, lock or framebuffer on the way.
#[no_mangle]
pub unsafe extern "C" fn arch_wedge_putc(c: u8) {
    #[cfg(target_arch = "x86_64")]
    arch_x86_64::putc_dump(c);
    #[cfg(target_arch = "aarch64")]
    arch_aarch64::uart::putc_dump(c);
}

/// Serial write for the Ctrl-T task dump only (`sched::dump_tasks`) — see
/// `arch_x86_64::putc_dump` / `arch_aarch64::uart::putc_dump` for why this
/// bypasses the sticky TX_WEDGED drop latch that `arch_serial_putc` uses.
#[no_mangle]
pub unsafe extern "C" fn arch_serial_putc_dump(c: u8) {
    klog::push(c);
    #[cfg(target_arch = "x86_64")]
    arch_x86_64::putc_dump(c);
    #[cfg(target_arch = "aarch64")]
    arch_aarch64::uart::putc_dump(c);
}

// -- Numbers follow their line's route ----------------------------------------
//
// A diagnostic line is assembled from pieces: labels through either
// `arch_serial_putc` (UART only, never mirrored to the framebuffer/VT) or
// `serial_print`/`serial_print_str` (UART + framebuffer), and numbers through
// `print_number`/`print_hex`. The numbers used to ALWAYS go to the
// framebuffer, so a line whose labels were UART-only reached the screen as
// bare digits with no separators and no newline. On the first real-hardware
// boot (2026-10-07) that filled the console after `login:` with
// `120000320000...13020000330200001...`: the stall watchdog's
// `[WDOG] cpu{1,3} took no timer tick for ~{2,12,...,302} s ... pid=0 ...
// preempt_disable=0 local_ticks=0 (seen from cpu0)` every 10 s with its
// labels stripped, which looked exactly like phantom keyboard input echoed
// by login. Now a number goes wherever the most recent label on this CPU
// went.
static LINE_DIRECT: [core::sync::atomic::AtomicBool; sched::MAX_CPUS] =
    [const { core::sync::atomic::AtomicBool::new(false) }; sched::MAX_CPUS];

#[inline]
fn line_slot() -> usize { stage_cpu().unwrap_or(0) }

/// A label was just written: `direct` = UART-only; `open` = the line goes on
/// (no newline yet).
#[inline]
fn note_line_route(direct: bool, open: bool) {
    LINE_DIRECT[line_slot()].store(direct && open, core::sync::atomic::Ordering::Relaxed);
}

/// Number bytes: UART-only when this CPU's current line is.
fn number_bytes(bytes: &[u8]) {
    if LINE_DIRECT[line_slot()].load(core::sync::atomic::Ordering::Relaxed) {
        match stage_cpu() {
            Some(cpu) => stage_bytes(cpu, bytes, true),
            None => for &b in bytes { unsafe { serial_write_byte_direct(b) } },
        }
    } else {
        console_diag_bytes(bytes);
    }
}

#[no_mangle]
pub extern "C" fn print_number(n: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    let mut num = n;
    loop { i -= 1; buf[i] = b'0' + (num % 10) as u8; num /= 10; if num == 0 { break; } }
    number_bytes(&buf[i..]);
}

#[no_mangle]
pub extern "C" fn print_hex(n: usize) {
    let digits = b"0123456789ABCDEF";
    let mut buf = [0u8; 16];
    for i in 0..16 { buf[i] = digits[(n >> ((15 - i) * 4)) & 0xF]; }
    number_bytes(&buf);
}

// ── Line-atomic kernel diagnostics ───────────────────────────────────────────
//
// THE SPLICE THIS CLOSES. Kernel diagnostic lines are assembled piecewise —
// `[FORK] tgid=` via `arch_serial_putc`, the number via `print_number`, the
// next label, ... — and none of those pieces took `CONSOLE_OUT_LOCK`; whole
// strings that did take it gave up after a spin budget and printed anyway.
// Userspace console writes hold the lock for as long as their bytes take to
// reach the UART and the framebuffer, which on HVF/KVM (one MMIO exit per
// byte, plus the virtio-gpu flush) is milliseconds for a shell prompt. So a
// kernel line from another vCPU spliced itself character by character into
// it. Measured (lane seriallogin, 2026-10-01) in the boot window where greetd
// forks cosmic-comp and virtio-gpu initialises: login's "Password: " or
// brush's "brush-0.5# " prompt came out as e.g. `[FOPRasKs]wo rtdg: id=4`
// on 7 of 30 x86_64/KVM boots and 1 of 30 aarch64/HVF boots (some kernel
// line was spliced into user output on 22/30 and 13/30). No input byte
// was lost in any of them (the serial login and a probe command succeeded on
// every boot); a serial harness that waits for a prompt (driver.py `login`,
// the soak loops) just never saw it, timed out, and typed its next line into
// the wrong prompt — which is what had been read as "the password bytes
// vanish".
//
// THE FIX. Each CPU assembles its diagnostic bytes into a line (`STAGES`);
// a finished line goes into one FIFO `OUTBOX`, and the outbox is written to
// the UART only by whoever holds `CONSOLE_OUT_LOCK`, taken with `try_lock`,
// never waited for. A kernel line therefore lands between two user writes,
// never inside one, and nothing in interrupt context ever spins on the lock.
// Whoever releases the lock — a user write (`console_write_user`) or a
// drainer — re-checks the outbox afterwards, so a line queued while the lock
// was busy goes out as soon as it is free. Staging starts once the scheduler
// runs (per-CPU ids are valid) and stops for good on panic, which writes out
// everything still queued without the lock.
extern "C" {
    fn arch_interrupt_save() -> usize;
    fn arch_interrupt_restore(flags: usize);
}
/// A kernel line longer than this is cut (rarely: the [fsync] summary with five
/// callers is ~1.1 KB); anything shorter is queued, popped and written whole.
const STAGE_CAP: usize = 2048;
/// Entries moved per pop / stack buffer; a line is written in pieces of this
/// size under one hold of the console lock.
const POP_CAP: usize = 256;
/// Low 8 bits: the byte. `STAGE_DIRECT`: UART only (the `arch_serial_putc`
/// path, which never mirrored to the framebuffer/VT).
const STAGE_DIRECT: u16 = 0x100;
struct Stage { len: usize, buf: [u16; STAGE_CAP] }
static mut STAGES: [Stage; sched::MAX_CPUS] =
    [const { Stage { len: 0, buf: [0; STAGE_CAP] } }; sched::MAX_CPUS];
static STAGING_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Finished lines waiting for the console lock, in order. Locked only with
/// interrupts masked and only for a copy, never across UART I/O.
const OUTBOX_CAP: usize = 8192;
struct Outbox { head: usize, len: usize, buf: [u16; OUTBOX_CAP] }
static OUTBOX: sched::ksync::KSpinLock<Outbox> =
    sched::ksync::KSpinLock::new(Outbox { head: 0, len: 0, buf: [0; OUTBOX_CAP] });
/// Lines written past the lock because the outbox was full (may splice).
pub static OUTBOX_OVERFLOWS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Prefix every staged kernel line with monotonic uptime (Linux dmesg style).
static PRINTK_TIME: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

fn push_stamp(st: &mut Stage, direct: bool) {
    let ns = sched::monotonic_ns();
    let (sec, us) = (ns / 1_000_000_000, (ns / 1000) % 1_000_000);
    let mut t = [b' '; 15];
    t[0] = b'[';
    let mut v = sec;
    let mut i = 5; // seconds right-aligned in t[1..=5]
    loop { t[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 || i == 1 { break; } i -= 1; }
    t[6] = b'.';
    let mut u = us;
    for k in (7..13).rev() { t[k] = b'0' + (u % 10) as u8; u /= 10; }
    t[13] = b']';
    t[14] = b' ';
    for &c in &t { st.buf[st.len] = c as u16 | if direct { STAGE_DIRECT } else { 0 }; st.len += 1; }
}

/// Turn line staging on (BSP, right before it enters the scheduler).
pub fn console_staging_enable() {
    // `abi.lax=0`: an option number no table knows gets Linux's errno instead of 0 (`abi_noop`).
    abi_noop::set_strict(cmdline_knob("abi.lax") == Some("0"));
    // `printk.time=0` turns the "[   12.345678] " line prefix off (default on).
    if cmdline_knob("printk.time").map_or(false, |v| v == "0") {
        PRINTK_TIME.store(false, core::sync::atomic::Ordering::Relaxed);
    }
    // `uart.gapcyc=1` [`uart.gaptest=<us>`]: see `arch_aarch64::uart` (uartgaptest).
    #[cfg(target_arch = "aarch64")]
    if cmdline_knob("uart.gapcyc") == Some("1") {
        let late = cmdline_knob("uart.gaptest").and_then(parse_num).unwrap_or(0);
        if arch_aarch64::uart::gapcyc_enable(late) {
            let d = arch_aarch64::uart::gapcyc_diag();
            serial_print_str(&alloc::format!("[uart] gapcyc: pmcr {:#x} enabled {:#x}, {} cycles per ms\n", d[0], d[1], d[2]));
        } else {
            serial_print_str("[uart] no cycle counter, gapcyc is off\n");
        }
    }
    // `sched.tickcyc=1`: a late timer tick also says how long its CPU executed meanwhile and how long it waited with interrupts
    // open (`sched::wedge::LateTick::ran_ms`, `open_ms`).
    #[cfg(target_arch = "aarch64")]
    if cmdline_knob("sched.tickcyc") == Some("1") {
        arch_aarch64::timer::open_enable();
        match arch_aarch64::uart::tickcyc_enable() {
            Some(r) => serial_print_str(&alloc::format!("[sched] tickcyc: {} cycles per ms\n", r)),
            None => serial_print_str("[sched] tickcyc: no cycle counter, ran_ms is not known\n"),
        }
    }
    STAGING_ON.store(true, core::sync::atomic::Ordering::Release);
}

/// Turn staging off for good and write out everything queued, ignoring the
/// console lock (panic path: its holder may be the thread that panicked).
pub fn console_staging_disable_and_drain() {
    if !STAGING_ON.swap(false, core::sync::atomic::Ordering::AcqRel) { return; }
    let mut out = [0u16; POP_CAP];
    // The outbox lock may be held by this very CPU (a panic inside
    // `stage_bytes`) or by a stopped one — skip the queued lines rather than
    // deadlock the panic. A running CPU holds it for one line's copy only, so
    // wait a moment for it.
    let free = || {
        let t0 = sched::monotonic_ns();
        while OUTBOX.is_locked() {
            if sched::monotonic_ns().saturating_sub(t0) > 10_000_000 { return false; }
            core::hint::spin_loop();
        }
        true
    };
    while free() {
        let n = outbox_pop_line(&mut out);
        if n == 0 { break; }
        write_tagged(&out[..n]);
    }
    let cpu = unsafe { sched::cpu_id() };
    if cpu < sched::MAX_CPUS {
        let f = unsafe { arch_interrupt_save() };
        let st = unsafe { &mut (*core::ptr::addr_of_mut!(STAGES))[cpu] };
        let n = st.len;
        st.len = 0;
        unsafe { arch_interrupt_restore(f) };
        // A partial line was never pushed to the klog ring (that happens per
        // finished line in `stage_bytes`). Staging is off: nobody else
        // touches this stage any more.
        let st = unsafe { &(*core::ptr::addr_of!(STAGES))[cpu] };
        let mut at = 0;
        while at < n {
            let m = (n - at).min(POP_CAP);
            let mut lb = [0u8; POP_CAP];
            for k in 0..m { lb[k] = st.buf[at + k] as u8; }
            klog::push_bytes(&lb[..m]);
            write_tagged(&st.buf[at..at + m]);
            at += m;
        }
    }
}

#[inline]
fn stage_cpu() -> Option<usize> {
    if !STAGING_ON.load(core::sync::atomic::Ordering::Acquire) { return None; }
    let c = unsafe { sched::cpu_id() };
    if c < sched::MAX_CPUS { Some(c) } else { None }
}

/// Append to `cpu`'s stage; every finished line (or a full stage) moves to
/// the outbox, which is then drained if the console lock is free.
fn stage_bytes(cpu: usize, bytes: &[u8], direct: bool) {
    let mut queued = false;
    // IRQs stay off across a line (not per byte): a task preempted between
    // two bytes of a line let another task's bytes land on this CPU's stage
    // mid-line (lane conwriters). Bounded to line granularity: the window is
    // reopened after each '\n' and after every 256 bytes without one, so a
    // huge newline-free write does not hold IRQs off for its whole length.
    let mut f = unsafe { arch_interrupt_save() };
    let mut run = 0usize;
    for &b in bytes {
        let tag = b as u16 | if direct { STAGE_DIRECT } else { 0 };
        let st = unsafe { &mut (*core::ptr::addr_of_mut!(STAGES))[cpu] };
        if st.len == 0 && b != b'\n' && PRINTK_TIME.load(core::sync::atomic::Ordering::Relaxed) {
            push_stamp(st, direct);
        }
        st.buf[st.len] = tag;
        st.len += 1;
        if b == b'\n' || st.len == STAGE_CAP {
            let n = st.len;
            st.len = 0;
            // The whole line goes into the klog ring now, as one run (lane
            // loginhang), whatever happens to it on the UART/screen.
            let mut at = 0;
            while at < n {
                let m = (n - at).min(POP_CAP);
                let mut lb = [0u8; POP_CAP];
                for k in 0..m { lb[k] = st.buf[at + k] as u8; }
                klog::push_bytes(&lb[..m]);
                at += m;
            }
            let mut ob = outbox_lock();
            if ob.len + n <= OUTBOX_CAP {
                for k in 0..n {
                    let at = (ob.head + ob.len) % OUTBOX_CAP;
                    ob.buf[at] = st.buf[k];
                    ob.len += 1;
                }
                queued = true;
            } else {
                // Outbox full: the UART is the bottleneck (a real 16550 at
                // 115200 baud, ~89 us per byte, under the [nvuapi] flood).
                // This line used to be written straight out past the console
                // lock, from several CPUs at once: the byte-by-byte splices
                // of nvrm-boot10.log. Now it is dropped from the UART/screen
                // (it is in the klog ring, i.e. the stick log, already) and
                // counted; the next drain says how many were dropped.
                OUTBOX_OVERFLOWS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                OUTBOX_DROPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
        run += 1;
        if b == b'\n' || run >= 256 {
            unsafe { arch_interrupt_restore(f); f = arch_interrupt_save(); }
            run = 0;
        }
    }
    unsafe { arch_interrupt_restore(f) };
    if queued { console_drain_outbox(); }
}

/// `OUTBOX.lock()` with the wedge spin probe: a CPU stuck behind a stalled
/// holder says so on the raw UART instead of going silent.
#[track_caller]
fn outbox_lock() -> sched::ksync::KSpinGuard<'static, Outbox> {
    let mut sp = sched::wedge::Spin::new();
    loop {
        if let Some(g) = OUTBOX.try_lock() { return g; }
        sp.tick("OUTBOX");
        core::hint::spin_loop();
    }
}

/// Lines dropped from the UART/screen (not from the klog ring) since the last
/// drain reported them.
static OUTBOX_DROPPED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Pop one line (up to and including '\n', or `out.len()` entries) from the
/// outbox. Returns how many entries were copied; 0 when it is empty.
fn outbox_pop_line(out: &mut [u16; POP_CAP]) -> usize {
    let mut ob = outbox_lock();
    let mut n = 0;
    while ob.len > 0 && n < out.len() {
        let x = ob.buf[ob.head];
        ob.head = (ob.head + 1) % OUTBOX_CAP;
        ob.len -= 1;
        out[n] = x;
        n += 1;
        if x & 0xFF == b'\n' as u16 { break; }
    }
    n
}

fn outbox_empty() -> bool {
    OUTBOX.lock().len == 0
}

/// Write staged entries to the UART (and the screen unless `STAGE_DIRECT`).
/// They are already in the klog ring (`stage_bytes` pushed the line whole).
fn write_tagged(e: &[u16]) {
    if e.is_empty() { return; }
    let _batch = drivers::framebuffer::FlushBatch::new();
    // A previous kernel line lost its '\n' on the UART: end it first.
    if UART_LINE_OPEN.load(core::sync::atomic::Ordering::Relaxed) {
        let d = uart_tx_dropped();
        unsafe { serial_write_byte_direct_noklog(b'\n') };
        if uart_tx_dropped() == d {
            UART_LINE_OPEN.store(false, core::sync::atomic::Ordering::Relaxed);
        }
    }
    let last = e.len() - 1;
    for (i, &x) in e.iter().enumerate() {
        let d = if i == last { uart_tx_dropped() } else { 0 };
        if x & STAGE_DIRECT != 0 {
            unsafe { serial_write_byte_direct_noklog(x as u8) };
        } else {
            serial_write_byte_noklog(x as u8);
        }
        if i == last && x as u8 == b'\n' && uart_tx_dropped() != d {
            UART_LINE_OPEN.store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Set when a kernel line's terminating '\n' was dropped by the bounded
/// (`putc`, 5 ms) UART wait under host back-pressure. Kernel bytes may be
/// lost, but a lost '\n' left the UART mid-line and the next user write
/// (`serial_write_raw`, patient) was glued onto the kernel fragment:
/// "[   79.232039] [FORK] tgid=37 shared_pages=1400 private_rw_pa     1\ta"
/// on x86_64/KVM, whose AF_UNIX serial socket takes only ~278 bytes before
/// EAGAIN (a prompt repaint plus one [FORK] line). A serial harness that
/// drops kernel lines then lost the command's first output line (lane
/// x86virgl: coreutils 8/105 empty outputs). The next UART writer ends the
/// line first.
static UART_LINE_OPEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn uart_tx_dropped() -> u64 {
    #[cfg(target_arch = "x86_64")]
    { arch_x86_64::UART_TX_DROPPED.load(core::sync::atomic::Ordering::Relaxed) }
    #[cfg(target_arch = "aarch64")]
    { arch_aarch64::uart::UART_TX_DROPPED.load(core::sync::atomic::Ordering::Relaxed) }
}

/// Print `msg` to the UART, VT 1's text console and the klog ring NOW,
/// bypassing the staged outbox (which may be full and dropping lines when the
/// UART is saturated): waits a bounded time for the console lock, then writes
/// the whole message under it, so it is line-atomic with every other console
/// writer. For rare, must-be-seen reports (the hung-task detector). Task
/// context.
pub fn console_print_urgent(msg: &str) {
    note_line_route(false, false);
    klog::push_bytes(msg.as_bytes());
    with_console_lock(|| {
        let _batch = drivers::framebuffer::FlushBatch::new();
        for &b in msg.as_bytes() { serial_write_byte_noklog(b); }
    });
}

/// Write out queued kernel lines if the console lock is free right now; never
/// waits for it. Call after releasing `CONSOLE_OUT_LOCK` (the re-check that
/// makes a line queued while the lock was held go out promptly).
///
/// BOUNDED (lane fsio): one call writes at most what was queued when it
/// started. Unbounded, the drainer became the slave of every other CPU's
/// producer: on the PC (a real 16550 at 115200 baud, measured 88.9 us/byte
/// from the [nvuapi] line spacing in nvrm-boot6/7.log) a burst of kernel
/// lines from other CPUs kept refilling the outbox faster than the UART
/// emptied it, and the CPU that happened to drain stayed in `putc_within`
/// with IRQs masked for seconds — boot7's NMI sample caught exactly that
/// (`sys_mmap` -> `arch_serial_putc` -> `console_drain_outbox` ->
/// `putc_within`, cpu0 deaf for 2 s). Lines queued after the snapshot are
/// written by the next printer, or at the latest by the iostat task's
/// once-a-second kick.
pub fn console_drain_outbox() {
    let mut out = [0u16; POP_CAP];
    // Lane loginhang: also capped at DRAIN_MAX entries per call (~90 ms of a
    // 115200-baud UART with IRQs masked), not the whole 8 KiB outbox (~0.7 s).
    const DRAIN_MAX: usize = 1024;
    let mut budget = outbox_len().min(DRAIN_MAX);
    loop {
        if budget == 0 || outbox_empty() { return; }
        let g = match CONSOLE_OUT_LOCK.try_lock() { Some(g) => g, None => return };
        if kernel_lines_wait() { return; }
        let dropped = OUTBOX_DROPPED.swap(0, core::sync::atomic::Ordering::Relaxed);
        if dropped != 0 {
            let mut b = [0u8; 120];
            let mut n = 0;
            for &c in b"[console] ".iter() { b[n] = c; n += 1; }
            let mut d = [0u8; 20]; let mut i = d.len(); let mut v = dropped;
            loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
            for &c in &d[i..] { b[n] = c; n += 1; }
            for &c in b" kernel line(s) dropped: UART saturated (full text in the klog)\n".iter() {
                if n < b.len() { b[n] = c; n += 1; }
            }
            klog::push_bytes(&b[..n]);
            for &c in &b[..n] { unsafe { serial_write_byte_direct_noklog(c) }; }
        }
        // A line is written whole under this hold of the lock: past the
        // budget too, while the last piece popped did not end in '\n'.
        let mut mid = false;
        while budget > 0 || mid {
            let n = outbox_pop_line(&mut out);
            if n == 0 { break; }
            write_tagged(&out[..n]);
            budget = budget.saturating_sub(n);
            mid = out[n - 1] & 0xFF != b'\n' as u16;
        }
        drop(g);
    }
}

fn outbox_len() -> usize {
    OUTBOX.lock().len
}

// ── Kernel lines wait for the end of a user line ────────────────────────────
//
// A kernel line lands between two user writes, never inside one, but a program
// may print one line with several writes ("0", then "\n"; "login" of a shell
// built-in, then the rest). A kernel line between them cut the user's line in
// two, and a harness that looked for the whole line missed it. So queued kernel
// lines wait while the last user write ended in mid-line. A prompt stays open
// for ever, so the wait is over `USER_LINE_NS` after that write or
// `KLINE_WAIT_NS` after it began. Nothing runs at that moment: the next user
// write, the next kernel line, or the once-a-second kick of the iostat task
// writes them out, so a line can be up to about 2 s late. The panic path,
// `console_print_urgent` and a system that is going down do not wait, and the
// klog ring always has the line at once.
const USER_LINE_NS: u64 = 500_000_000;
const KLINE_WAIT_NS: u64 = 1_000_000_000;
/// When a user write last left the UART in mid-line; 0 = it is at a line start.
static USER_LINE_OPEN_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Where that write stopped inside an escape sequence: 0 none, 1 after ESC, 2 in a CSI.
static USER_LINE_ESC: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
/// Since when kernel lines have been waiting; 0 = none are.
static KLINE_SINCE_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Follow a user write (console lock held): only printed characters open a
/// line, so a shell's escape sequences before a command's output do not.
fn note_user_line(bytes: &[u8]) {
    let mut open = USER_LINE_OPEN_NS.load(Ordering::Relaxed) != 0;
    let mut esc = USER_LINE_ESC.load(Ordering::Relaxed);
    let start = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| { open = false; esc = 0; i + 1 });
    for &b in &bytes[start..] {
        esc = match (esc, b) {
            (_, 0x1b) => 1,
            (1, b'[') => 2,
            (1, _) => 0,
            (2, 0x40..=0x7e) => 0,
            (2, _) => 2,
            (_, b'\r') => { open = false; 0 }
            (_, 0..=0x1f) => 0,
            _ => { open = true; 0 }
        };
    }
    USER_LINE_ESC.store(esc, Ordering::Relaxed);
    USER_LINE_OPEN_NS.store(if open { sched::monotonic_ns().max(1) } else { 0 }, Ordering::Relaxed);
}

/// The last user write ended in mid-line, and not long ago.
fn user_line_open(now: u64) -> bool {
    let t = USER_LINE_OPEN_NS.load(Ordering::Relaxed);
    t != 0 && now.saturating_sub(t) < USER_LINE_NS
}

/// Whether the queued kernel lines have to wait (console lock held).
fn kernel_lines_wait() -> bool {
    if power::shutting_down() || drivers::framebuffer::nowait() { return false; }
    let now = sched::monotonic_ns();
    if user_line_open(now) && outbox_len() < OUTBOX_CAP / 2 {
        let since = KLINE_SINCE_NS.load(Ordering::Relaxed);
        if since == 0 { KLINE_SINCE_NS.store(now.max(1), Ordering::Relaxed); }
        if since == 0 || now.saturating_sub(since) < KLINE_WAIT_NS { return true; }
    }
    KLINE_SINCE_NS.store(0, Ordering::Relaxed);
    false
}

/// One whole line on the UART and in the klog ring, never on the screen: the
/// self-tests' `[KTEST]` lines (`ktest::log`). They used to go out byte by byte
/// with no lock and spliced with whatever another CPU was printing: `login: `
/// or the test's own `PASS` was then on no line, and the harness waited for it
/// until its limit. Waits for the console lock, bounded, because a test may
/// print with interrupts off. It does not wait for the end of a user line: a
/// `login: ` stays open, and many tests measure time. It does not drain the
/// outbox: that can draw, and a test may hold the GPU's lock.
pub fn console_test_line(bytes: &[u8]) {
    klog::push_bytes(bytes);
    let t0 = sched::monotonic_ns();
    // Interrupts stay off while the lock is held: a user write spins for it with
    // interrupts off, for ever if it had preempted the holder on this CPU.
    let (guard, f) = loop {
        let f = unsafe { arch_interrupt_save() };
        if let Some(g) = CONSOLE_OUT_LOCK.try_lock() { break (Some(g), f); }
        // A stopped CPU never gives the lock back: one try is enough then.
        if drivers::framebuffer::nowait() || sched::monotonic_ns().saturating_sub(t0) >= KLINE_WAIT_NS { break (None, f); }
        unsafe { arch_interrupt_restore(f) };
        core::hint::spin_loop();
    };
    #[cfg(target_arch = "x86_64")]
    use arch_x86_64::putc_patient as putc;
    #[cfg(target_arch = "aarch64")]
    use arch_aarch64::uart::putc_patient as putc;
    if UART_LINE_OPEN.swap(false, Ordering::Relaxed) { unsafe { putc(b'\n') }; }
    for &b in bytes { unsafe { putc(b) }; }
    drop(guard);
    unsafe { arch_interrupt_restore(f) };
}

/// A kernel diagnostic fragment (console + framebuffer): staged when staging
/// is on, written straight out otherwise (early boot, panic).
fn console_diag_bytes(bytes: &[u8]) {
    match stage_cpu() {
        Some(cpu) => stage_bytes(cpu, bytes, false),
        None => for &b in bytes { serial_write_byte(b) },
    }
}

/// Whole-string kernel print: staged like any other fragment once staging is
/// on (so lines stay in order with the pieces around them); before that, the
/// old locked direct write.
fn console_print_bytes(bytes: &[u8]) {
    let keep = kexec::prevlog::tee(bytes);
    if !bytes.is_empty() { note_line_route(false, false); }
    if let Some(cpu) = stage_cpu() {
        stage_bytes(cpu, bytes, false);
    } else {
        with_console_lock(|| {
            let _batch = drivers::framebuffer::FlushBatch::new();
            for &b in bytes { serial_write_byte(b); }
        });
    }
    if keep { kexec::prevlog::save(keptlog::Kind::Shutdown); }
}

pub fn serial_print_hex(n: usize) {
    serial_write_byte(b'0');
    serial_write_byte(b'x');
    print_hex(n);
}

/// Console size in character cells, for the TTY server's `TIOCGWINSZ`.
///
/// The framebuffer is the primary console, so its cell grid is what programs
/// are told about — a line editor that believes the screen is 80x24 while the
/// framebuffer is much wider wraps and positions against the wrong geometry.
/// Falls back to 80x24 before the framebuffer is initialised.  Lives here
/// rather than in servers/tty because that crate does not depend on `drivers`;
/// this mirrors the existing `kernel_set_console_enabled` callback.
#[no_mangle]
pub extern "C" fn kernel_console_winsize(rows: *mut u16, cols: *mut u16) {
    let (c, r) = drivers::framebuffer::fb_console_size().unwrap_or((80, 24));
    if !rows.is_null() { unsafe { *rows = r as u16; } }
    if !cols.is_null() { unsafe { *cols = c as u16; } }
}

#[no_mangle]
pub extern "C" fn kernel_set_console_enabled(enabled: bool) {
    KERNEL_CONSOLE_ENABLED.store(enabled, core::sync::atomic::Ordering::SeqCst);
    if drivers::pci::RENDER_DEBUG {
        serial_print_str("[KERN] Console enabled = ");
        crate::print_number(if enabled { 1 } else { 0 });
        serial_print_str("\n");
    }
}
/// Serialises whole console writes so they reach the UART uninterrupted.
///
/// `serial_write_byte` talks to the UART one byte at a time with no interlock,
/// so two writers on two vCPUs interleave *character by character*. Userspace
/// log lines are full of SGR escapes, and a splice fabricates control sequences
/// nobody emitted — a captured log contains a literal `ESC [ 3 i` (ANSI media
/// copy) built from brush's `ESC[38;5;` prompt colour and the `i` of a kernel
/// trace's `/bin/brush`, which makes the host terminal open a print dialog.
pub static CONSOLE_OUT_LOCK: spin::Mutex<()> = spin::Mutex::new(());

/// The other CPUs are stopped, or being given up on (`power::stop_other_cpus`,
/// panic): one of them may have been inside a console write and will never
/// finish it, so drop the marks it left. `KERNEL_FB` itself still decides
/// whether the screen can be drawn on.
pub fn console_after_stop() {
    FB_IN_WRITE.store(false, core::sync::atomic::Ordering::SeqCst);
    drivers::framebuffer::console_after_stop();
}

/// Wait until no CPU is inside a console write, at most `ms`.
pub fn console_wait_idle(ms: u64) {
    let t0 = sched::monotonic_ns();
    while CONSOLE_OUT_LOCK.is_locked() && sched::monotonic_ns().saturating_sub(t0) < ms * 1_000_000 {
        core::hint::spin_loop();
    }
}

/// `stop.test_hold=console` (`stoptest`): take the console's locks for good.
pub fn console_test_hold() {
    core::mem::forget(CONSOLE_OUT_LOCK.lock());
    while FB_IN_WRITE.swap(true, Ordering::SeqCst) { core::hint::spin_loop(); }
}

/// Run `f` holding [`CONSOLE_OUT_LOCK`], but never block indefinitely.
///
/// Kernel printing happens in interrupt context, where waiting on a lock a
/// preempted thread holds would wedge the CPU. Past the spin budget we print
/// anyway: a rare splice is a far better failure than a dead console.
fn with_console_lock(f: impl FnOnce()) {
    // A stopped CPU never gives the lock back: one try is enough then.
    let budget: u32 = if drivers::framebuffer::nowait() { 1 } else { 100_000 };
    let mut spins: u32 = 0;
    let guard = loop {
        if let Some(g) = CONSOLE_OUT_LOCK.try_lock() { break Some(g); }
        spins += 1;
        if spins >= budget { break None; }
        core::hint::spin_loop();
    };
    f();
    drop(guard);
}

#[no_mangle]
pub extern "C" fn serial_print(s: *const u8, len: usize) {
    if s.is_null() { return; }
    if len > 65536 {
        // Log crazy length as a direct write to avoid recursion
        let msg = b"\n[KERN] ERROR: serial_print called with crazy length!\n";
        for &b in msg { unsafe { serial_write_byte_direct(b); } }
        return;
    }
    let bytes = unsafe { core::slice::from_raw_parts(s, len) };
    console_print_bytes(bytes);
}

#[no_mangle]
pub extern "C" fn serial_print_str_raw(s: *const u8, len: usize) {
    serial_print(s, len);
}

/// Append to the persistent log ring without touching UART/framebuffer (bulk
/// diagnostics such as the nvprobe VBIOS dump).
#[no_mangle]
pub extern "C" fn klog_write_only(s: *const u8, len: usize) {
    if s.is_null() { return; }
    let bytes = unsafe { core::slice::from_raw_parts(s, len) };
    for &b in bytes { klog::push(b); }
}

/// `wdog.klog=1`: the stall watchdog's klog flush (`klog::flush_stall`).
#[no_mangle]
pub extern "C" fn klog_flush_stall() { klog::flush_stall(); }

/// Synchronous klog flush for drivers (`drivers::kenv::klog_flush_sync`, task context only).
#[no_mangle]
pub extern "C" fn klog_flush_now() { klog::flush_now(); }

/// Periodic statistics lines (`[fslock]`, `[pcache]`, `[FORK]`, ...). On the
/// Pi 5 the console is a 115200-baud UART the user types into; a few hundred
/// bytes of stats every 5 s there cost ~25 ms of TX each and bury the shell,
/// so they go to the kernel log only. Elsewhere: the console, line-atomic.
/// Not on the console once the machine goes down: nothing queues lines any
/// more then, and a long one would be mixed with the `[POWER]` lines.
pub fn stat_line(b: &[u8]) {
    if sched::system_down() { klog::push_bytes(b); return; }
    #[cfg(feature = "rpi5")]
    klog::push_bytes(b);
    #[cfg(not(feature = "rpi5"))]
    console_print_bytes(b);
}

/// C-ABI entry for crates below the kernel (sched's `[FORK]` line).
#[no_mangle]
pub extern "C" fn kernel_stat_line(p: *const u8, len: usize) {
    if p.is_null() { return; }
    stat_line(unsafe { core::slice::from_raw_parts(p, len) });
}

pub fn serial_print_str(msg: &str) {
    console_print_bytes(msg.as_bytes());
}

/// Unlocked primitive. Callers that need atomicity take [`CONSOLE_OUT_LOCK`]
/// themselves — `console_write_user` does, and must not re-enter it here
/// (`spin::Mutex` is not reentrant).
///
/// Process context only: it uses the patient UART wait, which may spin for up
/// to 200 ms per back-pressure episode.
pub fn serial_write_raw(bytes: &[u8]) {
    let _batch = drivers::framebuffer::FlushBatch::new();
    // One klog run per write (lane loginhang), not one reservation per byte.
    klog::push_bytes(bytes);
    #[cfg(target_arch = "aarch64")]
    arch_aarch64::uart::tx_window_begin();
    // A kernel line lost its '\n' on the UART (see `UART_LINE_OPEN`): end it
    // (UART only, the VT got the whole line) so this write starts a line.
    if !bytes.is_empty() && UART_LINE_OPEN.swap(false, core::sync::atomic::Ordering::Relaxed) {
        #[cfg(target_arch = "x86_64")]
        unsafe { arch_x86_64::putc_patient(b'\n'); }
        #[cfg(target_arch = "aarch64")]
        unsafe { arch_aarch64::uart::putc_patient(b'\n'); }
    }
    note_user_line(bytes);
    for (i, &b) in bytes.iter().enumerate() {
        serial_write_byte_patient_noklog(b);
        // The write runs with IRQs masked: keep the console RX FIFO moving
        // between bytes (each byte may draw, and a newline may scroll), so
        // no stretch of it outlasts the 32-byte FIFO (openbugs #101).
        #[cfg(target_arch = "aarch64")]
        if i % 8 == 7 { arch_aarch64::uart::rx_poll(); }
        let _ = i;
    }
    drop(_batch);
    #[cfg(target_arch = "aarch64")]
    arch_aarch64::uart::tx_window_end();
}

pub fn serial_has_data() -> bool {
    unsafe {
        #[cfg(target_arch = "x86_64")]
        return arch_x86_64::serial_has_data();
        #[cfg(target_arch = "aarch64")]
        return arch_aarch64::uart::has_data();
    }
}

pub fn serial_read_byte() -> Option<u8> {
    unsafe {
        #[cfg(target_arch = "x86_64")]
        return arch_x86_64::serial_read_byte();
        #[cfg(target_arch = "aarch64")]
        return arch_aarch64::uart::getc();
    }
}

#[no_mangle]
pub extern "C" fn kernel_main(boot_info_addr: usize) -> ! {
    early_stack_paint();
    let is_limine = HHDM_REQUEST.response().is_some();
    let mut hhdm_offset = 0xffff800000000000;
    if is_limine {
        // Vectors + a reachable (or deliberately silent) UART before the very
        // first print: see arch/aarch64/src/early.rs (L8.12).
        #[cfg(target_arch = "aarch64")]
        unsafe {
            let h = HHDM_REQUEST.response().map_or(0, |h| h.offset as usize);
            let (kp, kv) = KERNEL_ADDR_REQUEST.response()
                .map_or((0, 0), |k| (k.physical_base as usize, k.virtual_base as usize));
            arch_aarch64::early::setup(h, kp, kv);
            // Long framebuffer loops keep the console RX FIFO drained (#101).
            drivers::framebuffer::set_rx_poll_hook(arch_aarch64::uart::rx_poll);
        }
        capture_boot_identity();
        // Test-only: `early.fault=1` takes a kernel data abort before any
        // subsystem is up, to prove early faults are reported, not silent.
        if cmdline_knob("early.fault") == Some("1") {
            serial_print_str("[early] early.fault=1: deliberate fault\n");
            unsafe { core::ptr::read_volatile(0x7000_0000_0000usize as *const u64); }
        }
        early_fb_arm();
        // A CPU exception from here to `idt::init` (stage 3) used to vector
        // through the firmware's IDT: a silent hang or reset. See early_idt.rs.
        #[cfg(target_arch = "x86_64")]
        {
            arch_x86_64::early_idt::install();
            if let Some(h) = HHDM_REQUEST.response() {
                arch_x86_64::early_idt::set_walk_context(h.offset, hhdm_table_ok);
            }
        }
        capture_dmi();
        early_mark(1);
        early_selftest();
        unsafe {
            BOOT_INFO = boot::limine::parse_with_requests(
                &HHDM_REQUEST,
                &MEMMAP_REQUEST,
                &FRAMEBUFFER_REQUEST,
                &MODULE_REQUEST,
                &RSDP_REQUEST,
                &KERNEL_ADDR_REQUEST,
                &DTB_REQUEST,
            );
            hhdm_offset = BOOT_INFO.hhdm_offset;
            #[cfg(target_arch = "aarch64")]
            a64_platform_init(hhdm_offset);

            // aarch64 DTB fallback (no Limine DTB): `early_dtb_ram_scan`, run
            // just before the allocator is seeded so the blob's reserved
            // ranges are honoured. The kernel is soft-float (-neon), so
            // `device_tree::parse` needs no SIMD enable.
        }
    } else {
        #[cfg(target_arch = "aarch64")]
        {
            let mut dtb_addr = boot_info_addr;
            // First check if boot_info_addr (x0) looks valid. QEMU `-kernel`
            // with an ELF image enters with x0 = 0 rather than the DTB pointer,
            // so this usually fails and we fall through to the RAM scan below.
            if dtb_addr == 0 || !unsafe { boot::device_tree::is_valid_dtb(dtb_addr) } {
                dtb_addr = 0;
            } else if dtb_addr < hhdm_offset as usize {
                // A physical x0 (kexec, a real arm64 loader): use its HHDM
                // alias, which stays mapped, so the DTB is remembered for
                // `/cpus` enumeration after the early identity map is gone.
                let v = dtb_addr + hhdm_offset as usize;
                if unsafe { boot::device_tree::is_valid_dtb(v) } { dtb_addr = v; }
            }

            // RAM scan: QEMU still synthesises a DTB (with /chosen initrd-start
            // /-end and the pl011/pcie reg windows) and loads it into guest RAM
            // even when x0 isn't set. The early page tables map 0..4GB through
            // the HHDM, so scan that window for the FDT magic (0xD00DFEED).
            // The DTB is page-aligned, so step by 4 KiB.
            if dtb_addr == 0 {
                let scan_start = 0x4000_0000usize + hhdm_offset as usize;
                let scan_end   = 0x8000_0000usize + hhdm_offset as usize;
                let mut a = scan_start;
                while a < scan_end {
                    if unsafe { boot::device_tree::is_valid_dtb(a) } {
                        dtb_addr = a;
                        break;
                    }
                    a += 0x1000;
                }
            }

            serial_print_str("[early] DTB at ");
            serial_print_hex(dtb_addr);
            serial_print_str("\n");
            let boot_info = if dtb_addr != 0 {
                let bi = unsafe { boot::device_tree::parse(dtb_addr) };
                // The DTB's /psci method names the conduit the firmware serves
                // (a kexec parent writes the one it uses itself), not the boot EL.
                if let Some(hvc) = boot::device_tree::psci_conduit_hvc() {
                    arch_aarch64::smp::set_psci_conduit(hvc);
                }
                bi
            } else {
                // Fallback for QEMU virt machine: 1GB RAM at 0x40000000
                static mut FALLBACK_MM: [boot::MemoryRegion; 1] = [boot::MemoryRegion {
                    base: 0x40000000,
                    length: 0x40000000,
                    kind: boot::MemoryType::Available,
                }];
                boot::BootInfo {
                    memory_map: core::ptr::addr_of!(FALLBACK_MM) as *const boot::MemoryRegion,
                    memory_map_len: 1,
                    framebuffer_base: 0,
                    framebuffer_width: 0,
                    framebuffer_height: 0,
                    framebuffer_pitch: 0,
                    framebuffer_size: 0,
                    rsdp_addr:           0,
                    uart_base:           0,
                    pci_ecam_base:       0,
                    initrd_base:         0,
                    initrd_size:         0,
                    hhdm_offset:         0,
                    cmdline_ptr:         0,
                    cmdline_len:         0,
                    efi_system_table:    0,
                }
            };
            unsafe {
                BOOT_INFO = boot_info;
                BOOT_INFO.hhdm_offset = hhdm_offset;

                // Never probe PCIe on a real Pi 5.
                //
                // Unlike raspi4b (which has no ECAM window at all, so the
                // existing cfg below was enough), BCM2712 does publish a
                // `pcie@120000` node and `device_tree::parse` duly hands back an
                // ECAM base. But the controller needs link training and BAR
                // setup this kernel does not do, so scanning it reads unbacked
                // Device memory — visible in the boot log as a long run of
                // 0xDEAD/0xD0D0 vendor IDs.
                //
                // Those reads raise external aborts, and on this SoC they are
                // reported *asynchronously*. DAIF.A is masked for all of early
                // boot, so nothing happens until the scheduler unmasks to enter
                // userspace, at which point the whole batch arrives at once as
                // `[EXC] Unexpected Exception! ESR=0xBE000011` with ELR pointing
                // at the userspace entry — implicating init, which is innocent.
                //
                // Zeroing the base makes drivers/src/pci.rs take its
                // ecam_base == 0 early return. It costs the RP1 devices behind
                // PCIe (USB, ethernet), none of which this kernel can drive yet.
                #[cfg(feature = "rpi5")]
                { BOOT_INFO.pci_ecam_base = 0; }

                // kexec DMA defense (lane pikexecdma): a previous kernel may
                // have left RP1 mastering (GEM RX ring, xHCI, RP1 DMA) with
                // pcie2 up, and its frames would land in pages the buddy
                // allocator is about to hand out. Before mm init, whatever
                // `pcie.rpi5` says: RP1 in PERST#, the RC bridge in reset
                // (brcmstb_pcie::init brings it back when PCIe is wanted). Only after a
                // kexec (prevlog handed over); a cold firmware boot is untouched.
                // The identity half of early_pgtables maps the BCM2712 MMIO
                // (PUD 64, Device) here. `pcie.early_reset=0` skips it.
                #[cfg(feature = "rpi5")]
                if boot::kexec_prevlog().is_some() && cmdline_knob("pcie.early_reset") != Some("0") {
                    use drivers::brcmstb_pcie::{early_reset_identity, EarlyReset};
                    match early_reset_identity() {
                        EarlyReset::AlreadyInReset =>
                            serial_print_str("[pcie] early reset: RC held in reset before mm init (bridge was already in reset)\n"),
                        EarlyReset::Reset { held: true } =>
                            serial_print_str("[pcie] early reset: RC held in reset before mm init\n"),
                        EarlyReset::Reset { held: false } =>
                            serial_print_str("[pcie] early reset: FAILED, bridge reset did not stick\n"),
                    }
                }

                // QEMU `-kernel` provides neither a DTB nor ACPI for a bare ELF,
                // so the device-tree scan above finds nothing and UART/ECAM stay
                // zero. Fall back to the fixed QEMU virt MMIO addresses: the PL011
                // UART is always at 0x0900_0000, and with `-cpu max` (48-bit PA)
                // the PCIe ECAM is the high window at 0x40_1000_0000 — the same
                // base the Limine path discovers via ACPI MCFG. Without this the
                // PCI bus scan finds no devices (e.g. virtio-sound).
                //
                // This fallback is `virt`-machine-specific and must not apply to
                // rpi5/raspi4b builds: `uart::BASE` there is a compile-time
                // constant this dynamic value never overrides (see
                // arch/aarch64/src/uart.rs), and raspi4b (confirmed via QMP
                // `info mtree`) has no PCIe/ECAM region anywhere in its memory
                // map at all — mapping and probing this phantom address would
                // hit genuinely unbacked physical memory instead of the safe
                // ecam_base==0 early-return in drivers/src/pci.rs.
                if BOOT_INFO.uart_base == 0 { BOOT_INFO.uart_base = 0x0900_0000; }
                #[cfg(not(any(feature = "rpi5", feature = "raspi4b")))]
                { if BOOT_INFO.pci_ecam_base == 0 { BOOT_INFO.pci_ecam_base = 0x40_1000_0000; } }
            }

            // Direct boot: the DTB memory map calls *all* RAM available, unlike
            // Limine which marks the kernel image and modules reserved. Reserve
            // them here so the buddy allocator never hands out frames that alias
            // the live kernel image (its page tables live in .bss) or the initrd
            // — doing so corrupts page tables and faults with translation errors.
            //
            // Direct aarch64 links the kernel at KERNEL_VIRT = 0xffff_8000_0000_0000
            // + KERNEL_PHYS = 0x4008_0000 (see linkers/aarch64-direct.ld).
            const KERNEL_VIRT: usize = 0xffff_8000_0000_0000;
            // Must match KERNEL_PHYS in whichever direct linker script built
            // this kernel: linkers/aarch64-direct.ld for QEMU virt, and the
            // 0x0020_0000 variant build-all.sh derives from it for --rpi5.
            #[cfg(feature = "rpi5")]
            const KERNEL_PHYS: usize = 0x0020_0000;
            #[cfg(not(feature = "rpi5"))]
            const KERNEL_PHYS: usize = 0x4008_0000;
            extern "C" { static __bss_end: u8; }
            let kernel_end_phys =
                core::ptr::addr_of!(__bss_end) as usize - KERNEL_VIRT;
            mm::buddy::reserve_range(KERNEL_PHYS, kernel_end_phys);

            // The initrd is loaded at a fixed physical address by run-qemu.sh's
            // `-device loader` (see scripts/run-qemu.sh). The early page tables
            // still identity-map low RAM, so we can read it here (before the
            // HHDM/buddy come up) to learn its real size, reserve exactly that,
            // and record it in BootInfo for init/execve to use later.
            // Both boards keep the initrd clear of the kernel image, but the
            // Pi's has to stay inside the low 1GiB the VideoCore can actually
            // write during boot -- 0x4800_0000 gets the same silent refusal the
            // kernel did at 0x4008_0000. 0x1000_0000 sits above the image
            // (which ends around 0x0160_0000) and below the firmware's
            // framebuffer at 0x3f80_0000. Keep in sync with the `initramfs`
            // line scripts/prepare-rpi5-sdcard.sh writes into config.txt.
            #[cfg(feature = "rpi5")]
            const INITRD_PHYS: usize = 0x1000_0000;
            #[cfg(not(feature = "rpi5"))]
            const INITRD_PHYS: usize = 0x4800_0000;
            // An initrd the DTB names (`linux,initrd-start/end`) is not in the
            // allocator's way either.
            unsafe {
                if BOOT_INFO.initrd_base != 0 && BOOT_INFO.initrd_size != 0 {
                    mm::buddy::reserve_range(
                        BOOT_INFO.initrd_base as usize,
                        (BOOT_INFO.initrd_base + BOOT_INFO.initrd_size) as usize,
                    );
                }
            }
            let initrd_len = init::cpio_image_size(INITRD_PHYS);
            if initrd_len > 0 {
                mm::buddy::reserve_range(INITRD_PHYS, INITRD_PHYS + initrd_len);
                unsafe {
                    BOOT_INFO.initrd_base = INITRD_PHYS as u64;
                    BOOT_INFO.initrd_size = initrd_len as u64;
                }
            }

            // ── VideoCore framebuffer (Raspberry Pi / BCM2712, BCM2711) ──────
            //
            // The Pi 5 firmware publishes no `simple-framebuffer` DTB node — its
            // `fb` node is `brcm,bcm2708-fb` with nothing but a `firmware`
            // phandle — so `device_tree::parse` above leaves framebuffer_base at
            // 0 and the board has been serial-only. Ask the firmware directly.
            //
            // ## Why exactly here
            //
            // *After* the DTB parse, which this needs nothing from but must not
            // disturb.
            //
            // *Before* `mm::init_with_map` (below), because that calls
            // `buddy::init_from_map`, and `mm::buddy::reserve_range` is
            // documented as usable only before it. Getting the reservation in is
            // not optional: the firmware's framebuffer very plausibly sits
            // inside a region the DTB advertises as ordinary available RAM, and
            // an allocator that hands those frames to the heap both scribbles on
            // the screen and loses whatever the heap put there. Two slots of
            // MAX_RESERVED = 8 are used above; this is the third.
            //
            // *Before* `arch_aarch64::init`, which already maps
            // `BOOT_INFO.framebuffer_base` at 0xFFFF_A000_0000_0000 with
            // ATTR_NORMAL_NC and already mirrors the pitch fallback below. That
            // virtual base resolves through L0 slot 320, which `entry_aarch64.s`
            // leaves empty (it populates only 0, 256 and 511) — so `map_4k`
            // builds real 4 KiB leaf entries there rather than colliding with a
            // 1 GiB block descriptor it cannot split. Nothing in that function
            // needs to change.
            //
            // The buffer this hands the firmware has to be physically
            // contiguous, 16-byte aligned, under the 1 GiB VideoCore bus alias,
            // and coherent with a device that reads around our caches. At this
            // point in boot there is no buddy allocator, no heap, and no
            // Normal-NonCacheable MAIR attribute (`mmu::enable_identity`
            // installs index 2 later, inside `arch_aarch64::init`), so it is a
            // cache-line-aligned static in the kernel image plus explicit
            // `dc civac` maintenance. See drivers/src/rpi_mailbox.rs.
            #[cfg(any(feature = "rpi5", feature = "raspi4b"))]
            unsafe {
                // Install VBAR_EL1 before the first MMIO touch of a peripheral
                // whose address is a *deduction* rather than something this
                // kernel has already booted on.
                //
                // `arch_aarch64::init` does this too, but not until after the
                // mailbox call below, and until it runs a fault at EL1 vectors
                // to whatever VBAR_EL1 happens to hold — which is nothing, so
                // the machine wedges in total silence. Proven, not assumed:
                // pointing MBOX_BASE_PHYS at an unbacked address under QEMU
                // raspi4b produced exactly one line of output ("[MBOX] base=")
                // and then two minutes of nothing, because an external abort on
                // unassigned MMIO faulted before any timeout could fire. With
                // vectors installed the same run reports ESR and FAR instead.
                //
                // On a board whose SD card has to be physically moved between
                // machines to reflash, the difference between "silence" and
                // "ESR=…, FAR=0x107C013880" is an entire round trip. `init` is
                // a single `msr vbar_el1` against a static table with no
                // dependencies, and calling it twice writes the same value.
                arch_aarch64::exception::init();

                if let Some((s, e)) = drivers::rpi_mailbox::scratch_reservation() {
                    // raspi4b only: that build links at physical 0x4008_0000,
                    // above the bus alias, so the property buffer cannot live in
                    // the image and uses a fixed low scratch page instead.
                    mm::buddy::reserve_range(s, e);
                }
                match drivers::rpi_mailbox::init_framebuffer(hhdm_offset as usize, 1920, 1080) {
                    Ok(fb) => {
                        BOOT_INFO.framebuffer_base = fb.phys;
                        BOOT_INFO.framebuffer_width = fb.width;
                        BOOT_INFO.framebuffer_height = fb.height;
                        BOOT_INFO.framebuffer_pitch = fb.pitch;
                        // The WHOLE allocation, off-screen panning rows
                        // included — `reserve_len()` is `virt_height`-based on
                        // purpose. Reserving only the visible `pitch * height`
                        // would hand the buddy allocator the half of the buffer
                        // the next lane wants to pan into.
                        let len = fb.reserve_len() as usize;
                        // Tells `arch_aarch64::init` to map the whole buffer,
                        // not just the visible `pitch * height`. Without it the
                        // off-screen panning rows are reserved but unmapped —
                        // caught on the very first QEMU raspi4b run as a level-2
                        // translation fault at FAR = fb_virt + size - 4.
                        BOOT_INFO.framebuffer_size = len as u64;
                        mm::buddy::reserve_range(fb.phys as usize, fb.phys as usize + len);
                        arch_aarch64::uart::serial_print_str("[MBOX] reserved ");
                        arch_aarch64::uart::print_hex(fb.phys as usize);
                        arch_aarch64::uart::serial_print_str("-");
                        arch_aarch64::uart::print_hex(fb.phys as usize + len);
                        arch_aarch64::uart::serial_print_str(" virt_height=");
                        crate::print_number(fb.virt_height);
                        arch_aarch64::uart::serial_print_str("\n");
                    }
                    Err(_) => {
                        // Already logged in detail by the driver. Leaving
                        // framebuffer_base at 0 drops through to kernel_main's
                        // existing "no bootloader framebuffer" branch and a
                        // serial-only boot — bit for bit what this board does
                        // today, so the failure path is already proven.
                    }
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        {
            unsafe {
                // The entry stub records the boot protocol in BOOT_PROTO and
                // passes the info pointer in `boot_info_addr`: QEMU -kernel
                // hands this ELF a multiboot1 info (cmdline + initrd module)
                // or, without the multiboot header, a PVH hvm_start_info.
                extern "C" { static BOOT_PROTO: u32; }
                let proto = core::ptr::read_volatile(core::ptr::addr_of!(BOOT_PROTO));
                let is_pvh = proto == 0x5056_4821 && boot_info_addr != 0;
                let is_mb1 = proto == boot::multiboot2::MULTIBOOT1_BOOTLOADER_MAGIC && boot_info_addr != 0;
                serial_print_str("[early] boot protocol ");
                serial_print_hex(proto as usize);
                serial_print_str(" info ");
                serial_print_hex(boot_info_addr);
                serial_print_str("\n");
                BOOT_INFO = if is_pvh {
                    boot::multiboot2::parse_pvh(boot_info_addr)
                } else if is_mb1 {
                    boot::multiboot2::parse_multiboot1(boot_info_addr)
                } else {
                    boot::multiboot2::parse(boot_info_addr)
                };

                // Direct boot via SeaBIOS multiboot1 (or PVH) provides no
                // multiboot2 MBI, so parse() finds no memory map. Fall back to a
                // fixed QEMU map. The PVH trampoline maps the low 2 GiB into the
                // HHDM, so usable RAM must stay within that window.
                if BOOT_INFO.memory_map_len == 0 {
                    static mut FALLBACK_MM: [boot::MemoryRegion; 1] = [boot::MemoryRegion {
                        base:   0x0010_0000,
                        length: 0x7F00_0000 - 0x0010_0000,
                        kind:   boot::MemoryType::Available,
                    }];
                    BOOT_INFO.memory_map = core::ptr::addr_of!(FALLBACK_MM) as *const boot::MemoryRegion;
                    BOOT_INFO.memory_map_len = 1;

                    // Reserve the kernel image (loaded at the physical base of
                    // x86_64-direct.ld; the body is linked in the higher half,
                    // so subtract KERNEL_OFFSET to recover the physical end)
                    // and the fixed-address initrd, so the buddy allocator
                    // never hands out frames aliasing them.
                    const KERNEL_OFFSET: usize = 0xffff_ffff_8000_0000;
                    extern "C" { static __bss_end: u8; }
                    let kernel_end_phys =
                        (core::ptr::addr_of!(__bss_end) as usize) - KERNEL_OFFSET;
                    mm::buddy::reserve_range(direct_image_base(), kernel_end_phys);

                    // initrd is placed here by run-qemu.sh's -device loader. The
                    // trampoline identity-maps the low 2 GiB, so it is readable
                    // now (before the HHDM/buddy come up) to size and reserve it.
                    const INITRD_PHYS: usize = 0x1000_0000;
                    let initrd_len = init::cpio_image_size(INITRD_PHYS);
                    // A module the loader gave us (PVH / multiboot2 -initrd).
                    if BOOT_INFO.initrd_base != 0 && BOOT_INFO.initrd_size != 0 {
                        mm::buddy::reserve_range(
                            BOOT_INFO.initrd_base as usize,
                            (BOOT_INFO.initrd_base + BOOT_INFO.initrd_size) as usize,
                        );
                    }
                    // A loader-provided module wins over the fixed-address scan,
                    // which could latch a stale cpio.
                    if initrd_len > 0 && BOOT_INFO.initrd_base == 0 {
                        mm::buddy::reserve_range(INITRD_PHYS, INITRD_PHYS + initrd_len);
                        BOOT_INFO.initrd_base = INITRD_PHYS as u64;
                        BOOT_INFO.initrd_size = initrd_len as u64;
                    }
                } else {
                    // A real multiboot2 map (GRUB) lists the kernel image, the
                    // MBI and modules as plain RAM: keep the allocator off all
                    // three (image base as in x86_64-direct.ld).
                    const KERNEL_OFFSET: usize = 0xffff_ffff_8000_0000;
                    extern "C" { static __bss_end: u8; }
                    let kernel_end_phys =
                        (core::ptr::addr_of!(__bss_end) as usize) - KERNEL_OFFSET;
                    mm::buddy::reserve_range(direct_image_base(), kernel_end_phys);
                    if !is_pvh && !is_mb1 && boot_info_addr != 0 {
                        let mbi_len = *(boot_info_addr as *const u32) as usize;
                        mm::buddy::reserve_range(boot_info_addr, boot_info_addr + mbi_len);
                        BOOT_MBI_RANGE[0].store(boot_info_addr, Ordering::Relaxed);
                        BOOT_MBI_RANGE[1].store(boot_info_addr + mbi_len, Ordering::Relaxed);
                    }
                    if BOOT_INFO.initrd_base != 0 && BOOT_INFO.initrd_size != 0 {
                        mm::buddy::reserve_range(
                            BOOT_INFO.initrd_base as usize,
                            (BOOT_INFO.initrd_base + BOOT_INFO.initrd_size) as usize,
                        );
                    } else if is_pvh || is_mb1 {
                        // QEMU -kernel with run-qemu.sh's `-device loader`
                        // initrd: no module, the cpio sits at the fixed
                        // address (as in the no-map branch above).
                        const INITRD_PHYS: usize = 0x1000_0000;
                        let initrd_len = init::cpio_image_size(INITRD_PHYS);
                        if initrd_len > 0 {
                            mm::buddy::reserve_range(INITRD_PHYS, INITRD_PHYS + initrd_len);
                            BOOT_INFO.initrd_base = INITRD_PHYS as u64;
                            BOOT_INFO.initrd_size = initrd_len as u64;
                        }
                    }
                }

                BOOT_INFO.hhdm_offset = hhdm_offset;
            }
        }
    }

    // Sorted, non-overlapping, page-aligned usable ranges, whatever the boot
    // protocol handed over (boot/src/memmap.rs). The early screen dump shows
    // Limine's raw map first, so a photo has both.
    if is_limine { early_memmap_dump(hhdm_offset); }
    let reported = if is_limine { boot::limine::memmap_reported() } else { 0 };
    early_fragtest();
    let san = unsafe { boot::sanitize_boot_info(&mut *core::ptr::addr_of_mut!(BOOT_INFO), reported, &[]) };
    early_text_sanitize(&san, reported);
    // Direct boot: the trampoline's HHDM stops at 2 GiB; map the rest of
    // RAM before mm writes into it (`direct.gbpages=0` forces 2 MiB pages).
    #[cfg(target_arch = "x86_64")]
    if !is_limine {
        let gb = direct_hhdm::cpu_has_gbpages()
            && cmdline_knob("direct.gbpages").map_or(true, |v| v != "0");
        // Before extend(): guarantees its two pool pages (see the function doc).
        if !unsafe { direct_hhdm::unshare_kernel_slot() } {
            kmod::disable();
            serial_print_str("[kmod] direct: could not unshare the kernel PDPT, module window disabled\n");
        }
        let o = unsafe { direct_hhdm::extend((*core::ptr::addr_of!(BOOT_INFO)).memory_regions(), gb) };
        serial_print_str("[early] direct HHDM: RAM to ");
        serial_print_hex(o.top as usize);
        serial_print_str(", 1G pages ");
        serial_print_hex(o.gib_pages);
        serial_print_str(", 2M pages ");
        serial_print_hex(o.mib2_pages);
        serial_print_str(", tables ");
        serial_print_hex(o.tables);
        serial_print_str(if gb { " (gbpages)\n" } else { " (no gbpages)\n" });
        if let Some(lim) = o.limit {
            serial_print_str("[early] direct HHDM: page-table pool exhausted, RAM above ");
            serial_print_hex(lim as usize);
            serial_print_str(" dropped\n");
            let cut = [boot::MemoryRegion { base: lim, length: boot::memmap::MAX_PHYS.saturating_sub(lim), kind: boot::MemoryType::Reserved }];
            unsafe { boot::sanitize_boot_info(&mut *core::ptr::addr_of_mut!(BOOT_INFO), reported, &cut) };
        }
    }
    // QEMU `-kernel` multiboot1 passes no RSDP (multiboot2 and PVH do):
    // without it there is no MADT and only the BSP comes up. Look where a
    // BIOS leaves it (EBDA, 0xE0000-0xFFFFF); OVMF puts none there.
    #[cfg(target_arch = "x86_64")]
    if !is_limine && unsafe { (*core::ptr::addr_of!(BOOT_INFO)).rsdp_addr } == 0 {
        let r = unsafe { boot::acpi::scan_legacy_rsdp(hhdm_offset) };
        serial_print_str("[early] no RSDP from the boot protocol; legacy BIOS scan: ");
        serial_print_hex(r as usize);
        serial_print_str("\n");
        unsafe { (*core::ptr::addr_of_mut!(BOOT_INFO)).rsdp_addr = r; }
    }
    // ACPI tables in firmware-Reserved RAM above 2 GiB (Limine's type 8) reach
    // us as plain Reserved, which `extend` leaves unmapped: map just their pages.
    #[cfg(target_arch = "x86_64")]
    // `direct.acpimap=0` skips it (fail-first switch for kexecacpitest.py).
    if !is_limine && cmdline_knob("direct.acpimap").map_or(true, |v| v != "0") {
        let rsdp = unsafe { (*core::ptr::addr_of!(BOOT_INFO)).rsdp_addr };
        let n = unsafe { direct_hhdm::map_acpi(rsdp, hhdm_offset as u64) };
        serial_print_str("[early] direct HHDM: mapped ");
        serial_print_hex(n);
        serial_print_str(" ACPI page(s)\n");
    }
    // Usable RAM the bootloader's HHDM does not actually map is dropped
    // before mm writes into it (lane fbmm: HP, Fast Boot OFF).
    #[cfg(target_arch = "x86_64")]
    if is_limine {
        let pool = early_hhdm_fill(hhdm_offset);
        // Verification after the fill (and the fallback if it could not).
        early_hhdm_holes(hhdm_offset, reported, pool);
    }
    #[cfg(target_arch = "aarch64")]
    if is_limine { early_hhdm_a64(hhdm_offset as u64, reported); }
    if !is_limine {
        if let Some(c) = boot_cmdline() {
            serial_print_str("[early] cmdline: ");
            vfs_server::cmdline_redact::redact(c, serial_print_str); // never echo wifi.psk= etc.
            serial_print_str("\n");
        }
    }
    early_reserve_knob();
    #[cfg(target_arch = "aarch64")]
    if is_limine && !acpi_forced() { early_dtb_ram_scan(hhdm_offset as usize); }
    #[cfg(target_arch = "aarch64")]
    early_dtb_reserve();
    // A kexec'ing LeandrOS left its final log for us (kexec/prevlog.rs).
    kexec::prevlog::reserve_early(unsafe { &*core::ptr::addr_of!(BOOT_INFO) });
    #[cfg(target_arch = "aarch64")]
    kexec::reserve_low_fdt(unsafe { &*core::ptr::addr_of!(BOOT_INFO) });

    BOOT_INFO_PTR.store(&raw mut BOOT_INFO as usize, Ordering::SeqCst);

    mm::buddy::set_verbose(EARLY_VERBOSE.load(Ordering::Relaxed));
    mm::init_with_map(unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() }, hhdm_offset as usize);
    mm::buddy::set_verbose(false);
    early_mark(2);
    #[cfg(target_arch = "aarch64")]
    early_nomap_a64(hhdm_offset as u64);
    #[cfg(target_arch = "aarch64")]
    early_dma_cache(hhdm_offset as u64);
    kexec::prevlog::replay();

    // x86_64 LAPIC timer debug knobs: `timer.dead_delay=<cpu>` stalls once
    // inside that CPU's one-shot -> periodic switch, `timer.fixmask` (default
    // 7) enables fix bit0 (reload count), bit1 (check_alive recovery) and bit2 (stale deadline ignored).
    #[cfg(target_arch = "x86_64")]
    {
        extern "C" { fn arch_timer_debug(delay_cpu: i32, fixmask: u32); }
        let d = cmdline_knob("timer.dead_delay").and_then(parse_num).map_or(-1, |v| v as i32);
        let m = cmdline_knob("timer.fixmask").and_then(parse_num).map_or(7, |v| v as u32);
        unsafe { arch_timer_debug(d, m); }
    }
    // `sched.wakestat=1`: per-thread wake census and the useful/spurious
    // table of `/proc/wakestat` (sched::gdwake). The per-site wake counts
    // there are always on.
    // `x86.sysret=0`: syscall exits use iretq only (sysretq fast path off).
    #[cfg(target_arch = "x86_64")]
    {
        extern "C" { fn arch_set_sysret(on: bool); }
        unsafe { arch_set_sysret(cmdline_knob("x86.sysret").map_or(true, |v| v != "0")); }
    }
    if let Some(c) = cmdline_knob("sched.errtrace") { sched::set_errtrace(c); }
    // `mm.prefarr=0` (default 1): fall back to the PAGE_REFS tree instead of dense per-frame reference counts (mm/src/pageref.rs).
    // `mm.refaudit=1`: /proc/lockstat recounts PTE references against them.
    if cmdline_knob("mm.prefarr").map_or(true, |v| v != "0") {
        mm::pageref::enable_array(unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() });
    }
    // `mm.failinj=2` (test only): the background page-cache task gets no heap memory (mm/src/failinj.rs);
    // `3`: nor does any task's write-back get its buffers.
    if cmdline_knob("mm.failinj").map_or(false, |v| v == "2" || v == "3") { mm::failinj::set_bg_all(true); }
    if cmdline_knob("mm.failinj").map_or(false, |v| v == "3") { mm::failinj::set_wb_all(true); }
    // `mm.forkskip=0` (default 1): fork copies every resident page of read-only private file/VMO mappings too.
    mm::cow::set_forkskip(cmdline_knob("mm.forkskip").map_or(true, |v| v != "0"));
    // `mm.failinj=1` (test only, default off): /proc/sys/vm/failnth fails the Nth mm allocation (mm/src/failinj.rs).
    if cmdline_knob("mm.failinj").map_or(false, |v| v == "1") { mm::failinj::ENABLED.store(true, Ordering::Relaxed); }
    // `aio=1` (default off): Linux AIO, io_setup and the calls after it (kernel/src/aio.rs).
    if cmdline_knob("aio").map_or(false, |v| v == "1") { syscall::aio::enable(); }
    // `io_uring=1` (default off): io_uring (kernel/src/uring.rs).
    if cmdline_knob("io_uring").map_or(false, |v| v == "1") { syscall::uring::enable(); }
    // `kmem.failinj=1` (test only, default off): /proc/sys/vm/kfail fails kernel-heap/buddy allocations of the writer's tgid (mm/src/kfail.rs).
    if cmdline_knob("kmem.failinj").map_or(false, |v| v == "1") {
        mm::kfail::set_tgid_hook(|| sched::current_tgid() as u32);
        mm::kfail::ENABLED.store(true, Ordering::Relaxed);
    }
    // `kalloc.kill=1` (default off): a failed allocation without an error path ends the process, not the machine, where that is safe.
    sched::oom::set_kalloc_kill(cmdline_knob("kalloc.kill").map_or(false, |v| v == "1"));
    if sched::oom::kalloc_kill_on() { mm::kfail::set_locked_hook(kfail_under_lock); }
    mm::vmm::set_fault_around(
        cmdline_knob("mm.fawin").and_then(|v| v.parse().ok()).unwrap_or(16),
        cmdline_knob("mm.faalign").map_or(false, |v| v != "0"));
    syscall::TMP_PRIVATE_LAZY.store(cmdline_knob("mm.tmplazy").map_or(false, |v| v != "0"), core::sync::atomic::Ordering::Relaxed);
    // `mm.shmmax_mb=N` (default 0, no limit): shared anonymous memory, System V segments, memfds and built-in tmpfs together.
    mm::shmem::set_limit(cmdline_knob("mm.shmmax_mb").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).saturating_mul((1 << 20) / mm::buddy::PAGE_SIZE));
    let faadapt = cmdline_knob("mm.faadapt").map_or(false, |v| v != "0");
    mm::vmm::set_fault_adapt(faadapt);
    mm::vmm::set_fault_run(cmdline_knob("mm.farun").map_or(false, |v| v != "0"));
    serial_print_str(if faadapt { "[mm] fault-around: adaptive growth on\n" } else { "[mm] fault-around: adaptive growth off\n" });
    mm::pageref::REFAUDIT.store(cmdline_knob("mm.refaudit").map_or(false, |v| v != "0"), Ordering::Relaxed);
    if cmdline_knob("mm.pcp").map_or(false, |v| v == "0") { mm::buddy::pcp_disable(); }
    if cmdline_knob("mm.kshrink").map_or(false, |v| v == "1") { mm::shrink::PRESSURE_ON.store(true, core::sync::atomic::Ordering::Relaxed); }
    if cmdline_knob("mm.mag").map_or(false, |v| v == "0") { mm::slab::mag_disable(); }
    // `sched.killunwind=` (default 1; 0 turns it off): killed threads leave their system call by themselves
    // (sched/src/killunwind.rs).
    sched::killunwind::set_on(cmdline_knob("sched.killunwind").map_or(true, |v| v != "0"));
    // `sched.rt=1` (default 0): real-time priorities and SCHED_IDLE have an effect (sched/src/rt.rs).
    sched::rt::set_on(cmdline_knob("sched.rt").map_or(false, |v| v != "0"));
    if cmdline_knob("sched.fsctx").map_or(false, |v| v == "0") { sched::fsctx::set_enabled(false); }
    if let Some(c) = cmdline_knob("mm.pagein_eio") { sched::set_pagein_eio(c); }
    sched::gdwake::set_log(cmdline_knob("sched.wakelog").map_or(false, |v| v != "0"));
    #[cfg(target_arch = "x86_64")]
    if let Some(v) = cmdline_knob("tlb.ipicast") { arch_x86_64::paging::IPICAST_OFF.store(v == "0", core::sync::atomic::Ordering::Relaxed); }
    if let Some(v) = cmdline_knob("tasktab.failgrow") { mm::tasktab::INJECT_FAIL.store(v.parse().unwrap_or(0), Ordering::Relaxed); }
    if let Some(v) = cmdline_knob("tlb.off") { mm::paging::TLB_OFF.store(v.parse().unwrap_or(0), Ordering::Relaxed); }
    sched::prof::set_enabled(cmdline_knob("sched.prof").map_or(false, |v| v != "0"));
    sched::gdwake::set_enabled(cmdline_knob("sched.wakestat").map_or(false, |v| v != "0"));
    // `sched.wakeidx=0`: poll-channel wake scans walk every parked task (the
    // pre-lane-wakescan scan); `=2`: the same, counting the wake index's
    // misses (`/proc/wakestat` `# wakeidx ... miss`), for A/B and checking.
    sched::runqueue::WAKE_IDX.store(match cmdline_knob("sched.wakeidx") {
        Some("0") => 0, Some("2") => 2, _ => 1 }, Ordering::Relaxed);
    // `epoll.ready=0`: epoll_wait re-probes every interest after every wake
    // (the pre-lane-epollready loop), for A/B runs.
    syscall::EPOLL_READY.store(cmdline_knob("epoll.ready").map_or(true, |v| v != "0"), Ordering::Relaxed);
    // `epoll.kids=0`: a nested registration on the ready list is probed
    // whole on every pass (the pre-lane-epollcost rule), for A/B runs.
    syscall::EPOLL_KIDS.store(cmdline_knob("epoll.kids").map_or(true, |v| v != "0"), Ordering::Relaxed);
    // `poll.ready=0`: poll()/ppoll() park with the old re-probe-everything
    // loop instead of a wake listener (A/B runs, lane epollabi).
    syscall::POLL_READY.store(cmdline_knob("poll.ready").map_or(true, |v| v != "0"), Ordering::Relaxed);

    // `idlestat=1`: per-10 s idle census ([IDLESTAT]/[WAKE] lines) for power work.
    sched::idlestat::set_enabled(cmdline_knob("idlestat").map_or(false, |v| v == "1"));

    // P-state knobs (cpu.pstate / cpu.hwp / cpu.turbo / cpu.perf / cpu.epp),
    // applied per CPU inside arch init.
    #[cfg(target_arch = "x86_64")]
    {
        let k = |n: &str| cmdline_knob(n).and_then(parse_num);
        arch_x86_64::cpufreq::configure(k("cpu.pstate"), k("cpu.hwp"), k("cpu.turbo"), k("cpu.perf"), k("cpu.epp"));
        arch_x86_64::cpuidle::configure(cmdline_knob("idle"), cmdline_knob("cpuidle.off"), cmdline_knob("cpuidle.max"),
            k("intel_idle.max_cstate"), k("idle.max_latency_us"), cmdline_knob("cpuidle.governor"));
        arch_x86_64::cpuidle::set_force(k("cpuidle.force").unwrap_or(0) != 0);
        arch_x86_64::cpufreq::set_msrtest(k("cpu.msrtest").unwrap_or(0) != 0);
        // `svm.probe=0`: skip the AMD SVM probe and per-CPU enable self-test.
        arch_x86_64::svm::configure(k("svm.probe"));
    }
    if boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "idmap=off")) { sched::ns::set_idmap_off(); }
    if boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "pidns.zaptest=1")) { sched::pidns::set_zaptest(); }
    // `apic.x2apic=1`: run the local APICs in x2APIC mode even when no APIC
    // ID needs it (tests the mode firmware and kexec hand-offs leave us in).
    #[cfg(target_arch = "x86_64")]
    arch_x86_64::smp::set_nosmp(boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "nosmp")));
    #[cfg(target_arch = "x86_64")]
    {
        let v = cmdline_knob("apic.x2apic");
        arch_x86_64::apic::set_force_x2apic(v.map_or(false, |v| v != "0"));
        arch_x86_64::apic::set_disable_x2apic(v.map_or(false, |v| v == "0"));
        arch_x86_64::steal::set_allowed(cmdline_knob("stealtime").map_or(true, |v| v != "0"));
        arch_x86_64::pveoi::set_allowed(cmdline_knob("pveoi").map_or(true, |v| v != "0"));
        arch_x86_64::pvclock::set_allowed(cmdline_knob("pvclock").map_or(true, |v| v != "0"));
        arch_x86_64::timer::set_tscdeadline_allowed(cmdline_knob("timer.tscdeadline").map_or(true, |v| v != "0"));
    }
    // `pan=strict|audit|off` on x86_64 drives SMAP (see the aarch64 knob below):
    // read before arch init, which sets CR4.SMAP from it (or drops it to off
    // on a CPU without SMAP).
    #[cfg(target_arch = "x86_64")]
    sched::uaccess::PAN_MODE.store(match cmdline_knob("pan") {
        Some("off") | Some("0") => 0,
        Some("audit") => sched::uaccess::PAN_AUDIT,
        _ => sched::uaccess::PAN_STRICT,
    }, Ordering::Relaxed);
    // Limine hands the command line over apart from the boot info: without this, the options that the architecture code
    // reads with `BootInfo::cmdline` worked on a direct boot (kexec, `-kernel`) alone.
    if let Some(c) = boot_cmdline() {
        let b = core::ptr::addr_of_mut!(BOOT_INFO);
        unsafe { (*b).cmdline_ptr = c.as_ptr() as u64; (*b).cmdline_len = c.len() as u64; }
    }
    #[cfg(target_arch = "x86_64")] { arch_x86_64::init(unsafe { &*core::ptr::addr_of!(BOOT_INFO) }); }
    // FADT power-off/reset registers, read while the tables are intact.
    #[cfg(target_arch = "x86_64")]
    unsafe { power::init_acpi((*core::ptr::addr_of!(BOOT_INFO)).rsdp_addr, hhdm_offset); }
    early_mark(9);
    // Which PCI buses are worth a probe: before the first walk over them, the USB handoff.
    #[cfg(target_arch = "x86_64")]
    drivers::pci::init_root_buses(unsafe { (*core::ptr::addr_of!(BOOT_INFO)).rsdp_addr }, hhdm_offset, cmdline_knob("pci.scan") == Some("flat"));
    // USB legacy (BIOS SMM) ownership of every xHCI/EHCI ends here, before
    // the i8042 probe, as Linux's PCI-fixup-time `quirk_usb_early_handoff`
    // does (`usb.early_handoff=0` defers it to the xHCI driver again).
    #[cfg(target_arch = "x86_64")]
    if !boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "usb.early_handoff=0")) {
        drivers::usb_hcd::early_handoff_all();
    }
    if boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "usb.tbxhci=0")) {
        drivers::usb_hcd::disable_controller_gone_guard();
    }
    early_mark(10);
    // PS/2 controller: probed (or ruled out by the FADT) before anything
    // trusts IRQ 1.
    #[cfg(target_arch = "x86_64")]
    {
        // `i8042.fadt_absent=1` simulates a FADT that clears the 8042 bit
        // (HP laptops do), to exercise the probe-anyway path.
        let forced = boot_cmdline().map_or(false, |c| c.contains("i8042.fadt_absent=1"));
        if boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "i8042.off=1")) {
            arch_x86_64::keyboard::init_disabled();
        } else {
            arch_x86_64::keyboard::init(if forced { Some(false) } else { power::acpi_has_8042() });
        }
        early_mark(11);
        // Which bus the touchpad is on (PS/2, SMBus, I2C-HID): ACPI ids, logged.
        arch_x86_64::psmouse::scan_acpi(unsafe { (*core::ptr::addr_of!(BOOT_INFO)).rsdp_addr }, hhdm_offset);
        early_mark(12);
    }
    // `pan=strict|audit|off` (aarch64 FEAT_PAN, default strict): what a raw kernel access to
    // user memory outside sched::uaccess does — kill the task, log once per
    // PC and allow, or PAN not used at all. arch init drops it to off on a
    // CPU without the feature.
    #[cfg(target_arch = "aarch64")]
    sched::uaccess::PAN_MODE.store(match cmdline_knob("pan") {
        Some("off") | Some("0") => 0,
        Some("audit") => sched::uaccess::PAN_AUDIT,
        Some("strict") => sched::uaccess::PAN_STRICT,
        _ => sched::uaccess::PAN_STRICT,
    }, Ordering::Relaxed);
    #[cfg(target_arch = "aarch64")] arch_aarch64::its::diag2_arm(cmdline_knob("its.diag2") == Some("1"));
    #[cfg(target_arch = "aarch64")] { arch_aarch64::init(unsafe { &*core::ptr::addr_of!(BOOT_INFO) }); }
    #[cfg(target_arch = "aarch64")] kexec::return_boot_fdt();

    // The wall clock's epoch, from the board's battery clock, now that the
    // monotonic counter is running (arch init started the timer). Without a
    // readable RTC, CLOCK_REALTIME counts from the boot instant.
    time_init();
    kfacil_init(hhdm_offset);
    // Spawns need the task table that kfacil_init maps.
    if let Some(ms) = cmdline_knob("panic.test").and_then(|v| v.parse::<usize>().ok()) {
        let _ = sched::spawn_with_arg(panic_test_thread, ms);
    }
    if let Some(ms) = cmdline_knob("fault.test").and_then(|v| v.parse::<usize>().ok()) {
        let _ = sched::spawn_with_arg(fault_test_thread, ms);
    }
    if cmdline_knob("sched.keyselftest").map_or(false, |v| v != "0") { sched::gdwake::key_selftest_start(); }
    #[cfg(all(target_arch = "aarch64", not(any(feature = "rpi5", feature = "raspi4b"))))]
    a64_its_init();
    early_mark(13);

    // aarch64: SIMD and UART are now available. Run DTB fallback search if Limine
    // didn't provide uart_base/pci_ecam_base via its DTB request.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        if is_limine && (BOOT_INFO.uart_base == 0 || BOOT_INFO.pci_ecam_base == 0) {
            serial_print_str("[MAIN] DTB not found via Limine, searching in RAM...\n");
            // The scan and parse ran before the allocator was seeded
            // (`early_dtb_ram_scan`), so the blob's reserved ranges are
            // already out of the buddy; only uart/ecam are applied here, at
            // the same point in boot as before.
            let found = match *EARLY_RAM_DTB.lock() {
                Some((phys, uart, ecam)) => {
                    serial_print_str("[MAIN] Found DTB in RAM at ");
                    serial_print_hex(phys);
                    serial_print_str("\n");
                    if BOOT_INFO.uart_base == 0 { BOOT_INFO.uart_base = uart; }
                    if BOOT_INFO.pci_ecam_base == 0 { BOOT_INFO.pci_ecam_base = ecam; }
                    true
                }
                None => false,
            };
            if !found {
                serial_print_str("[MAIN] DTB search failed.\n");
                // UART is always at 0x09000000 on QEMU virt regardless of highmem setting.
                // Real Raspberry Pi 5 firmware always hands off a DTB, so this fallback is
                // only ever reached under QEMU (direct boot with no -dtb, or UEFI+ACPI-only
                // boot) — a --rpi5 build must still land here with a QEMU-valid address,
                // not the real hardware's UART MMIO address, or it hard-hangs in QEMU.
                if BOOT_INFO.uart_base == 0 { BOOT_INFO.uart_base = 0x09000000; }
                // Try ACPI MCFG for ECAM — QEMU UEFI boot provides ACPI, not DTB.
                // The ECAM base moved to 0x4010000000 in QEMU 5.0+ (highmem=on default).
                if BOOT_INFO.pci_ecam_base == 0 && BOOT_INFO.rsdp_addr != 0 {
                    let ecam = boot::acpi::find_ecam_base(BOOT_INFO.rsdp_addr, hhdm_offset);
                    if ecam != 0 {
                        serial_print_str("[MAIN] ECAM found via ACPI MCFG at 0x");
                        serial_print_hex(ecam as usize);
                        serial_print_str("\n");
                        BOOT_INFO.pci_ecam_base = ecam;
                    } else {
                        serial_print_str("[MAIN] ACPI MCFG ECAM not found; skipping PCI.\n");
                    }
                }
            }
        }
    }

    // NOW we can print safely
    serial_print_str("[MAIN] Architecture initialized.\n");

    if is_limine {
        serial_print_str("[MAIN] Limine boot info parsed. Memmap len: ");
        serial_print_hex(unsafe { BOOT_INFO.memory_map_len });
        serial_print_str(" HHDM: ");
        serial_print_hex(hhdm_offset as usize);
        serial_print_str("\n");
        // The whole map, once: which physical ranges the buddy owns and
        // which it must never touch is the first question of every
        // memory-corruption post-mortem, and it changes with guest RAM size.
        for r in unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() } {
            serial_print_str("[MEMMAP] ");
            serial_print_hex(r.base as usize);
            serial_print_str(" +");
            serial_print_hex(r.length as usize);
            serial_print_str(match r.kind {
                boot::MemoryType::Available       => " usable\n",
                boot::MemoryType::AcpiReclaimable => " acpi-reclaimable\n",
                boot::MemoryType::AcpiNvs         => " acpi-nvs\n",
                boot::MemoryType::BadMemory       => " bad\n",
                _                                 => " reserved\n",
            });
        }
        serial_print_str("[MEMMAP] buddy pages total=");
        serial_print_hex(mm::buddy::total_pages());
        serial_print_str("\n");
        log_memmap_sanitize();
        serial_print_str("[MAIN] UART base: ");
        serial_print_hex(unsafe { BOOT_INFO.uart_base as usize });
        serial_print_str(" PCI ECAM: ");
        serial_print_hex(unsafe { BOOT_INFO.pci_ecam_base as usize });
        serial_print_str("\n");
    }

    // Initialize PCI
    if unsafe { (*core::ptr::addr_of!(BOOT_INFO)).pci_ecam_base } != 0 {
        let pci_phys = unsafe { (*core::ptr::addr_of!(BOOT_INFO)).pci_ecam_base as usize };
        let pci_virt = pci_phys + hhdm_offset as usize;
        serial_print_str("[MAIN] Initializing PCI ECAM at ");
        serial_print_hex(pci_phys);
        serial_print_str("\n");
        // On aarch64 the ECAM is not covered by Limine's HHDM (HHDM only maps RAM).
        // Map the bus-0 ECAM window (1 bus × 32 devs × 8 fns × 4 KiB = 1 MiB) with
        // device-nGnRE attributes so PCI config-space reads don't fault.
        // We round up to 2 MiB so the mapping fills exactly one L2 page table entry.
        // Buses beyond 0 (behind PCI-to-PCI bridges) need their 1 MiB slices
        // too: map up to the window's last bus (DTB bus-range, else ACPI MCFG).
        #[cfg(target_arch = "aarch64")]
        let max_bus = boot::device_tree::pci_bus_range().map(|(_, e)| e)
            .or_else(boot::acpi::mcfg_end_bus).unwrap_or(0);
        #[cfg(target_arch = "aarch64")]
        unsafe {
            let bytes = ((max_bus as usize + 1) << 20).next_multiple_of(0x0020_0000);
            arch_aarch64::map_mmio_range(pci_phys, bytes, hhdm_offset as usize);
            serial_print_str("[MAIN] PCI ECAM buses 0-");
            serial_print_hex(max_bus as usize);
            serial_print_str("\n");
        }
        #[cfg(target_arch = "aarch64")]
        drivers::pci::set_max_bus(max_bus);
        drivers::pci::init_pci(pci_virt);
        drivers::usb_hcd::early_quiesce();
    }
    early_mark(14);

    // NOW we can print
    serial_print_str("[MAIN] Architecture initialized.\n");

    if is_limine {
        serial_print_str("[MAIN] Limine boot info parsed. Memmap len: ");
        serial_print_hex(unsafe { BOOT_INFO.memory_map_len });
        serial_print_str(" HHDM: ");
        serial_print_hex(hhdm_offset as usize);
        serial_print_str("\n");
        // The whole map, once: which physical ranges the buddy owns and
        // which it must never touch is the first question of every
        // memory-corruption post-mortem, and it changes with guest RAM size.
        for r in unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() } {
            serial_print_str("[MEMMAP] ");
            serial_print_hex(r.base as usize);
            serial_print_str(" +");
            serial_print_hex(r.length as usize);
            serial_print_str(match r.kind {
                boot::MemoryType::Available       => " usable\n",
                boot::MemoryType::AcpiReclaimable => " acpi-reclaimable\n",
                boot::MemoryType::AcpiNvs         => " acpi-nvs\n",
                boot::MemoryType::BadMemory       => " bad\n",
                _                                 => " reserved\n",
            });
        }
        serial_print_str("[MEMMAP] buddy pages total=");
        serial_print_hex(mm::buddy::total_pages());
        serial_print_str("\n");
        log_memmap_sanitize();
        serial_print_str("[MAIN] UART base: ");
        serial_print_hex(unsafe { BOOT_INFO.uart_base as usize });
        serial_print_str(" PCI ECAM: ");
        serial_print_hex(unsafe { BOOT_INFO.pci_ecam_base as usize });
        serial_print_str("\n");
    }

    // Debug HHDM setup
    serial_print_str("[MM] Initializing memory management with HHDM offset: ");
    serial_print_hex(hhdm_offset as usize);
    serial_print_str("\n");

    unsafe {
        let bi = &*core::ptr::addr_of!(BOOT_INFO);
        if bi.framebuffer_base != 0 {
            serial_print_str("[MAIN] Initializing framebuffer console: ");
            serial_print_hex(bi.framebuffer_base as usize);
            serial_print_str(" ");
            print_number(bi.framebuffer_width);
            serial_print_str("x");
            print_number(bi.framebuffer_height);
            serial_print_str(" pitch=");
            print_number(bi.framebuffer_pitch);
            serial_print_str("\n");

            // Set VFS framebuffer info for DRM driver
            let width = bi.framebuffer_width;
            let height = bi.framebuffer_height;

            // Same accessor `arch_aarch64::init` mapped with, so the console
            // can never draw against a stride the mapping did not cover.
            let pitch_bytes = bi.framebuffer_pitch_bytes() as u32;

            vfs_server::set_framebuffer(bi.framebuffer_base, width, height, pitch_bytes);
            
            // Also set it in the framebuffer driver for KMS integration
            drivers::framebuffer::set_boot_framebuffer(bi.framebuffer_base, width, height, pitch_bytes);

            // Verify it was set
            if drivers::framebuffer::get_hardware_fb_info().is_some() {
                serial_print_str("[MAIN] BOOT_FB registered successfully\n");
            } else {
                serial_print_str("[MAIN] BOOT_FB registration FAILED\n");
            }
            let fb_virt = if cfg!(target_arch = "aarch64") {
                0xFFFF_A000_0000_0000 + (bi.framebuffer_base as usize & 4095)
            } else {
                mm::phys_to_virt(bi.framebuffer_base as usize)
            };
            serial_print_str("[MAIN] Framebuffer virtual address: ");
            serial_print_hex(fb_virt);
            serial_print_str("\n");

            // ── Raspberry Pi framebuffer: evict the cacheable aliases ────────
            //
            // The surface is mapped Normal-NonCacheable at fb_virt, but the same
            // physical pages are ALSO covered by the 1 GiB Normal Write-Back
            // block descriptors `entry_aarch64.s` installs — once identity
            // (TTBR0, L0[0]) and once through the HHDM (TTBR1, L0[256]). Nothing
            // reads or writes the framebuffer through those aliases, which is
            // what makes the mismatched attributes survivable, but a line pulled
            // in speculatively before the reservation took effect would shadow
            // the first frame. One `dc civac` sweep forecloses that whole class
            // of "stale pixels on the one hardware boot" for well under a
            // millisecond: 8.3 MB at a 64-byte line is ~130k operations.
            //
            // Covers RPI_FB_RESERVE_LEN, not `pitch * height` — the allocation
            // may be twice as tall as the visible area.
            //
            // Runs here rather than in `arch_aarch64::init`, which maps the
            // framebuffer *before* `exception::init` installs VBAR_EL1; a fault
            // there would be a silent hang with no vectors to report it.
            #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b")))]
            {
                // Identical accessor to the one `arch_aarch64::init` mapped
                // with — the sweep can no longer outrun the mapping.
                let sweep = bi.framebuffer_bytes();
                arch_aarch64::arch_dcache_clean_inval_range(fb_virt, sweep);
                serial_print_str("[MBOX] dcache sweep ");
                serial_print_hex(sweep);
                serial_print_str("\n");

                // Readback probe: prove the mapping lands on real, writable
                // memory before the console starts trusting it. A wrong
                // bus→physical conversion produces a mapping that reads back
                // something other than what was written (or faults), and this
                // says so in one line instead of costing a second boot.
                let p = fb_virt as *mut u32;
                let last = (sweep / 4).saturating_sub(1);
                p.write_volatile(0xA5A5_5A5A);
                p.add(last).write_volatile(0x5A5A_A5A5);
                core::arch::asm!("dsb sy", options(nostack, preserves_flags));
                serial_print_str("[MBOX] fbrb first=");
                serial_print_hex(p.read_volatile() as usize);
                serial_print_str(" last=");
                serial_print_hex(p.add(last).read_volatile() as usize);
                serial_print_str("\n");
            }

            early_mark(15);
            early_fb_report();
            if boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "fbcon=0")) {
                serial_print_str("[MAIN] fbcon=0: framebuffer console NOT started (serial and the persistent log only)\n");
            } else {
                drivers::framebuffer::init_kernel_fb(
                    fb_virt as *mut u32,
                    width as usize,
                    height as usize,
                    pitch_bytes as usize,
                );
            }

            // ── Pixel-order reference bars ───────────────────────────────────
            //
            // Red, green and blue in vertical thirds across the top of the
            // screen, painted straight into the surface after the console has
            // cleared it, and held long enough to photograph.
            //
            // `SET_PIXEL_ORDER` takes 0 for BGR and 1 for RGB, and which one
            // matches this console is the single thing in the whole design that
            // serial output cannot settle: `drivers::framebuffer` composes
            // colours as 0x00RRGGBB, and whether the firmware scans those bytes
            // out as red-first depends on a value we had to guess. A photograph
            // settles it. The Pi 5's SD card has to be physically moved between
            // machines to reflash, so three seconds of boot time is a very cheap
            // substitute for a second round trip. Set the hold to 0 to disable.
            //
            // Vertical thirds rather than horizontal bands so left-to-right
            // order is unambiguous in the photo; the console keeps drawing over
            // them from the top-left as boot proceeds, which is fine.
            #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b")))]
            {
                const BAR_HOLD_SECS: u64 = 3;
                const BAR_ROWS: usize = 128;
                let stride = pitch_bytes as usize / 4;
                let p = fb_virt as *mut u32;
                let w = width as usize;
                let rows = if (height as usize) < BAR_ROWS { height as usize } else { BAR_ROWS };
                for y in 0..rows {
                    for x in 0..w {
                        let c = if x < w / 3 {
                            0x00FF_0000 // red
                        } else if x < 2 * w / 3 {
                            0x0000_FF00 // green
                        } else {
                            0x0000_00FF // blue
                        };
                        p.add(y * stride + x).write_volatile(c);
                    }
                }
                core::arch::asm!("dsb sy", options(nostack, preserves_flags));
                serial_print_str("[MBOX] colour bars: RED GREEN BLUE left-to-right, holding\n");
                if BAR_HOLD_SECS > 0 {
                    let f: u64;
                    core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack));
                    let hz = if f == 0 { 100_000_000 } else { f };
                    let start: u64;
                    core::arch::asm!("mrs {}, cntvct_el0", out(reg) start, options(nomem, nostack));
                    loop {
                        let now: u64;
                        core::arch::asm!("mrs {}, cntvct_el0", out(reg) now, options(nomem, nostack));
                        if now.wrapping_sub(start) >= hz * BAR_HOLD_SECS { break; }
                        core::hint::spin_loop();
                    }
                }
            }
            serial_print_str("[MAIN] Framebuffer console initialized.\n");
        } else {
            // No bootloader-provided framebuffer.  This is the normal case on
            // AArch64 with virtio-gpu-pci: unlike x86 virtio-vga, it exposes no
            // VGA/GOP linear framebuffer for Limine to report.  Bring up the
            // VirtIO GPU ourselves and create a scanout-backed RAM surface so the
            // kernel console has somewhere to draw.
            serial_print_str("[MAIN] No bootloader framebuffer; trying VirtIO GPU...\n");
            // Defaults used only if the GPU does not report a preferred mode;
            // setup_console_framebuffer returns the dimensions actually programmed.
            const DEFAULT_WIDTH: u32 = 1024;
            const DEFAULT_HEIGHT: u32 = 768;
            if let Some((fb_phys, fb_virt, width, height, pitch_bytes)) =
                drivers::vgpu::console_setup(DEFAULT_WIDTH, DEFAULT_HEIGHT)
            {
                serial_print_str("[MAIN] VirtIO GPU framebuffer at phys=");
                serial_print_hex(fb_phys as usize);
                serial_print_str(" virt=");
                serial_print_hex(fb_virt);
                serial_print_str(" ");
                print_number(width);
                serial_print_str("x");
                print_number(height);
                serial_print_str("\n");

                console_attach_fb(fb_phys, fb_virt, width, height, pitch_bytes);
                serial_print_str("[MAIN] VirtIO GPU framebuffer console initialized.\n");
            } else {
                serial_print_str("[MAIN] No VirtIO GPU framebuffer available.\n");
            }
        }
        
        // Bring up the VT layer now that the framebuffer console (bootloader
        // or VirtIO GPU) has had its chance to init — covers both branches
        // above, and is harmless if neither produced a framebuffer.
        tty_server::vt::init();

        serial_print_str("\n[LEANDROS] Kernel starting... build ");
        serial_print_str(buildtag::build_tag());
        serial_print_str("\n");
        serial_print_str("[TRACE] boot_info_addr: ");
        serial_print_hex(boot_info_addr);
        serial_print_str("\n");

        // Seed the kernel CSPRNG before any user process exists, so
        // getrandom(2) and /dev/urandom never hand out unseeded output.
        // Entropy devices and boot-provided seeds go in first: virtio-rng
        // (QEMU; registers itself as a reseed source too) and the DTB's
        // /chosen/rng-seed (QEMU virt, Raspberry Pi firmware). Both are
        // optional — absent, the CPU generator and jitter still seed it.
        drivers::virtio_rng::init();
        {
            let mut seed = [0u8; 64];
            let n = boot::device_tree::take_rng_seed(&mut seed);
            sched::random::add_boot_seed("dtb-rng-seed", &seed[..n]);
            seed.fill(0);
        }
        sched::random::init();

        init::init_task_main(bi);
    }
    
    loop { core::hint::spin_loop(); }
}

/// Hand a console framebuffer (from the GPU driver) to the VFS, the boot
/// framebuffer record and the kernel console. Shared tail of the no-bootloader
/// framebuffer path; the driver module attaches through the same sequence.
pub(crate) fn console_attach_fb(phys: u64, virt: usize, width: u32, height: u32, pitch_bytes: u32) {
    vfs_server::set_framebuffer(phys, width, height, pitch_bytes);
    drivers::framebuffer::set_boot_framebuffer(phys, width, height, pitch_bytes);
    // SAFETY: `virt` is the mapped framebuffer the driver just programmed.
    unsafe {
        drivers::framebuffer::init_kernel_fb(
            virt as *mut u32,
            width as usize,
            height as usize,
            pitch_bytes as usize,
        );
    }
    // A late attach (the virtio-gpu module, after `vt::init` ran): `init_kernel_fb` cleared the new surface,
    // so put the active VT's text back. False (and nothing painted) while the VT layer is not up yet,
    // which is the boot-time case.
    tty_server::vt::console_reattached();
}

/// Lane-kfacil kernel facilities that must exist before any user address
/// space or driver: the KVA window for ioremap/vmap (its top-level page-table
/// entry must be in the kernel root before the first user PML4 copies the
/// kernel half), the allocator's IRQ-context test for the atomic pool, and the
/// ACPI MCFG ECAM window for full PCI config space (x86_64).
fn kfacil_init(hhdm_offset: u64) {
    if !mm::kva::init() {
        panic!("[KVA] could not create the ioremap/vmap window (task table needs it)");
    } else {
        mm::kstack::init();
        mm::vheap::init();
        mm::kstack::set_extra_render(kstack_extra_render);
        if !sched::tasktab_init() { panic!("[KERN] tasktab: cannot map the task-table window"); }
        serial_print_str(&alloc::format!("[KERN] tasktab: cap {}/{}\n", mm::tasktab::cap(), sched::runqueue::MAX_TASKS));
    }
    early_stack_guard_install();
    #[cfg(target_arch = "x86_64")]
    {
        let n = arch_x86_64::gdt::install_ist_guards();
        serial_print_str(&alloc::format!("[KERN] IST stack guard pages installed: {}\n", n));
        // APs are up by now: drop any stale translation of the punched pages everywhere.
        mm::paging::tlb_shootdown_kernel();
    }
    kmod::init();
    mm::atomic_pool::set_irq_query(sched::irqctx::in_interrupt);
    #[cfg(target_arch = "x86_64")]
    {
        drivers::pci::init_ecam_from_acpi(unsafe { (*core::ptr::addr_of!(BOOT_INFO)).rsdp_addr }, hhdm_offset);
        for r in boot::acpi::mcfg_regions() {
            serial_print_str("[PCI] MCFG segment="); serial_print_hex(r.segment as usize);
            serial_print_str(" buses="); serial_print_hex(r.start_bus as usize);
            serial_print_str("-"); serial_print_hex(r.end_bus as usize);
            serial_print_str(" base="); serial_print_hex(r.base as usize);
            serial_print_str("\n");
        }
    }
    #[cfg(target_arch = "x86_64")]
    power::log_reset_cause();
    #[cfg(target_arch = "x86_64")]
    drivers::usb_hcd::early_quiesce();
    #[cfg(not(target_arch = "x86_64"))]
    let _ = hhdm_offset;
}

/// `panic.test=<ms>` (test knob): panic from a kernel thread after `ms`, to
/// check the report reaches serial with other CPUs running and IRQs live.
extern "C" fn panic_test_thread(ms: usize) -> ! {
    sched::kthread::msleep(ms as u64);
    stoptest::arm();
    panic!("panic.test: deliberate late panic");
}

/// `fault.test=<ms>` (test knob): like `panic.test`, but the thread takes a kernel fault that no handler can resolve: a
/// store to the last page of the address space, which is never mapped. The report must be as complete as a panic's.
extern "C" fn fault_test_thread(ms: usize) -> ! {
    sched::kthread::msleep(ms as u64);
    stoptest::arm();
    serial_print_str("fault.test: deliberate kernel fault\n");
    unsafe { core::ptr::write_volatile(0xffff_ffff_ffff_f000usize as *mut u64, 1); }
    panic!("fault.test: the store went through");
}

/// Board hook at the start of every fatal stop (panic, fatal fault):
/// rpi5 stops feeding the PM watchdog and re-arms its full timeout.
fn fatal_begin() {
    mm::vheap::disable();
    sched::clock::CLOCK.others_stop();
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    drivers::rpi_misc::panic_begin();
    #[cfg(target_arch = "x86_64")]
    drivers::fch_wdt::panic_begin();
}

/// After the fatal message is out and the log is saved: restart after `panic=<s>` seconds, or stay (0, and the default
/// except on the Pi 5, which restarts after 5 s). Then spin. A nested run comes here again when the restart itself faults.
fn fatal_end() -> ! {
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    if fatal_step(FatalStep::End) { drivers::rpi_misc::panic_end(); }
    if fatal_step(FatalStep::Restart) { power::panic_restart(); } else { power::panic_restart_failed(); }
    loop { core::hint::spin_loop(); }
}

/// The CPU (+ 1) that reports the end of this kernel: the first one to panic or to take a fatal fault.
static FATAL_CPU: AtomicUsize = AtomicUsize::new(0);
/// How often that CPU came here: the report itself may fault.
static FATAL_DEPTH: AtomicUsize = AtomicUsize::new(0);

/// Is this the panic of `alloc`'s error handler ("memory allocation of N bytes failed")? Looks at the start of the message only.
fn is_alloc_failure(info: &core::panic::PanicInfo) -> bool {
    use core::fmt::Write;
    const HEAD: &[u8] = b"memory allocation of ";
    struct Head { n: usize, same: bool }
    impl Write for Head {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for &b in s.as_bytes() {
                if self.n == HEAD.len() { return Err(core::fmt::Error); } // enough seen
                self.same &= HEAD[self.n] == b;
                self.n += 1;
            }
            Ok(())
        }
    }
    let mut h = Head { n: 0, same: true };
    let _ = write!(h, "{}", info.message());
    h.same && h.n == HEAD.len()
}

/// `kalloc.kill=1`: end the current process instead of the machine if that is safe (`sched::oom::kill_current_for_kalloc`);
/// returns if not. The call path goes to the log first: this is the place that needs an error path. Only for a context
/// that may sleep: no spin lock is held, the console's among them.
#[cold]
#[inline(never)]
fn nomem_or_kill(info: &core::panic::PanicInfo) {
    if !sched::oom::kalloc_kill_on() { return; }
    klog_alloc_failure(info);
    sched::oom::kill_current_for_kalloc();
}

/// `kalloc.kill=1` with an injected failure (`mm::kfail`): true where the process could not be ended, after a line with the call
/// path. Locks are held here, the console's perhaps too, so the line goes straight to the port.
#[cold]
#[inline(never)]
fn kfail_under_lock(size: usize) -> bool {
    use mm::buddy::{dbg_hex, dbg_str};
    if sched::oom::endable().is_some() { return false; }
    let mut bt = [0u64; 16];
    #[cfg(target_arch = "x86_64")]
    let n = arch_x86_64::idt::panic_backtrace(&mut bt);
    #[cfg(target_arch = "aarch64")]
    let n = arch_aarch64::exception::panic_backtrace(&mut bt);
    dbg_str(b"\n[kfail] under a lock: heap size "); dbg_hex(size); dbg_str(b" bt:");
    for a in &bt[..n] { dbg_str(b" "); dbg_hex(*a as usize); }
    dbg_str(b"\n");
    true
}

/// One line for a failed allocation: message and call path (addresses).
fn klog_alloc_failure(info: &core::panic::PanicInfo) {
    use core::fmt::Write;
    struct Out;
    impl Write for Out { fn write_str(&mut self, s: &str) -> core::fmt::Result { serial_print_str(s); Ok(()) } }
    let mut bt = [0u64; 12];
    #[cfg(target_arch = "x86_64")]
    let n = arch_x86_64::idt::panic_backtrace(&mut bt);
    #[cfg(target_arch = "aarch64")]
    let n = arch_aarch64::exception::panic_backtrace(&mut bt);
    let _ = write!(Out, "\nkalloc: {}, bt:", info.message());
    for a in &bt[..n] { let _ = write!(Out, " {:016x}", a); }
    serial_print_str("\n");
}

/// Mask interrupts (a timer IRQ must not park this CPU before the report is out) and claim the report. Returns how many
/// claims this CPU made: 1 = go on, more = the report failed. Any other CPU is parked here (Linux: `panic_smp_self_stop`);
/// it counts as stopped. Works on an exception stack and before the per-CPU block is set up.
fn fatal_claim() -> usize {
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("cli", options(nomem, nostack));
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("msr daifset, #0xf", options(nomem, nostack));
    }
    #[cfg(target_arch = "x86_64")]
    let me = unsafe { arch_x86_64::smp::arch_cpu_id_paranoid() } + 1;
    #[cfg(target_arch = "aarch64")]
    let me = unsafe { arch_aarch64::smp::arch_cpu_id() } + 1;
    match FATAL_CPU.compare_exchange(0, me, Ordering::AcqRel, Ordering::Acquire) {
        Err(owner) if owner != me => power::park_this_cpu(),
        _ => FATAL_DEPTH.fetch_add(1, Ordering::AcqRel) + 1,
    }
}

/// The parts of the way out, in their order. Each is begun once: when one of them faults, the nested run goes on with the
/// next, so the other CPUs are stopped and the log is saved whatever fails before.
#[derive(Clone, Copy)]
#[repr(usize)]
enum FatalStep {
    Board,
    #[cfg(target_arch = "x86_64")]
    Guest,
    EarlyText, Screen, StopCpus, Console, Staging, Header, Report, NestedHeader, KeepLog, SaveLog,
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    End,
    Restart,
}

/// Is it this call that begins `step`? Only the claiming CPU asks.
fn fatal_step(step: FatalStep) -> bool {
    static BEGUN: AtomicUsize = AtomicUsize::new(0);
    let bit = 1 << step as usize;
    BEGUN.fetch_or(bit, Ordering::AcqRel) & bit == 0
}

/// The first report and its argument, for the nested run if it was not begun. Written by the claiming CPU, once.
static FATAL_REPORT: AtomicUsize = AtomicUsize::new(0);
static FATAL_CTX: AtomicUsize = AtomicUsize::new(0);

fn fatal_first_report() {
    let f = FATAL_REPORT.load(Ordering::Relaxed);
    if f == 0 || !fatal_step(FatalStep::Report) { return; }
    let f: extern "C" fn(*const ()) = unsafe { core::mem::transmute(f) };
    stoptest::fault_here("report");
    f(FATAL_CTX.load(Ordering::Relaxed) as *const ());
}

/// What a panic and a fatal fault do first: the board's watchdog, the guest state.
fn fatal_stop() {
    stoptest::fault_here("begin");
    if fatal_step(FatalStep::Board) { fatal_begin(); }
    // A panic inside a guest-entry window must not leave GIF clear / SVME on (STGI + SVME off).
    #[cfg(target_arch = "x86_64")]
    if fatal_step(FatalStep::Guest) {
        arch_x86_64::kvm::svm::emergency_disable();
        arch_x86_64::pv_disable_self();
    }
}

/// Before the console exists the only way out besides serial is the early framebuffer text (boot/src/earlyfb.rs): say there
/// what happened, knob or not. Allocates nothing and takes no lock it could deadlock on.
fn fatal_early_text() {
    if !fatal_step(FatalStep::EarlyText) || !boot::earlyfb::fatal_begin(boot::earlyfb::RED) { return; }
    use core::fmt::Write;
    let stage = boot::earlyfb::last_stage();
    if FATAL_REPORT.load(Ordering::Relaxed) == report_panic as *const () as usize {
        let info = unsafe { &*(FATAL_CTX.load(Ordering::Relaxed) as *const core::panic::PanicInfo) };
        let _ = write!(boot::earlyfb::Writer, "KERNEL PANIC before the console (last boot stage {}):\n", stage);
        boot::earlyfb::set_color(boot::earlyfb::WHITE);
        let _ = write!(boot::earlyfb::Writer, "{}\n", info.message());
        if let Some(loc) = info.location() {
            let _ = write!(boot::earlyfb::Writer, "at {}:{}:{}\n", loc.file(), loc.line(), loc.column());
        }
    } else {
        let _ = write!(boot::earlyfb::Writer, "KERNEL FAULT before the console (last boot stage {}); details on the serial line\n", stage);
    }
    boot::earlyfb::puts(if power::panic_restarts() { "photograph this screen: it restarts.\n" } else { "photograph this screen. Halted.\n" });
}

/// Stop the other CPUs and take the screen: the console is this CPU's alone afterwards. Waits for no lock, allocates nothing.
fn fatal_take_console() {
    // Take the framebuffer back before printing anything. The console yields
    // the scanout to a DRM master (drivers/src/framebuffer.rs), and nothing is
    // going to give it back, so a panic during a graphical session would reach
    // the serial line and nothing else. Two atomic stores, no locks — the
    // panicking thread may already hold KERNEL_FB.
    if fatal_step(FatalStep::Screen) { drivers::framebuffer::console_force_reclaim(); }
    // Park the other CPUs so none can hold the slab or console lock the
    // report (or the heap) needs. Bounded, allocation-free.
    static MISSING: AtomicUsize = AtomicUsize::new(0);
    if fatal_step(FatalStep::StopCpus) {
        stoptest::go();
        MISSING.store(power::panic_stop_other_cpus(), Ordering::Relaxed);
    }
    if fatal_step(FatalStep::Console) { console_after_stop(); }
    if fatal_step(FatalStep::Staging) { console_staging_disable_and_drain(); }
    if !fatal_step(FatalStep::Header) { return; }
    stoptest::report();
    serial_print_str("\n--- KERNEL PANIC ---\n");
    let missing = MISSING.load(Ordering::Relaxed);
    if missing != 0 {
        // aarch64 only: the stop is an interrupt, and these have them masked outside every lock's wait loop. It stays
        // pending and parks them as soon as they unmask.
        serial_print_str("CPUs that did not stop (mask): ");
        serial_print_hex(missing);
        serial_print_str("\n");
    }
    // Should the report never end, at least what led here is kept.
    kexec::prevlog::save(keptlog::Kind::Panic);
}

/// The report is out: save the log, then the screen, then the board's reset policy.
fn fatal_finish() -> ! {
    serial_print_str("\n--------------------\n");
    if fatal_step(FatalStep::KeepLog) { kexec::prevlog::save(keptlog::Kind::Panic); } // before the disk, which may hang
    if fatal_step(FatalStep::SaveLog) { klog::flush_panic(); }
    // Last on purpose: sending the text to a virtio-gpu host allocates, and a
    // stopped CPU may hold the allocator. Serial and the log are complete here.
    // Not at all before a restart: that must not depend on the allocator.
    if !power::panic_restarts() { drivers::framebuffer::panic_present(); }
    fatal_end()
}

/// Something on the way out failed. Do the parts that were not begun, up to saving the log, and go by the reset policy.
/// `second` is the report of the fault that led here. Every part and every report is begun once, so this ends even if each
/// of them fails.
fn fatal_nested(second: Option<(extern "C" fn(*const ()), *const ())>) -> ! {
    fatal_stop();
    fatal_early_text();
    fatal_take_console();
    fatal_first_report();
    if let Some((report, ctx)) = second { report(ctx); }
    if fatal_step(FatalStep::NestedHeader) { serial_print_str("\n--- NESTED KERNEL PANIC ---\n"); }
    if fatal_step(FatalStep::KeepLog) { kexec::prevlog::save(keptlog::Kind::Panic); }
    if fatal_step(FatalStep::SaveLog) { klog::flush_panic(); }
    fatal_end()
}

/// Stack for the report of a fatal fault: the exception stacks (8 KiB on x86_64, 16 KiB on aarch64) are too small for the
/// console and for writing the log, and the faulting task's own stack may be the thing that broke. One CPU gets here
/// ([`fatal_claim`]). When the report faults, `ctx` of that fault lies on this stack: the second report runs below it.
#[repr(C, align(16))]
struct FatalStack(core::cell::UnsafeCell<[u8; 65536]>);
unsafe impl Sync for FatalStack {}
static FATAL_STACK: FatalStack = FatalStack(core::cell::UnsafeCell::new([0; 65536]));

/// A CPU exception in the kernel that nothing can recover from: the same end as a panic. Stops the other CPUs (the faulting
/// one may hold any lock, so they would only pile up behind it), has the architecture `report` what it knows about `ctx`
/// (which stays valid: the stack it lies on is left alone), saves the log and resets or halts as a panic does.
#[no_mangle]
pub extern "C" fn kernel_fatal(report: extern "C" fn(*const ()), ctx: *const ()) -> ! {
    let mut depth = fatal_claim();
    let base = FATAL_STACK.0.get() as usize;
    let mut top = base + core::mem::size_of::<FatalStack>();
    if depth == 2 {
        let sp: usize;
        unsafe {
            #[cfg(target_arch = "x86_64")]
            core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
            #[cfg(target_arch = "aarch64")]
            core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        if (base..top).contains(&sp) {
            // Too little left: from the top, without the second report.
            if sp - base < 16384 { depth = 3; } else { top = sp & !15; }
        }
    }
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("mov rsp, {top}", "xor ebp, ebp", "call {f}", "ud2", top = in(reg) top, f = sym kernel_fatal_on_stack,
                         in("rdi") report, in("rsi") ctx, in("rdx") depth, options(noreturn));
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("mov sp, {top}", "mov x29, xzr", "mov x30, xzr", "b {f}", top = in(reg) top, f = sym kernel_fatal_on_stack,
                         in("x0") report, in("x1") ctx, in("x2") depth, options(noreturn));
    }
}

extern "C" fn kernel_fatal_on_stack(report: extern "C" fn(*const ()), ctx: *const (), depth: usize) -> ! {
    // A fault on the way out: say where, once.
    if depth > 1 { fatal_nested((depth == 2).then_some((report, ctx))); }
    FATAL_CTX.store(ctx as usize, Ordering::Relaxed);
    FATAL_REPORT.store(report as *const () as usize, Ordering::Relaxed);
    fatal_stop();
    fatal_early_text();
    fatal_take_console();
    fatal_first_report();
    fatal_finish()
}

/// `bt:` line of a report: raw return addresses, for addr2line. No heap, no lock.
#[no_mangle]
pub extern "C" fn print_backtrace(bt: *const u64, n: usize) {
    serial_print_str("bt:");
    for &a in unsafe { core::slice::from_raw_parts(bt, n) } {
        serial_print_str(" ");
        for sh in (0..16).rev() {
            let d = ((a >> (sh * 4)) & 0xf) as u8;
            let c = [if d < 10 { b'0' + d } else { b'a' + d - 10 }];
            serial_print_str(unsafe { core::str::from_utf8_unchecked(&c) });
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // A failed heap allocation: why it could not wait for memory, asked before anything here changes the answer. It says
    // whether the call site must take an error (a lock is held) or memory really ran out.
    let nomem = is_alloc_failure(info);
    let why = if nomem { sched::irqctx::sleep_forbidden_reason() } else { None };
    if nomem && why.is_none() && FATAL_CPU.load(Ordering::Acquire) == 0 { nomem_or_kill(info); }
    // A panic while panicking prints a fixed string; one on a second CPU parks it. Nothing below is re-entrant.
    if fatal_claim() > 1 { fatal_nested(None); }
    // SAFETY: only the claiming CPU comes here, once; the report runs after it on the same CPU.
    unsafe { FATAL_NOMEM = nomem.then_some(why); }
    FATAL_CTX.store(info as *const _ as usize, Ordering::Relaxed);
    FATAL_REPORT.store(report_panic as *const () as usize, Ordering::Relaxed);
    fatal_stop();
    fatal_early_text();
    fatal_take_console();
    fatal_first_report();
    fatal_finish()
}

/// The panic is that of a failed heap allocation; inside, why it could not wait for memory (None: it could).
static mut FATAL_NOMEM: Option<Option<&'static str>> = None;

/// `ctx` is the `PanicInfo`.
extern "C" fn report_panic(ctx: *const ()) {
    let info = unsafe { &*(ctx as *const core::panic::PanicInfo) };
    {
        // Format into a static buffer: no heap (the panic may be an OOM).
        use core::fmt::Write;
        struct Buf { b: [u8; 512], n: usize }
        impl Write for Buf {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                let room = self.b.len() - self.n;
                let k = s.len().min(room);
                self.b[self.n..self.n + k].copy_from_slice(&s.as_bytes()[..k]);
                self.n += k;
                Ok(())
            }
        }
        static mut PANIC_BUF: Buf = Buf { b: [0; 512], n: 0 };
        let buf = unsafe { &mut *core::ptr::addr_of_mut!(PANIC_BUF) };
        buf.n = 0;
        let _ = write!(buf, "{}", info.message());
        // Truncation may split a UTF-8 sequence; print the valid prefix.
        let bytes = &buf.b[..buf.n];
        let s = match core::str::from_utf8(bytes) { Ok(s) => s, Err(e) => core::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or("") };
        serial_print_str(s);
    }
    if let Some(nomem_why) = unsafe { FATAL_NOMEM } {
        serial_print_str("\nFree pages: ");
        print_number(mm::buddy::free_pages() as u32);
        serial_print_str(" of ");
        print_number(mm::buddy::total_pages() as u32);
        serial_print_str(", could not wait for memory: ");
        serial_print_str(nomem_why.unwrap_or("it could; the wait ended without memory or the block was too large"));
    }
    if let Some(loc) = info.location() {
        serial_print_str("\nLocation: ");
        serial_print_str(loc.file());
        serial_print_str(":");
        print_number(loc.line());
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let mut bt = [0u64; 24];
        #[cfg(target_arch = "x86_64")]
        let n = arch_x86_64::idt::panic_backtrace(&mut bt);
        #[cfg(target_arch = "aarch64")]
        let n = arch_aarch64::exception::panic_backtrace(&mut bt);
        serial_print_str("\n");
        print_backtrace(bt.as_ptr(), n);
    }
}

/// Seed CLOCK_REALTIME from the board's real-time clock (PL031 on virt,
/// CMOS on x86). One read, at boot: from here on the wall clock is the
/// monotonic counter plus a constant (`sched::realtime_ns`), so
/// `clock_gettime(CLOCK_REALTIME)`, `gettimeofday`, `time` and every
/// CLOCK_REALTIME deadline agree by construction. `clock_settime` and
/// `settimeofday` can step it later.
fn time_init() {
    vdso::init();
    #[cfg(target_arch = "x86_64")]
    let secs = arch_x86_64::rtc::epoch_secs();
    #[cfg(target_arch = "aarch64")]
    let secs = arch_aarch64::rtc::epoch_secs();
    match secs {
        Some(s) => {
            sched::set_realtime_ns(s.saturating_mul(1_000_000_000));
            serial_print_str("[RTC] epoch seconds: ");
            print_number(s as u32); // 2038-safe enough for a boot line
            serial_print_str("\n");
        }
        // The Pi 5 RTC is a firmware mailbox device, read later by drivers::rpi_misc ([RTC] rpi: ...).
        #[cfg(feature = "rpi5")]
        None => {}
        #[cfg(not(feature = "rpi5"))]
        None => serial_print_str("[RTC] no battery clock; CLOCK_REALTIME starts at boot\n"),
    }
}

// ── Early boot-progress markers (lane rebootq) ───────────────────────────────
//
// Squares painted into Limine's framebuffer before the console exists
// (boot/src/earlyfb.rs). Stages (count the squares on a photo):
//   1 kernel entered, Limine responses read     9 FADT power registers read
//   2 memory manager up                         10 early USB BIOS handoff done
//   3 GDT/IDT/SSE (arch)                        11 i8042 probed
//   4 framebuffer mapped, CPUs enumerated       12 ACPI touchpad scan
//   5 LAPIC + IOAPIC up                         13 RTC + kfacil
//   6 timer calibrated (TSC/PIT)                14 PCI config space ready
//   7 syscall MSRs, kernel root captured        15 about to start the console
//   8 application processors started
// x86_64 only; `earlyfb=0` disables. What Limine handed over is logged once
// the console is up (`[BOOT] limine framebuffer ...`), and that line reaches
// the stick's persistent log if the boot ever gets as far as USB storage.

static EARLY_FB_INFO: spin::Mutex<Option<(u64, u64, u64, u16, u8, [u8; 6], usize)>> = spin::Mutex::new(None);

fn early_fb_arm() {
    #[cfg(target_arch = "x86_64")]
    {
        let fbs = match FRAMEBUFFER_REQUEST.response() { Some(r) => r.framebuffers(), None => return };
        let n = fbs.len();
        let fb = match fbs.first() { Some(f) => f, None => return };
        *EARLY_FB_INFO.lock() = Some((fb.width, fb.height, fb.pitch, fb.bpp, fb.memory_model,
            [fb.red_mask_size, fb.red_mask_shift, fb.green_mask_size, fb.green_mask_shift, fb.blue_mask_size, fb.blue_mask_shift], n));
        if boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "earlyfb=0")) { return; }
        if fb.bpp != 32 { return; }
        boot::earlyfb::init(fb.address() as usize, fb.width as u32, fb.height as u32, fb.pitch as usize);
        let on = |k: &str| cmdline_knob(k).map_or(false, |v| v != "0");
        let memmap = on("earlyfb.memmap");
        let log = memmap || on("earlyfb.log");
        if let Some(n) = cmdline_knob("earlyfb.stop").and_then(parse_num) { EARLY_STOP.store(n as u32, Ordering::Relaxed); }
        if let Some(n) = cmdline_knob("earlyfb.pause").and_then(parse_num) { EARLY_PAUSE.store(n.min(600) as u32, Ordering::Relaxed); }
        if log {
            let n = MEMMAP_REQUEST.response().map_or(0, |r| r.entries().len());
            let max = cmdline_knob("earlyfb.scale").and_then(parse_num).unwrap_or(2) as usize;
            // Fit the whole map table plus ~12 header/log rows.
            let scale = if memmap { boot::earlyfb::choose_scale(max, n, 32, 12) } else { max.clamp(1, 4) };
            boot::earlyfb::text_enable(scale, true);
            EARLY_VERBOSE.store(true, Ordering::Relaxed);
            boot::earlyfb::set_color(boot::earlyfb::GREY);
        }
    }
}

#[inline]
fn early_mark(n: u32) {
    boot::earlyfb::mark(n);
    early_stage_hooks(n);
}

/// Value of the `name=value` token on the kernel command line.
fn cmdline_knob(name: &str) -> Option<&'static str> {
    boot_cmdline()?.split_ascii_whitespace().find_map(|t| {
        t.strip_prefix(name).and_then(|r| r.strip_prefix('='))
    })
}

fn parse_num(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        s.parse().ok()
    }
}

/// `earlyfb.memmap=1` / `earlyfb.log=1`: progress lines of memory-manager
/// init (and every early serial byte) on screen.
static EARLY_VERBOSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// `earlyfb.stop=N`: halt right after stage N's square (0 = off).
static EARLY_STOP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// `earlyfb.pause=S`: hold S seconds after the memory-map dump and after
/// stage 2, so a photo can be taken even when the boot then goes on.
static EARLY_PAUSE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn early_stage_hooks(n: u32) {
    if n == 2 && EARLY_VERBOSE.load(Ordering::Relaxed) {
        boot::earlyfb::set_color(boot::earlyfb::GREEN);
        boot::earlyfb::puts("[early] stage 2: memory manager up\n");
        boot::earlyfb::set_color(boot::earlyfb::GREY);
        early_pause();
    }
    let stop = EARLY_STOP.load(Ordering::Relaxed);
    if stop != 0 && n == stop {
        serial_print_str("[early] earlyfb.stop reached, halting\n");
        if boot::earlyfb::armed() {
            if !boot::earlyfb::text_on() { boot::earlyfb::text_enable(2, false); }
            boot::earlyfb::set_color(boot::earlyfb::YELLOW);
            boot::earlyfb::line_break();
            boot::earlyfb::puts("earlyfb.stop=");
            boot::earlyfb::put_dec(n as u64);
            boot::earlyfb::puts(": stage reached, halted on purpose.\n");
        }
        boot::earlyfb::halt_forever();
    }
}

/// Busy-wait `earlyfb.pause` seconds. No timer is calibrated this early, so
/// the TSC rate comes from CPUID (leaf 0x15, else 0x16 base MHz, else an
/// assumed 2 GHz) -- close enough for "long enough to take a photo".
fn early_pause() {
    let secs = EARLY_PAUSE.load(Ordering::Relaxed) as u64;
    if secs == 0 { return; }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use core::arch::x86_64::{__cpuid, _rdtsc};
        let max = __cpuid(0).eax;
        let mut hz: u64 = 0;
        if max >= 0x15 {
            let l = __cpuid(0x15);
            if l.eax != 0 && l.ebx != 0 && l.ecx != 0 { hz = l.ecx as u64 * l.ebx as u64 / l.eax as u64; }
        }
        if hz == 0 && max >= 0x16 {
            let mhz = __cpuid(0x16).eax & 0xFFFF;
            if mhz != 0 { hz = mhz as u64 * 1_000_000; }
        }
        if hz == 0 { hz = 2_000_000_000; }
        boot::earlyfb::puts("[early] earlyfb.pause: holding ");
        boot::earlyfb::put_dec(secs);
        boot::earlyfb::puts(" s\n");
        let end = _rdtsc().wrapping_add(hz.saturating_mul(secs));
        while (_rdtsc().wrapping_sub(end) as i64) < 0 { core::hint::spin_loop(); }
    }
}

/// `earlyfb.memmap=1`: Limine's memory map, as Limine reported it (raw
/// types), on screen before anything uses it. Plus what else Limine handed
/// over that mm init depends on.
fn early_memmap_dump(hhdm: u64) {
    if !EARLY_VERBOSE.load(Ordering::Relaxed) || !boot::earlyfb::text_on() { return; }
    use boot::earlyfb::{puts, put_hex, put_dec, set_color};
    let entries = match MEMMAP_REQUEST.response() { Some(r) => r.entries(), None => {
        puts("[early] Limine gave NO memory map response\n");
        return;
    } };
    let mut usable: u64 = 0;
    let mut top: u64 = 0;
    for e in entries.iter() {
        if e.type_ == 0 { usable = usable.saturating_add(e.length); top = top.max(e.base.saturating_add(e.length)); }
    }
    set_color(boot::earlyfb::CYAN);
    puts("LeandrOS early memmap: "); put_dec(entries.len() as u64);
    puts(" entries, usable "); put_dec(usable >> 20); puts(" MiB, top usable 0x"); put_hex(top, 1);
    puts(", hhdm 0x"); put_hex(hhdm, 1); puts("\n");
    if let Some(k) = KERNEL_ADDR_REQUEST.response() {
        puts("kernel phys 0x"); put_hex(k.physical_base, 1); puts(" virt 0x"); put_hex(k.virtual_base, 1);
    }
    if let Some(r) = MODULE_REQUEST.response() {
        for m in r.modules() {
            puts("  module 0x"); put_hex((m.data().as_ptr() as u64).wrapping_sub(hhdm), 1);
            puts(" +0x"); put_hex(m.data().len() as u64, 1);
        }
    }
    if let Some(r) = FRAMEBUFFER_REQUEST.response() {
        if let Some(fb) = r.framebuffers().first() {
            puts("  fb 0x"); put_hex((fb.address() as u64).wrapping_sub(hhdm), 1);
            puts(" "); put_dec(fb.width); puts("x"); put_dec(fb.height);
        }
    }
    puts("\n");
    set_color(boot::earlyfb::GREY);
    // "NNN bbbbbbbbb lllllllll tagtag" = 30 columns; three per row at
    // 1920 px and 2x, two at 1024 px.
    puts("idx base(hex) length(hex) type\n");
    boot::earlyfb::table(entries.len(), 32, 8, |i| {
        let e = entries[i];
        set_color(if e.type_ == 0 { boot::earlyfb::WHITE } else { boot::earlyfb::GREY });
        if i < 100 { puts(" "); }
        if i < 10 { puts(" "); }
        put_dec(i as u64); puts(" "); put_hex(e.base, 9); puts(" "); put_hex(e.length, 9);
        puts(" "); puts(boot::memmap::limine_type_tag(e.type_));
    });
    set_color(boot::earlyfb::GREY);
    early_pause();
}

fn early_text_sanitize(st: &boot::memmap::Stats, reported: usize) {
    if !EARLY_VERBOSE.load(Ordering::Relaxed) { return; }
    use boot::earlyfb::{puts, put_dec};
    puts("[early] memmap sanitized: "); put_dec(reported as u64); puts(" reported, ");
    put_dec(st.input as u64); puts(" kept -> "); put_dec(st.output as u64);
    puts(" (zero "); put_dec(st.zero_len as u64); puts(" wrap "); put_dec(st.wrapped as u64);
    puts(" unsorted "); put_dec(st.unsorted as u64); puts(" overlap "); put_dec(st.overlaps as u64);
    puts("/"); put_dec(st.conflicts as u64); puts(" unaligned "); put_dec(st.unaligned as u64);
    puts(" dropped "); put_dec(st.dropped_usable as u64); puts(" lost "); put_dec(st.out_truncated as u64);
    puts(")\n");
}

/// `earlyfb.test=panic|fault|nmi` (test knob): provoke the early fatal path
/// right after stage 1, to see what a photo of it looks like. `fault` reads
/// an unmapped address (#PF through the early IDT), `nmi` raises a self-NMI
/// through `int 2` (reported, then the boot goes on).
fn early_selftest() {
    match cmdline_knob("earlyfb.test") {
        Some("panic") => panic!("earlyfb.test=panic: deliberate early panic"),
        #[cfg(target_arch = "x86_64")]
        Some("fault") => unsafe {
            let v = core::ptr::read_volatile(0x0000_1000_0000_0000usize as *const u64);
            serial_print_hex(v as usize);
        },
        #[cfg(target_arch = "x86_64")]
        Some("nmi") => unsafe { core::arch::asm!("int 2", options(nomem, nostack)); },
        // Clear every PDPT-level HHDM entry at or above 4 GiB: exactly what
        // Limine handed over on the HP with Fast Boot OFF.
        #[cfg(target_arch = "x86_64")]
        Some("unmap4g") => unsafe {
            let hhdm = HHDM_REQUEST.response().map_or(0, |h| h.offset);
            let top = MEMMAP_REQUEST.response().map_or(0, |r| r.entries().iter()
                .filter(|e| e.type_ == 0).map(|e| e.base + e.length).max().unwrap_or(0));
            let mut n = 0u32;
            let mut a: u64 = 1 << 32;
            while hhdm != 0 && a < top {
                if arch_x86_64::early_idt::unmap_pdpte(hhdm + a) { n += 1; }
                a += 1 << 30;
            }
            serial_print_str("[early] earlyfb.test=unmap4g: cleared ");
            print_number(n);
            serial_print_str(" PDPT entries above 4 GiB\n");
        },
        // Unmap the HHDM page holding the last usable byte of RAM (what the
        // HP showed with Fast Boot OFF); the HHDM check must exclude it.
        #[cfg(target_arch = "x86_64")]
        Some("unmap") => unsafe {
            let hhdm = HHDM_REQUEST.response().map_or(0, |h| h.offset);
            let top = MEMMAP_REQUEST.response().map_or(0, |r| r.entries().iter()
                .filter(|e| e.type_ == 0).map(|e| e.base + e.length).max().unwrap_or(0));
            if hhdm != 0 && top != 0 {
                let sz = arch_x86_64::early_idt::unmap_leaf(hhdm + top - 0x1000);
                serial_print_str("[early] earlyfb.test=unmap: unmapped HHDM page of size ");
                serial_print_hex(sz as usize);
                serial_print_str(" holding phys ");
                serial_print_hex((top - 0x1000) as usize);
                serial_print_str("\n");
            }
        },
        _ => {}
    }
}

/// `memmap.fragtest=N` (test knob, QEMU): before sanitizing, turn the boot
/// map into a hostile one -- N one-page Reserved entries punched into the
/// usable ranges (overlapping them), the whole list reversed (unsorted), plus
/// a zero-length, an unaligned and a wrapping entry -- so the full early path
/// (sanitize, buddy init, everything after) runs on a map far more
/// fragmented than any firmware hands QEMU. Costs N pages of RAM.
fn early_fragtest() {
    let n = match cmdline_knob("memmap.fragtest").and_then(parse_num) { Some(n) if n > 0 => n as usize, _ => return };
    static mut FRAG: [boot::MemoryRegion; boot::memmap::MAX_RAW] = [boot::MemoryRegion::EMPTY; boot::memmap::MAX_RAW];
    unsafe {
        let bi = &mut *core::ptr::addr_of_mut!(BOOT_INFO);
        let frag = &mut *core::ptr::addr_of_mut!(FRAG);
        let src_len = bi.memory_map_len.min(frag.len());
        frag[..src_len].copy_from_slice(&bi.memory_regions()[..src_len]);
        let mut k = src_len;
        let usable: u64 = frag[..src_len].iter().filter(|r| r.kind == boot::MemoryType::Available).map(|r| r.length).sum();
        let n = n.min(frag.len().saturating_sub(k + 3));
        if n > 0 && usable > 0 {
            let step = ((usable / (n as u64 + 1)).max(0x2000)) & !0xFFF;
            let mut want = step;
            let mut seen = 0u64;
            let mut placed = 0usize;
            for i in 0..src_len {
                let r = frag[i];
                if r.kind != boot::MemoryType::Available { continue; }
                while placed < n && want < seen + r.length {
                    let a = (r.base + (want - seen)) & !0xFFF;
                    // Keep the first 2 MiB alone (trampolines, firmware leftovers).
                    if a >= 0x20_0000 && k < frag.len() {
                        frag[k] = boot::MemoryRegion { base: a, length: 0x1000, kind: boot::MemoryType::Reserved };
                        k += 1;
                        placed += 1;
                    }
                    want += step;
                }
                seen += r.length;
            }
        }
        if k + 3 <= frag.len() {
            frag[k] = boot::MemoryRegion { base: 0x30_0000, length: 0, kind: boot::MemoryType::Available };
            frag[k + 1] = boot::MemoryRegion { base: 0x7FFF_F123, length: 0x10, kind: boot::MemoryType::Reserved };
            frag[k + 2] = boot::MemoryRegion { base: u64::MAX - 0x1FFF, length: 0x10_0000, kind: boot::MemoryType::Reserved };
            k += 3;
        }
        frag[..k].reverse();
        bi.memory_map = frag.as_ptr();
        bi.memory_map_len = k;
        serial_print_str("[early] memmap.fragtest: boot map rewritten to ");
        print_number(k as u32);
        serial_print_str(" entries (reversed, overlapping, zero-length, wrapping)\n");
    }
}

/// A physical page is safe to read through the HHDM for the page-table
/// walker if Limine's raw map puts it in an entry Limine maps (base revision
/// >= 4: everything but RESERVED and BAD_MEMORY).
#[cfg(target_arch = "x86_64")]
fn hhdm_table_ok(phys: u64) -> bool {
    let entries = match MEMMAP_REQUEST.response() { Some(r) => r.entries(), None => return false };
    entries.iter().any(|e| e.type_ != 1 && e.type_ != 4 && phys >= e.base && phys + 4096 <= e.base.saturating_add(e.length))
}

/// Walk the live (Limine's) page tables over every usable range of the
/// sanitized map; any part whose HHDM address is not mapped is reported and
/// re-sanitized out as Reserved, so neither the buddy's bitmap nor its
/// free-list headers ever touch it. Uses no heap (runs before mm).
#[cfg(target_arch = "x86_64")]
fn early_hhdm_holes(hhdm: u64, reported: usize, extra: Option<boot::MemoryRegion>) {
    const MAX_HOLES: usize = 64;
    let mut holes = [boot::MemoryRegion::EMPTY; MAX_HOLES + 1];
    let mut nh = 0usize;
    let mut unlisted = 0usize;
    let mut first: Option<(u64, arch_x86_64::early_idt::Walk)> = None;
    for r in unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() } {
        if r.kind != boot::MemoryType::Available { continue; }
        let end = r.base + r.length;
        let mut a = r.base;
        while a < end {
            let w = arch_x86_64::early_idt::walk(hhdm + a);
            if w.page != 0 {
                a = (a & !(w.page - 1)) + w.page;
                continue;
            }
            let span = if w.bad_table || w.depth == 0 { 4096 } else { w.span() };
            let next = ((a & !(span - 1)) + span).min(end);
            if first.is_none() { first = Some((a, w)); }
            if nh > 0 && holes[nh - 1].base + holes[nh - 1].length == a {
                holes[nh - 1].length += next - a;
            } else if nh < MAX_HOLES {
                holes[nh] = boot::MemoryRegion { base: a, length: next - a, kind: boot::MemoryType::Reserved };
                nh += 1;
            } else {
                unlisted += 1;
            }
            a = next;
        }
    }
    if nh == 0 {
        if EARLY_VERBOSE.load(Ordering::Relaxed) {
            serial_print_str("[early] HHDM check: every usable range is mapped\n");
        }
        if let Some(x) = extra {
            let san = unsafe { boot::sanitize_boot_info(&mut *core::ptr::addr_of_mut!(BOOT_INFO), reported, &[x]) };
            early_text_sanitize(&san, reported);
        }
        return;
    }
    // Visible whether or not a knob asked for text: this is the bug class
    // that froze the HP with Fast Boot OFF.
    if boot::earlyfb::armed() && !boot::earlyfb::text_on() { boot::earlyfb::text_enable(2, true); }
    boot::earlyfb::set_color(boot::earlyfb::YELLOW);
    serial_print_str("[early] HHDM check: usable RAM NOT mapped by the bootloader page tables, excluded from mm:\n");
    let mut total: u64 = 0;
    for h in &holes[..nh] {
        serial_print_str("[early]   ");
        serial_print_hex(h.base as usize);
        serial_print_str("-");
        serial_print_hex((h.base + h.length) as usize);
        serial_print_str("\n");
        total += h.length;
    }
    if let Some((a, w)) = first {
        serial_print_str("[early]   first hole ");
        serial_print_hex(a as usize);
        serial_print_str(" walk:");
        for d in 0..w.depth { serial_print_str(" "); serial_print_hex(w.e[d] as usize); }
        if w.bad_table { serial_print_str(" (table pointer outside mapped RAM)"); }
        serial_print_str("\n");
    }
    serial_print_str("[early]   total KiB ");
    print_number((total >> 10).min(u32::MAX as u64) as u32);
    if unlisted > 0 { serial_print_str(" (more ranges not listed)"); }
    serial_print_str("\n");
    boot::earlyfb::set_color(boot::earlyfb::GREY);
    if let Some(x) = extra { holes[nh] = x; nh += 1; }
    let san = unsafe { boot::sanitize_boot_info(&mut *core::ptr::addr_of_mut!(BOOT_INFO), reported, &holes[..nh]) };
    early_text_sanitize(&san, reported);
}

/// Fill the bootloader HHDM's gaps before anything relies on it.
///
/// On the HP with Fast Boot OFF, Limine 11.4.1 handed over page tables whose
/// HHDM maps nothing above 4 GiB (PML4E present, PDPTE 0), although its
/// memory map reports 13 GiB usable there -- without this the kernel could
/// only exclude that RAM (2.8 GB MemTotal).
///
/// Permanent design, not a stopgap (lane hhdmfb, 2026-10-25): the Limine
/// protocol is the contract we rely on (base revision >= 4: every memmap entry
/// but RESERVED/BAD_MEMORY is in the HHDM, and Limine 11.4.1's
/// `build_pagemap` does exactly that, after ExitBootServices, from the same
/// array the memmap response is made from), yet a real firmware broke it.
/// It happened only on boots 13-18 of the stick (2026-10-16 09:47 to
/// 2026-10-17 13:20, always the whole 0x1_0000_0000-0x4_3F80_0000 block);
/// the 60+ Fast-Boot-OFF boots since (same Limine, same 56/58-entry memmap,
/// unchanged kernel boot path) and every Fast-Boot-ON boot had a complete
/// HHDM. Cause outside our code, not reproducible: so check (a quick walk,
/// silent when complete) and repair, and log the first hole's raw walk so a
/// recurrence tells "never mapped" (zero entry) from corruption (garbage).
/// This maps every memory-map entry
/// Limine itself would map in the HHDM (all but RESERVED, BAD_MEMORY; the
/// framebuffer is left alone for its cache attributes) into the empty slots
/// of the live tables, in place -- same VA base, nothing already present is
/// touched, so the kernel image, the framebuffer WC mapping and every
/// existing HHDM page stay bit-identical. Table pages come from a small pool
/// at the bottom of the lowest usable region at or above 1 MiB that is
/// itself mapped; the pool's used part is returned so it is kept out of mm.
/// `mm.hhdmfill=0` turns this off (the HHDM check then excludes holes).
#[cfg(target_arch = "x86_64")]
fn early_hhdm_fill(hhdm: u64) -> Option<boot::MemoryRegion> {
    if cmdline_knob("mm.hhdmfill") == Some("0") { return None; }
    let entries = MEMMAP_REQUEST.response()?.entries();
    // Coalesced, page-aligned ranges in map order (Limine's map is sorted).
    const MAXR: usize = 256;
    let mut ranges = [(0u64, 0u64); MAXR];
    let mut nr = 0usize;
    for e in entries.iter() {
        if e.type_ == 1 || e.type_ == 4 || e.type_ == 7 || e.length == 0 { continue; }
        let s = e.base & !0xFFF;
        let t = match e.base.checked_add(e.length) { Some(t) => (t + 0xFFF) & !0xFFF, None => continue };
        if t > boot::memmap::MAX_PHYS { continue; }
        if nr > 0 && s >= ranges[nr - 1].0 && s <= ranges[nr - 1].1 {
            if t > ranges[nr - 1].1 { ranges[nr - 1].1 = t; }
        } else if nr < MAXR {
            ranges[nr] = (s, t);
            nr += 1;
        }
    }
    // Quick exit: everything already mapped (every machine so far but the HP
    // with Fast Boot OFF).
    let mut first_hole: Option<(u64, arch_x86_64::early_idt::Walk)> = None;
    'outer: for &(s, t) in &ranges[..nr] {
        let mut a = s;
        while a < t {
            let w = arch_x86_64::early_idt::walk(hhdm + a);
            if w.page == 0 { first_hole = Some((a, w)); break 'outer; }
            a = (a & !(w.page - 1)) + w.page;
        }
    }
    let Some((hole_at, hole_walk)) = first_hole else { return None; };
    // Before anything is written: the bootloader's own entries for the first
    // hole (zero = never mapped; anything else = a corrupted table).
    serial_print_str("[early] HHDM fill: first bootloader hole ");
    serial_print_hex(hole_at as usize);
    serial_print_str(" walk:");
    for d in 0..hole_walk.depth { serial_print_str(" "); serial_print_hex(hole_walk.e[d] as usize); }
    if hole_walk.bad_table { serial_print_str(" (table pointer outside mapped RAM)"); }
    serial_print_str("\n");
    // The table pool.
    const POOL: u64 = 256 * 4096;
    let mapped = |p: u64| arch_x86_64::early_idt::walk(hhdm + p).page != 0;
    let mut pool = 0u64;
    for r in unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() } {
        if r.kind != boot::MemoryType::Available { continue; }
        let b = r.base.max(0x10_0000);
        if b + POOL > r.base + r.length { continue; }
        if mapped(b) && mapped(b + POOL - 4096) { pool = b; break; }
    }
    if pool == 0 {
        serial_print_str("[early] HHDM fill: no mapped pool for page tables; holes stay excluded\n");
        return None;
    }
    let mut used = 0u64;
    let mut alloc = || -> Option<u64> {
        while used < POOL {
            let p = pool + used;
            used += 4096;
            if mapped(p) { return Some(p); }
        }
        None
    };
    // `mm.hhdmfill=2m`: no 1 GiB leaves (exercises the table allocation path).
    let gib = arch_x86_64::early_idt::gib_pages_supported() && cmdline_knob("mm.hhdmfill") != Some("2m");
    let st = unsafe { arch_x86_64::early_idt::fill_hhdm(&ranges[..nr], gib, &mut alloc) };
    serial_print_str("[early] HHDM fill: bootloader HHDM had gaps; mapped ");
    print_number(st.gib as u32);
    serial_print_str(" x 1G, ");
    print_number(st.mib2 as u32);
    serial_print_str(" x 2M, ");
    print_number(st.kib4 as u32);
    serial_print_str(" x 4K with ");
    print_number(st.tables as u32);
    serial_print_str(" new table page(s) at ");
    serial_print_hex(pool as usize);
    serial_print_str(if gib { " (1G pages on)" } else { " (no 1G pages)" });
    if st.failed != 0 {
        serial_print_str("; FAILED to map KiB ");
        print_number((st.failed >> 10).min(u32::MAX as u64) as u32);
    }
    serial_print_str("\n");
    if used == 0 { return None; }
    Some(boot::MemoryRegion { base: pool, length: used, kind: boot::MemoryType::Reserved })
}

/// TTBR1_EL1's root table and VA size, if TCR_EL1 describes a format the
/// HHDM walker handles (4 KiB granule, no LPA2).
#[cfg(target_arch = "aarch64")]
fn a64_ttbr1() -> Option<(u64, u32)> {
    let (ttbr1, tcr): (u64, u64);
    unsafe {
        core::arch::asm!("mrs {}, ttbr1_el1", "mrs {}, tcr_el1", out(reg) ttbr1, out(reg) tcr, options(nostack));
    }
    match boot::hhdm_a64::va_bits_of(tcr) {
        Ok(b) => Some((ttbr1 & boot::hhdm_a64::OA_MASK, b)),
        Err(why) => {
            serial_print_str("[early] hhdm: walker cannot read TTBR1: ");
            serial_print_str(why);
            serial_print_str("\n");
            None
        }
    }
}

/// Is `va` readable right now? (`AT S1E1R`, no fault.)
#[cfg(target_arch = "aarch64")]
fn a64_mapped(va: u64) -> bool {
    let par: u64;
    unsafe {
        core::arch::asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1",
                         va = in(reg) va, par = out(reg) par, options(nostack));
    }
    par & 1 == 0
}

/// A table page the walker may use: one the HHDM maps right now.
#[cfg(target_arch = "aarch64")]
fn a64_table(hhdm: u64, phys: u64) -> Option<*mut u64> {
    let va = hhdm.wrapping_add(phys);
    if a64_mapped(va) { Some(va as *mut u64) } else { None }
}

/// aarch64 HHDM check + fill (the x86_64 pair is `early_hhdm_fill` +
/// `early_hhdm_holes`). The kernel keeps Limine's TTBR1 tables forever, so
/// every memory-map entry Limine itself maps (all but RESERVED, BAD_MEMORY;
/// the framebuffer keeps its own attributes) must be in them before mm
/// writes into RAM through `phys + hhdm`. Empty slots are filled in place
/// with the attributes of Limine's own leaf for the first usable page (WB
/// Normal); valid entries are never touched. Then every usable range is
/// walked again and what is still unmapped is reported (yellow) and
/// re-sanitized out as Reserved. MMIO is not the HHDM's job here: drivers
/// map it Device-nGnRE with `map_mmio_range`. Default = fill; `mm.hhdmfill=0`
/// only checks (holes dropped from mm), `mm.hhdmfill=2m` fills without 1 GiB blocks. Uses no heap.
#[cfg(target_arch = "aarch64")]
fn early_hhdm_a64(hhdm: u64, reported: usize) {
    use boot::hhdm_a64 as h;
    let Some((root, bits)) = a64_ttbr1() else { return };
    let Some(entries) = MEMMAP_REQUEST.response().map(|r| r.entries()) else { return };
    let table = |p: u64| a64_table(hhdm, p);
    // `earlyfb.test=unmap4g` (QEMU): clear the HHDM L1 entries at or above
    // 4 GiB that hold only usable RAM -- the HP's Fast-Boot-OFF shape -- for
    // the fill below to put back. Limine loads the kernel, its tables and the
    // boot responses high on aarch64 (QEMU: just below the top of RAM), so a
    // GiB holding anything but usable RAM stays. Nothing may print between
    // the clear and the fill (the console path touches high RAM).
    let mut cleared = 0u32;
    let test = cmdline_knob("earlyfb.test");
    if test == Some("unmap4g") || test == Some("unmap4g1") {
        let mut top = entries.iter().filter(|e| e.type_ == 0).map(|e| e.base + e.length).max().unwrap_or(0);
        // `unmap4g1`: only the GiB at 4 GiB.
        if test == Some("unmap4g1") { top = top.min((1 << 32) + (1 << 30)); }
        // Faults here are reported by the early vectors (`early::setup`).
        let mut a: u64 = 1 << 32;
        while a < top {
            let busy = entries.iter().any(|e| e.type_ != 0 && e.base < a + (1 << 30) && e.base + e.length > a);
            if !busy && unsafe { h::clear_at(root, bits, hhdm + a, 1, &table) } { cleared += 1; }
            a += 1 << 30;
        }
        unsafe { core::arch::asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack)); }
    }
    const MAXR: usize = 256;
    let mut ranges = [(0u64, 0u64); MAXR];
    let mut nr = 0usize;
    for e in entries.iter() {
        if e.type_ == 1 || e.type_ == 4 || e.type_ == 7 || e.length == 0 { continue; }
        let s = e.base & !0xFFF;
        let t = match e.base.checked_add(e.length) { Some(t) => (t + 0xFFF) & !0xFFF, None => continue };
        if t > boot::memmap::MAX_PHYS { continue; }
        if nr > 0 && s >= ranges[nr - 1].0 && s <= ranges[nr - 1].1 {
            if t > ranges[nr - 1].1 { ranges[nr - 1].1 = t; }
        } else if nr < MAXR {
            ranges[nr] = (s, t);
            nr += 1;
        }
    }
    let mut any_hole = false;
    for &(s, t) in &ranges[..nr] {
        if unsafe { h::holes(root, bits, hhdm, s, t, &table, &mut |_, _, _| {}) } != 0 { any_hole = true; break; }
    }
    let knob = cmdline_knob("mm.hhdmfill");
    let mut st = h::FillStats::default();
    let mut pool_used: Option<boot::MemoryRegion> = None;
    // Fill by default (as on x86_64); `mm.hhdmfill=0` = report-only (holes
    // dropped from mm), `mm.hhdmfill=2m` = no 1 GiB blocks. Proven with
    // earlyfb.test=unmap4g1 on HVF and TCG (lane-hhdmfill-2026-10-24.md).
    if any_hole && knob != Some("0") {
        // Leaf attributes: Limine's own for the first usable page.
        let tmpl = entries.iter().find(|e| e.type_ == 0)
            .map(|e| unsafe { h::walk(root, bits, hhdm + (e.base & !0xFFF), &table) })
            .filter(|w| w.page != 0);
        const POOL: u64 = 256 * 4096;
        // Pool = the top of the highest usable region the HHDM maps: the
        // bottom of RAM can hold boot data Limine reports as usable (QEMU
        // virt: the DTB at 0x4000_0000, found later by `early_dtb_ram_scan`).
        let mut pool = 0u64;
        for r in unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() } {
            if r.kind != boot::MemoryType::Available || r.length < POOL { continue; }
            let b = (r.base + r.length - POOL) & !0xFFF;
            if b < r.base { continue; }
            if a64_mapped(hhdm + b) && a64_mapped(hhdm + b + POOL - 4096) && b > pool { pool = b; }
        }
        match tmpl {
            None => serial_print_str("[early] hhdm: no mapped usable page to copy attributes from; holes stay excluded\n"),
            Some(_) if pool == 0 => serial_print_str("[early] hhdm: no mapped pool for page tables; holes stay excluded\n"),
            Some(w) => {
                let mut used = 0u64;
                let mut alloc = || -> Option<u64> {
                    while used < POOL {
                        let p = pool + used;
                        used += 4096;
                        if a64_mapped(hhdm + p) { return Some(p); }
                    }
                    None
                };
                st = unsafe { h::fill(root, bits, hhdm, &ranges[..nr], w.desc, knob != Some("2m"), &table, &mut alloc) };
                unsafe { core::arch::asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack)); }
                serial_print_str("[early] hhdm: bootloader HHDM had gaps; wrote ");
                print_number(st.gib as u32);
                serial_print_str(" x 1G, ");
                print_number(st.mib2 as u32);
                serial_print_str(" x 2M, ");
                print_number(st.kib4 as u32);
                serial_print_str(" x 4K, ");
                print_number(st.tables as u32);
                serial_print_str(" new table page(s) at ");
                serial_print_hex(pool as usize);
                if st.failed != 0 {
                    serial_print_str("; FAILED to map KiB ");
                    print_number((st.failed >> 10).min(u32::MAX as u64) as u32);
                }
                serial_print_str("\n");
                if used != 0 {
                    pool_used = Some(boot::MemoryRegion { base: pool, length: used, kind: boot::MemoryType::Reserved });
                }
            }
        }
    }
    if cleared != 0 {
        serial_print_str("[early] earlyfb.test=unmap4g: cleared ");
        print_number(cleared);
        serial_print_str(" L1 HHDM entries above 4 GiB before the fill\n");
    }
    serial_print_str("[early] hhdm: mapped ");
    print_number(nr as u32);
    serial_print_str(" ranges, patched ");
    print_number(st.patched as u32);
    serial_print_str("\n");
    // Verification (and the fallback): usable RAM still unmapped is dropped.
    const MAX_HOLES: usize = 64;
    let mut holes = [boot::MemoryRegion::EMPTY; MAX_HOLES + 1];
    let mut nh = 0usize;
    let mut total = 0u64;
    let mut first: Option<(u64, h::Walk)> = None;
    for r in unsafe { (*core::ptr::addr_of!(BOOT_INFO)).memory_regions() } {
        if r.kind != boot::MemoryType::Available { continue; }
        unsafe {
            h::holes(root, bits, hhdm, r.base, r.base + r.length, &table, &mut |b, e, w| {
                if first.is_none() { first = Some((b, w)); }
                total += e - b;
                if nh < MAX_HOLES {
                    holes[nh] = boot::MemoryRegion { base: b, length: e - b, kind: boot::MemoryType::Reserved };
                    nh += 1;
                }
            });
        }
    }
    if nh != 0 {
        if boot::earlyfb::armed() && !boot::earlyfb::text_on() { boot::earlyfb::text_enable(2, true); }
        boot::earlyfb::set_color(boot::earlyfb::YELLOW);
        serial_print_str("[early] hhdm: usable RAM NOT mapped by the bootloader page tables, excluded from mm:\n");
        for x in &holes[..nh] {
            serial_print_str("[early]   ");
            serial_print_hex(x.base as usize);
            serial_print_str("-");
            serial_print_hex((x.base + x.length) as usize);
            serial_print_str("\n");
        }
        if let Some((a, w)) = first {
            serial_print_str("[early]   first hole ");
            serial_print_hex(a as usize);
            serial_print_str(" level ");
            print_number(w.level as u32);
            serial_print_str(" desc ");
            serial_print_hex(w.desc as usize);
            if w.bad_table { serial_print_str(" (table page not mapped)"); }
            serial_print_str("\n");
        }
        serial_print_str("[early]   total KiB ");
        print_number((total >> 10).min(u32::MAX as u64) as u32);
        serial_print_str("\n");
        boot::earlyfb::set_color(boot::earlyfb::GREY);
    }
    if let Some(x) = pool_used { holes[nh] = x; nh += 1; }
    if nh != 0 {
        let san = unsafe { boot::sanitize_boot_info(&mut *core::ptr::addr_of_mut!(BOOT_INFO), reported, &holes[..nh]) };
        early_text_sanitize(&san, reported);
    }
}

/// The sanitizer's findings, once, next to the `[MEMMAP]` lines.
fn log_memmap_sanitize() {
    if let Some((st, reported)) = boot::sanitize_stats() {
        let s = alloc::format!(
            "[MEMMAP] sanitize: reported {} kept {} -> {} entries; zero-len {} wrapped {} unsorted {} overlaps {} (conflicting {}) unaligned-usable {} dropped-usable {} truncated {}\n",
            reported, st.input, st.output, st.zero_len, st.wrapped, st.unsorted, st.overlaps, st.conflicts,
            st.unaligned, st.dropped_usable, st.out_truncated);
        serial_print_str(&s);
    }
}

/// `mm.reserve=0xSTART-0xEND[,0xSTART-0xEND...]`: keep physical ranges out
/// of the buddy allocator (hardware bisection: "is something still using
/// this RAM?"). Up to the reserve table's capacity.
/// The multiboot2 MBI this kernel was booted with `[start, end)` (x86_64
/// direct boot), 0..0 otherwise. It stays live: `BOOT_INFO.rsdp_addr` points
/// at the RSDP copy inside it, so a kexec load must not place its MBI there.
#[cfg(target_arch = "x86_64")]
pub(crate) static BOOT_MBI_RANGE: [core::sync::atomic::AtomicUsize; 2] =
    [core::sync::atomic::AtomicUsize::new(0), core::sync::atomic::AtomicUsize::new(0)];

/// Physical base of the direct-boot image (x86_64-direct.ld): the boot
/// headers and `_start_pvh` open its first page, linked physical == virtual.
/// Meaningless in the Limine build, which never takes the direct path.
#[cfg(target_arch = "x86_64")]
pub(crate) fn direct_image_base() -> usize {
    extern "C" { fn _start_pvh(); }
    (_start_pvh as *const () as usize) & !0xfff
}

fn early_reserve_knob() {
    let v = match cmdline_knob("mm.reserve") { Some(v) => v, None => return };
    for part in v.split(',') {
        let mut it = part.splitn(2, '-');
        let (a, b) = match (it.next().and_then(parse_num), it.next().and_then(parse_num)) {
            (Some(a), Some(b)) if a < b => (a, b),
            _ => { serial_print_str("[early] mm.reserve: bad range ignored\n"); continue; }
        };
        mm::buddy::reserve_range(a as usize, b as usize);
        serial_print_str("[early] mm.reserve: ");
        serial_print_hex(a as usize);
        serial_print_str("-");
        serial_print_hex(b as usize);
        serial_print_str("\n");
    }
}

/// (phys, uart_base, pci_ecam_base) of a DTB found by the pre-mm RAM scan.
#[cfg(target_arch = "aarch64")]
static EARLY_RAM_DTB: spin::Mutex<Option<(usize, u64, u64)>> = spin::Mutex::new(None);

/// `acpi=force` on the command line: ignore any DTB and take the platform
/// from ACPI tables only (the EC2 Graviton situation).
#[cfg(target_arch = "aarch64")]
fn acpi_forced() -> bool { cmdline_knob("acpi") == Some("force") }

/// GICv3 ITS bring-up (MSI / MSI-X for PCI). The ITS frame comes from the
/// MADT (ACPI path) or the DTB's `arm,gic-v3-its` node. `gic.its=0` leaves
/// it off; any failure leaves every driver on INTx / polling.
#[cfg(all(target_arch = "aarch64", not(any(feature = "rpi5", feature = "raspi4b"))))]
fn a64_its_init() {
    a64_its_init_inner();
    arch_aarch64::its::diag2_done();
}

#[cfg(all(target_arch = "aarch64", not(any(feature = "rpi5", feature = "raspi4b"))))]
fn a64_its_init_inner() {
    if cmdline_knob("gic.its") == Some("0") {
        serial_print_str("[ITS] disabled by gic.its=0\n");
        return;
    }
    if !arch_aarch64::gic::is_v3() { return; }
    let mut base = arch_aarch64::its::acpi_pick();
    if base == 0 {
        unsafe {
            boot::device_tree::for_each_compatible(&mut |n| {
                if base == 0 && n.compat.split(|&c| c == 0).any(|c| c == b"arm,gic-v3-its") {
                    if let Some((a, _)) = n.reg { base = a; }
                }
            });
        }
    }
    if base == 0 { return; }
    let lab = cmdline_knob("its.lab") == Some("1");
    let sweep = cmdline_knob("its.sweep") == Some("1");
    let diag2 = cmdline_knob("its.diag2") == Some("1");
    arch_aarch64::its::set_diag(lab || sweep || diag2 || cmdline_knob("gic.its.force") == Some("1"));
    if diag2 { arch_aarch64::its::diag2_s0(base); }
    if arch_aarch64::its::init(base) {
        if diag2 { arch_aarch64::its::diag2_run(); }
        if lab { arch_aarch64::its::lab(); }
        if sweep { arch_aarch64::its::sweep(0, 2048); }
        arch_aarch64::its::gate(cmdline_knob("gic.its.force") == Some("1"));
    }
}

/// aarch64 ACPI platform layer (Limine boot). When the firmware gave no DTB,
/// or `acpi=force`, read MADT / SPCR / GTDT / MCFG / FADT and turn the GIC,
/// console UART, timer PPIs, ECAM and PSCI conduit into runtime values instead
/// of the QEMU-virt constants. With a DTB and no `acpi=force` nothing changes.
#[cfg(target_arch = "aarch64")]
fn a64_platform_init(hhdm: u64) {
    use boot::acpi_a64::{discover, Psci, UartKind};
    unsafe {
        let force = acpi_forced();
        if force {
            // Forget everything the DTB said (limine.rs parsed it already).
            BOOT_INFO.uart_base = 0;
            BOOT_INFO.pci_ecam_base = 0;
        }
        let have_dtb = DTB_REQUEST.response().map_or(false, |r| !r.dtb_ptr.is_null());
        if BOOT_INFO.rsdp_addr == 0 || (have_dtb && !force) { return; }
        let p = discover(BOOT_INFO.rsdp_addr, hhdm);
        serial_print_str("[ACPI] aarch64 platform from ACPI tables");
        if force { serial_print_str(" (acpi=force, DTB ignored)"); }
        serial_print_str("\n");

        let mut ranges = [(0usize, 0usize); 8];
        let mut gic = arch_aarch64::gic::PlatformGic { gicd: 0, gicc: 0, gicr: &[], ppi_virt: 0, ppi_phys: 0, gich: 0, gicv: 0, maint: 0 };
        if let Some(m) = p.madt {
            for i in 0..m.gicr_n { ranges[i] = (m.gicr[i].0 as usize, m.gicr[i].1 as usize); }
            if m.gicr_n == 0 && m.gicc_gicr_base != 0 {
                ranges[0] = (m.gicc_gicr_base as usize, 0x2_0000 * m.cpus.max(1));
            }
            gic.gicd = m.gicd_base as usize;
            gic.gicc = m.gicc_base as usize;
            gic.gich = m.gich_base as usize;
            gic.gicv = m.gicv_base as usize;
            gic.maint = m.vgic_maint;
            gic.gicr = &ranges;
            serial_print_str("[ACPI] MADT gicd="); serial_print_hex(m.gicd_base as usize);
            serial_print_str(" ver="); serial_print_hex(m.gic_version as usize);
            serial_print_str(" gicr0="); serial_print_hex(ranges[0].0);
            serial_print_str(" len="); serial_print_hex(ranges[0].1);
            serial_print_str(" nr="); serial_print_hex(m.gicr_n);
            serial_print_str(" its="); serial_print_hex(m.its_n);
            serial_print_str(" cpus="); serial_print_hex(m.cpus);
            serial_print_str("\n");
        }
        if let Some(g) = p.gtdt {
            gic.ppi_virt = g.virt;
            gic.ppi_phys = g.ns_el1;
            arch_aarch64::hyp::note_gtdt_el2(g.el2);
            serial_print_str("[ACPI] GTDT virt="); serial_print_hex(g.virt as usize);
            serial_print_str(" ns_el1="); serial_print_hex(g.ns_el1 as usize);
            serial_print_str("\n");
        }
        arch_aarch64::gic::set_platform(&gic);
        if let Some(m) = p.madt {
            arch_aarch64::its::set_acpi_bases(&m.its[..m.its_n], &m.its_id[..m.its_n]);
            for i in 0..m.its_n {
                serial_print_str("[ACPI] ITS["); serial_print_hex(i);
                serial_print_str("] id="); serial_print_hex(m.its_id[i] as usize);
                serial_print_str(" base="); serial_print_hex(m.its[i] as usize);
                serial_print_str("\n");
            }
        }
        for m in &p.iort[..p.iort_n] {
            arch_aarch64::its::set_rid_map(m.input, m.count, m.output);
            arch_aarch64::its::set_iort_its_id(m.its_id);
        }
        // Compact IORT dump: type/offset/length, then every ID mapping
        // (input count output -> target node offset, flags) and ITS group ids.
        boot::acpi_a64::iort_nodes(p.iort_raw, &mut |ty, off, b| {
            let w = |o: usize| -> usize { if o + 4 <= b.len() { u32::from_le_bytes([b[o], b[o+1], b[o+2], b[o+3]]) as usize } else { 0 } };
            serial_print_str("[IORT] node ty="); serial_print_hex(ty as usize);
            serial_print_str(" off="); serial_print_hex(off);
            serial_print_str(" len="); serial_print_hex(b.len());
            if ty == 0 {
                serial_print_str(" its_n="); serial_print_hex(w(16));
                serial_print_str(" id0="); serial_print_hex(w(20));
            } else if ty == 2 {
                serial_print_str(" seg="); serial_print_hex(w(28));
            }
            serial_print_str("\n");
            if ty != 0 && ty != 1 {
                let (cnt, moff) = (w(8), w(12));
                for i in 0..cnt.min(8) {
                    let e = moff + i * 20;
                    serial_print_str("[IORT]   map in="); serial_print_hex(w(e));
                    serial_print_str(" n="); serial_print_hex(w(e + 4));
                    serial_print_str(" out="); serial_print_hex(w(e + 8));
                    serial_print_str(" ->"); serial_print_hex(w(e + 12));
                    serial_print_str(" fl="); serial_print_hex(w(e + 16));
                    serial_print_str("\n");
                }
            }
        });
        if let Some(u) = p.spcr {
            let ns = u.kind == UartKind::Ns16550;
            let moved = arch_aarch64::uart::phys_base() != u.base as usize;
            arch_aarch64::uart::set_platform(u.base as usize, ns, u.reg_shift, u.access_bytes);
            arch_aarch64::gic::set_uart_intid(u.gsi);
            BOOT_INFO.uart_base = u.base;
            // Make the (possibly different) console reachable before init.
            let (kp, kv) = KERNEL_ADDR_REQUEST.response()
                .map_or((0, 0), |k| (k.physical_base as usize, k.virtual_base as usize));
            if moved { arch_aarch64::early::arm_uart(hhdm as usize, kp, kv); }
            serial_print_str("[ACPI] SPCR uart="); serial_print_hex(u.base as usize);
            serial_print_str(if ns { " ns16550" } else { " pl011" });
            serial_print_str(" shift="); serial_print_hex(u.reg_shift as usize);
            serial_print_str(" gsi="); serial_print_hex(u.gsi as usize);
            serial_print_str("\n");
        }
        if p.ecam_n > 0 {
            boot::acpi::set_mcfg_regions(&p.ecam[..p.ecam_n]);
            BOOT_INFO.pci_ecam_base = boot::acpi_a64::segment0_base(&p.ecam[..p.ecam_n]);
            serial_print_str("[ACPI] MCFG segments="); serial_print_hex(p.ecam_n);
            serial_print_str(" ecam0="); serial_print_hex(p.ecam[0].base as usize);
            serial_print_str("\n");
        }
        match p.psci {
            Psci::None => {}
            c => {
                arch_aarch64::smp::set_psci_conduit(c == Psci::Hvc);
                serial_print_str(if c == Psci::Hvc { "[ACPI] FADT PSCI conduit HVC\n" } else { "[ACPI] FADT PSCI conduit SMC\n" });
            }
        }
    }
}


/// Limine handed us no DTB (UEFI+ACPI, or a loader that leaves one in RAM):
/// look for one in the first 32 MiB of RAM *before* `mm::init_with_map`, so
/// its `/memreserve/` and `/reserved-memory` ranges reach `early_dtb_reserve`
/// while `buddy::reserve_range` still works. Until 2026-10-23 this scan ran
/// after the allocator was up and only uart/ecam were taken from it. The
/// kernel is built soft-float, so `parse` is safe before `arch_aarch64::init`;
/// the bootloader's HHDM maps only memory-map regions, so every page is
/// probed with `AT S1E1R` first and unmapped ones are skipped, not faulted on.
#[cfg(target_arch = "aarch64")]
fn early_dtb_ram_scan(hhdm: usize) {
    let bi = unsafe { &*core::ptr::addr_of!(BOOT_INFO) };
    if bi.uart_base != 0 && bi.pci_ecam_base != 0 { return; }
    let cnt = || -> u64 { let v: u64; unsafe { core::arch::asm!("isb", "mrs {v}, cntvct_el0", v = out(reg) v, options(nostack)); } v };
    let freq: u64 = { let f: u64; unsafe { core::arch::asm!("mrs {f}, cntfrq_el0", f = out(reg) f, options(nostack)); } f.max(1) };
    let t0 = cnt();
    let (hit, skipped) = unsafe {
        boot::device_tree::scan_for_dtb(0x4000_0000 + hhdm, 8192, &mut |va| {
            let par: u64;
            core::arch::asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1",
                             va = in(reg) va, par = out(reg) par, options(nostack));
            par & 1 == 0
        })
    };
    serial_print_str("[early] dtb ram scan: ");
    match hit {
        Some(va) => {
            let info = unsafe { boot::device_tree::parse(va) };
            *EARLY_RAM_DTB.lock() = Some((va - hhdm, info.uart_base, info.pci_ecam_base));
            serial_print_str("found at ");
            serial_print_hex(va - hhdm);
        }
        None => serial_print_str("none"),
    }
    serial_print_str(" (unmapped pages skipped: ");
    serial_print_hex(skipped);
    serial_print_str(", ");
    let us = (cnt() - t0).saturating_mul(1_000_000) / freq;
    let mut buf = [0u8; 20];
    let (mut n, mut i) = (us, buf.len());
    loop { i -= 1; buf[i] = b'0' + (n % 10) as u8; n /= 10; if n == 0 { break; } }
    serial_print_str(unsafe { core::str::from_utf8_unchecked(&buf[i..]) });
    serial_print_str(" us)\n");
}

/// The DTB `/memreserve/` and `/reserved-memory` ranges this boot honoured
/// (`early_dtb_reserve`). They are reserved in the buddy allocator only; the
/// BootInfo memory map still calls them RAM, so kexec carves them out of the
/// next kernel's `/memory` (`kexec::info::build`), which never sees the
/// firmware's DTB. On the Pi 5 this is BL31 at 0..0x80000 (`atf@0`, no-map):
/// a next kernel that allocated it would overwrite the PSCI firmware.
#[cfg(target_arch = "aarch64")]
pub const DTB_RESERVED_MAX: usize = 32;
#[cfg(target_arch = "aarch64")]
pub static DTB_RESERVED: spin::Mutex<([(u64, u64); DTB_RESERVED_MAX], usize)> =
    spin::Mutex::new(([(0, 0); DTB_RESERVED_MAX], 0));
#[cfg(target_arch = "aarch64")]
fn dtb_reserved_record(base: u64, end: u64) {
    if end <= base { return; }
    let mut g = DTB_RESERVED.lock();
    let n = g.1;
    if n < DTB_RESERVED_MAX { g.0[n] = (base, end); g.1 = n + 1; }
    else { serial_print_str("[early] dtb reserved: table full, range not passed to kexec\n"); }
}
/// Keep the allocator off every DTB `/memreserve/` entry and `/reserved-memory`
/// child (firmware, ATF/BL31, mailboxes, CMA). Limine's UEFI map usually
/// already excludes them; a direct DTB boot (Pi 5) calls that RAM usable.
#[cfg(target_arch = "aarch64")]
fn early_dtb_reserve() {
    let n = boot::device_tree::reserved_ranges(&mut |r| {
        let end = r.base.saturating_add(r.size);
        mm::buddy::reserve_range(r.base as usize, end as usize);
        dtb_reserved_record(r.base, end);
        serial_print_str("[early] dtb reserved: ");
        serial_print_hex(r.base as usize);
        serial_print_str("-");
        serial_print_hex(end as usize);
        serial_print_str(if r.memreserve { " memreserve" } else { " reserved-memory/" });
        serial_print_str(r.name_str());
        if r.no_map { serial_print_str(" no-map"); }
        serial_print_str("\n");
    });
    if n == 0 { serial_print_str("[early] dtb reserved: none\n"); }
    nomap_test_ranges(&mut |s, t| mm::buddy::reserve_range(s as usize, t as usize));
}

/// `mm.nomaptest=0xSTART-0xEND[,...]` (QEMU guard): treat these ranges as DTB
/// `/reserved-memory` `no-map` children -- reserved from the allocator and
/// taken out of the HHDM by `early_nomap_a64`.
#[cfg(target_arch = "aarch64")]
fn nomap_test_ranges(f: &mut dyn FnMut(u64, u64)) {
    let Some(v) = cmdline_knob("mm.nomaptest") else { return };
    for part in v.split(',') {
        let mut it = part.splitn(2, '-');
        if let (Some(a), Some(b)) = (it.next().and_then(parse_num), it.next().and_then(parse_num)) {
            if a < b { f(a, b); }
        }
    }
}

/// Physical address behind `va` (`AT S1E1R`), if it is mapped.
#[cfg(target_arch = "aarch64")]
fn a64_pa(va: u64) -> Option<u64> {
    let par: u64;
    unsafe {
        core::arch::asm!("at s1e1r, {va}", "isb", "mrs {par}, par_el1",
                         va = in(reg) va, par = out(reg) par, options(nostack));
    }
    if par & 1 != 0 { None } else { Some((par & boot::hhdm_a64::OA_MASK) | (va & 0xFFF)) }
}

/// Break-before-make swap of a live HHDM block for the table `d` that maps
/// the same output in finer leaves (`hhdm_a64::unmap`). Refused when the
/// block `[base, base + size)` holds this code, the stack or the table
/// holding `slot`: between the zeroing and the rewrite every access to the
/// block faults. Interrupts are masked across the window; the APs are not up.
#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn a64_bbm(slot: *mut u64, d: u64, base: u64, size: u64) -> bool {
    let inside = |va: u64| a64_pa(va).map_or(true, |p| p >= base && p - base < size);
    let sp: u64;
    unsafe { core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack)); }
    let pc = a64_bbm as *const () as u64;
    if inside(sp) || inside(sp.wrapping_sub(256)) || inside(pc) || inside(pc + 0x400) || inside(slot as u64) {
        return false;
    }
    unsafe {
        core::arch::asm!(
            "mrs {f}, daif",
            "msr daifset, #0xf",
            "str xzr, [{s}]",
            "dsb ishst",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            "str {d}, [{s}]",
            "dsb ishst",
            "isb",
            "msr daif, {f}",
            s = in(reg) slot, d = in(reg) d, f = out(reg) _, options(nostack));
    }
    true
}

/// Pick the DMA coherency mode (`mm::dma_cache`): non-coherent on a BCM2711/
/// BCM2712 DTB without `dma-coherent`, coherent otherwise, overridden by
/// `dma.coherent=0|1`; then
/// self-test the non-coherent range maintenance on a scratch page whatever
/// the mode: line counts at alignment edges, and bytes beside an unaligned
/// invalidate range (dirty in the cache) must survive it.
#[cfg(target_arch = "aarch64")]
fn early_dma_cache(hhdm: u64) {
    use mm::dma_cache as dc;
    // Per-device `dma-coherent` is not reliable as a platform signal: the DTB
    // QEMU virt hands over through UEFI carries none, yet its DMA snoops.
    // Non-coherent = a Broadcom BCM2711/BCM2712 board (Pi 4/5, RP1 behind a
    // non-snooping PCIe root) whose DTB does not mark anything coherent.
    let dt = unsafe { boot::device_tree::has_property_name(b"dma-coherent") };
    let bcm = unsafe {
        boot::device_tree::struct_contains(b"brcm,bcm2712").unwrap_or(false)
            || boot::device_tree::struct_contains(b"brcm,bcm2711").unwrap_or(false)
    };
    // A kexec FDT is "linux,dummy-virt": the kernel that built it passes its
    // own non-coherent mode on (`fdt_build`), or a Pi would come up coherent.
    let kx = unsafe { boot::device_tree::has_property_name(b"leandros,dma-noncoherent") } == Some(true);
    let c = match cmdline_knob("dma.coherent") {
        Some("0") => false, Some("1") => true,
        _ => !((bcm && dt != Some(true)) || kx),
    };
    dc::set_coherent(c);
    let line = dc::dline();
    let Some(pg) = mm::buddy::alloc(0) else { return };
    let va = (hhdm + pg as u64) as usize;
    let buf = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, 4096) };
    let (mut cases, mut bad) = (0u32, 0u32);
    for off in [0usize, 1, line / 2, line - 1, line, 3 * line + 5] {
        for len in [0usize, 1, line - 1, line, line + 1, 2 * line - 1, 5 * line + 3, 1024] {
            for (i, b) in buf.iter_mut().enumerate() { *b = (i as u8) ^ 0x5A; }
            dc::clean_range(va + off, len);
            if dc::last_lines() != dc::clean_lines(va + off, len, line) { bad += 1; }
            // Dirty the bytes just outside, then invalidate the range.
            if off > 0 { buf[off - 1] = 0xEE; }
            if off + len < 4096 { buf[off + len] = 0xEE; }
            dc::invalidate_range(va + off, len);
            let p = dc::plan(va + off, len, line);
            let want = p.head.is_some() as usize + p.tail.is_some() as usize + (p.body.1 - p.body.0) / line;
            if dc::last_lines() != want || want != dc::clean_lines(va + off, len, line) { bad += 1; }
            if off > 0 && buf[off - 1] != 0xEE { bad += 1; }
            if off + len < 4096 && buf[off + len] != 0xEE { bad += 1; }
            if (off..off + len).any(|i| buf[i] != (i as u8) ^ 0x5A) { bad += 1; }
            cases += 1;
        }
    }
    mm::buddy::free(pg, 0);
    serial_print_str(if c { "[early] dma: coherent" } else { "[early] dma: NON-COHERENT (cache maintenance on sync)" });
    serial_print_str(match dt { Some(true) => ", dtb dma-coherent", Some(false) => ", dtb without dma-coherent", None => ", no dtb" });
    if bcm { serial_print_str(", bcm27xx"); }
    if kx { serial_print_str(", kexec fdt non-coherent"); }
    serial_print_str(", line ");
    print_number(line as u32);
    serial_print_str(", selftest ");
    print_number(cases - bad.min(cases));
    serial_print_str("/");
    print_number(cases);
    serial_print_str(if bad == 0 { " ok\n" } else { " \x1b[31mFAIL\x1b[0m\n" });
}

/// DTB `/reserved-memory` children marked `no-map` (and `mm.nomaptest`
/// ranges) must have no cacheable alias: on a non-coherent SoC (Pi 5) a
/// speculative line fill or a dirty eviction through the HHDM corrupts what
/// the firmware or a device keeps there. Both the bootloader HHDM (Limine)
/// and the direct-boot 1 GiB blocks map them Normal WB, so take them out
/// here, after mm is up (split tables come from the buddy allocator), as
/// Linux leaves them out of its linear map. Each range is rounded out to
/// pages, then verified with `AT`. `mm.nomap=0` skips the unmap (A/B: the
/// verification then reports the range still mapped).
#[cfg(target_arch = "aarch64")]
fn early_nomap_a64(hhdm: u64) {
    let mut ranges = [(0u64, 0u64); 32];
    let mut n = 0;
    let mut push = |s: u64, t: u64| if n < ranges.len() { ranges[n] = (s & !0xFFF, (t + 0xFFF) & !0xFFF); n += 1; };
    boot::device_tree::reserved_ranges(&mut |r| if r.no_map { push(r.base, r.base.saturating_add(r.size)); });
    nomap_test_ranges(&mut |s, t| push(s, t));
    if n == 0 { return; }
    let Some((root, bits)) = a64_ttbr1() else { return };
    let skip = cmdline_knob("mm.nomap") == Some("0");
    let table = |p: u64| a64_table(hhdm, p);
    for &(s, t) in &ranges[..n] {
        serial_print_str("[early] nomap: ");
        serial_print_hex(s as usize);
        serial_print_str("-");
        serial_print_hex(t as usize);
        if !skip {
            let mut alloc = || mm::buddy::alloc(0).map(|p| p as u64);
            let mut bbm = |slot: *mut u64, d: u64, b: u64, z: u64| a64_bbm(slot, d, b, z);
            let st = unsafe { boot::hhdm_a64::unmap(root, bits, hhdm, s, t, &table, &mut alloc, &mut bbm) };
            unsafe { core::arch::asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack)); }
            serial_print_str(" cleared ");
            print_number(st.cleared);
            serial_print_str(" split ");
            print_number(st.splits);
            serial_print_str(" left ");
            serial_print_hex(st.left as usize);
        }
        // Verify: the first and last page gone, a cheap sample in between.
        let mut still = 0u32;
        let mut a = s;
        while a < t {
            if a64_mapped(hhdm + a) { still += 1; }
            a += if t - s > (64 << 20) { 1 << 20 } else { 4096 };
        }
        if a64_mapped(hhdm + t - 4096) { still += 1; }
        if still == 0 {
            serial_print_str(" -> unmapped\n");
        } else {
            serial_print_str(" -> \x1b[33mSTILL MAPPED\x1b[0m (");
            print_number(still);
            serial_print_str(" probes)\n");
        }
    }
}

fn early_fb_report() {
    boot::earlyfb::disable();
    if let Some((w, h, pitch, bpp, model, m, n)) = *EARLY_FB_INFO.lock() {
        let s = alloc::format!(
            "[BOOT] limine framebuffer: {} reported, using #0 {}x{} pitch {} bpp {} model {} masks r{}@{} g{}@{} b{}@{} (earlyfb stages 1-15 passed)\n",
            n, w, h, pitch, bpp, model, m[0], m[1], m[2], m[3], m[4], m[5]);
        serial_print_str(&s);
    }
}
