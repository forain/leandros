//! PID-1 init task — first process after the kernel bootstraps.
//!
//! Sets up the in-kernel servers (VFS, net, TTY), probes hardware drivers,
//! then extracts `bin/init` from the initrd and spawns it as the first user
//! process — everything after that (getty, login, the shell) is userland.

use crate::serial_print_str;
use crate::serial_print_hex;
use mm::paging::PageFlags;

/// Gate the `[CPIO]` initrd-lookup debug prints. `find_in_initrd` runs on every
/// execve that misses the VFS/RamFS (the initrd only holds `bin/init`), so a
/// process-spawn-heavy workload floods the serial console with per-file compare
/// lines. Off by default; flip to `true` when debugging initrd extraction.
const DBG_CPIO: bool = false;

extern "C" {
    fn arch_alloc_page_table_root() -> usize;
}

/// Per-task teardown run by the scheduler when a task exits.
fn task_exit_cleanup(pid: u32) {
    ipc::port::release_by_owner(pid);
    evdev_server::release_pid(pid);
    vfs_server::mnt::callctx_exit(pid);
    vfs_server::lock_waiter_gone(pid);
    crate::loopdisk::task_gone(pid);
    fscore::detach::forget(|t| t == pid);
}

/// The main entry point for the kernel's init task.
/// NVMe identity (model, serial, EBS device name, namespace id) of registry
/// entry `d`, a disk or a partition of one; `None` for every other class.
fn nvme_ident(d: &drivers::blockdev::DiskDesc) -> Option<vfs_server::block::DiskIdent> {
    if d.class != "nvme" { return None; }
    let disk = match d.parent { Some(p) => drivers::blkdev::describe(p)?, None => *d };
    let name = core::str::from_utf8(&disk.name[..disk.nlen as usize]).ok()?;
    let (i, nsid) = drivers::nvme::ident(name)?;
    Some(vfs_server::block::DiskIdent {
        model: i.model, mlen: i.mlen, serial: i.serial, slen: i.slen,
        ebs: i.ebs, elen: i.elen, amzn: i.amzn, nsid,
    })
}

/// A write to `/sys/.../remove` of a USB device (`sysfs_server::usb::remove_attr`): commit the write caches of the disks on
/// it, as Linux does when a drive that still answers leaves, then have the hot-plug thread detach it and wait for that.
fn usb_remove(bus: u8, port: u8, route: u32, address: u8) -> i32 {
    let mut at = alloc::format!("platform/usb{bus}/{bus}-{port}");
    let mut r = route;
    while r & 0xF != 0 { at.push_str(&alloc::format!(".{}", r & 0xF)); r >>= 4; }
    for i in (0..drivers::blkdev::device_count()).filter_map(drivers::blkdev::id_at) {
        let on_it = drivers::blkdev::describe(i).is_some_and(|d| d.parent.is_none()
            && d.sys_parent.strip_prefix(at.as_str()).is_some_and(|x| x.starts_with(['/', '.'])));
        if on_it { drivers::blkdev::flush(i); }
    }
    while !usb::request_remove(bus, port, route, address) {
        if sched::has_deliverable_signal() { return -4; }
        sched::kthread::msleep(50);
    }
    // Longer only while a request on the drive hangs: the removal goes on without the caller then.
    for _ in 0..1500 {
        if !usb::remove_pending(bus, port, route, address) || sched::has_deliverable_signal() { break; }
        sched::kthread::msleep(20);
    }
    0
}

/// Place and caches of every CPU: each CPU's own CPUID.
#[cfg(target_arch = "x86_64")]
fn cpu_topology(_: &boot::BootInfo) -> alloc::vec::Vec<cputopo::Cpu> {
    (0..sched::active_cpu_count()).map(arch_x86_64::cpus::topology).collect()
}

/// Place and caches of every CPU: the PPTT of ACPI, or the device tree. Where they don't name the caches, `CLIDR_EL1` at
/// least says which there are.
#[cfg(target_arch = "aarch64")]
fn cpu_topology(bi: &boot::BootInfo) -> alloc::vec::Vec<cputopo::Cpu> {
    use alloc::vec::Vec;
    let ids: Vec<u64> = (0..sched::active_cpu_count()).map(|i| arch_aarch64::smp::mpidr_of(i).unwrap_or(u64::MAX)).collect();
    let mut uids = alloc::vec![u32::MAX; ids.len()]; // bounded: the CPUs
    // SAFETY: the ACPI tables stay mapped at the HHDM; `find_table` checked the signature.
    let pptt = unsafe {
        boot::acpi::for_each_madt_cpu(bi.rsdp_addr, bi.hhdm_offset, &mut |c| {
            if c.kind != boot::acpi::MADT_GICC { return; }
            if let Some(i) = ids.iter().position(|&m| m == c.id & 0xff_00ff_ffff) { uids[i] = c.uid; }
        });
        boot::acpi::find_table(bi.rsdp_addr, bi.hhdm_offset, b"PPTT").and_then(|t| {
            let len = core::ptr::read_unaligned(t.add(4) as *const u32) as usize;
            (36..1 << 20).contains(&len).then(|| core::slice::from_raw_parts(t, len))
        })
    };
    let mut v = pptt.and_then(|t| cputopo::pptt::cpus(t, &uids))
        // SAFETY: the recorded tree stays mapped.
        .or_else(|| unsafe { boot::device_tree::recorded_dtb() }.and_then(|t| cputopo::dt::cpus(t, &ids)))
        .unwrap_or_else(|| (0..ids.len()).map(cputopo::Cpu::unknown).collect());
    let clidr: u64;
    // SAFETY: a read of an ID register.
    unsafe { core::arch::asm!("mrs {}, clidr_el1", out(reg) clidr, options(nomem, nostack)); }
    for (i, c) in v.iter_mut().enumerate() { if c.caches.is_empty() { c.caches = cputopo::clidr(i, clidr); } }
    v
}

pub fn init_task_main(boot_info: &boot::BootInfo) {
    serial_print_str("[INIT] Kernel init task starting\n");
    // Hardware watchdog first (lane pisdmisc): a hang in any later bring-up resets the Pi.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    drivers::rpi_misc::early_wdt(crate::boot_cmdline().unwrap_or(""), boot_info.hhdm_offset);
    // AMD FCH hardware watchdog (lane fchwdt): `wdt.fch=<s>` / `trial.deadline=<min>`; inert on QEMU and Intel.
    #[cfg(target_arch = "x86_64")]
    drivers::fch_wdt::init(crate::boot_cmdline().unwrap_or(""));

    // Registers the task-exit hook that releases a dying process's IPC reply
    // ports (ipc::port::release_by_owner). Without this, every process that
    // ever calls into a mounted filesystem (which lazily allocates its own
    // reply port on first use) leaks that port forever — the port table's
    // real backing storage is only 64 buckets, so the 64th distinct process
    // to touch a mounted fs permanently exhausts it for the rest of the
    // uptime. See servers/vfs's call_port: a failed port::create() there is
    // treated as silent success (an empty, all-zero reply), so callers like
    // sys_execve's ELF-size lookup see a phantom empty file instead of an
    // error.
    // Held spin::Mutex accounting for might_sleep / preemption (sched::spinheld).
    sched::spinheld::init();
    sched::irqctx::parse_cmdline(crate::boot_cmdline().unwrap_or(""));
    sched::ptrace::init(crate::boot_cmdline().unwrap_or(""));
    sched::landlock::init(crate::boot_cmdline().unwrap_or(""));
    #[cfg(target_arch = "x86_64")]
    sched::lockdep::set_backtrace(arch_x86_64::idt::panic_backtrace);
    #[cfg(target_arch = "aarch64")]
    sched::lockdep::set_backtrace(arch_aarch64::exception::panic_backtrace);
    sched::lockdep::init(crate::boot_cmdline().unwrap_or(""));
    ipc::init();
    // ipc::init registered port::release_by_owner; the hook is a single slot,
    // so replace it with one that also retires the exiting task's pid-keyed
    // evdev queues (they have no VFS_CLOSE of their own).
    sched::register_task_exit_hook(task_exit_cleanup);

    // Wire the mm crate's file-backed-VMA hooks to the kernel's exec-file
    // registry (demand-paged exec reads ELF pages in from page faults).
    crate::syscall::init_exec_file_backing();

    // Make every path out of a task — including signal-initiated death, which
    // bypasses the EXIT syscall entirely — release its fds, pipes, sockets and
    // TTY state. See syscall::init_exit_teardown.
    crate::syscall::init_exit_teardown();

    // ── In-Kernel Servers ──────────────────────────────────────────────────
    if crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "cdev.selftest=1")) {
        vfs_server::cdev::selftest_register(64);
    }
    if let Some(vfs_port) = vfs_server::init(0) {
        crate::syscall::set_vfs_server_port(vfs_port);
        serial_print_str("[INIT] VFS server port: ");
        crate::print_number(vfs_port);
        serial_print_str("\n");
    }
    if let Some(p) = evdev_server::init(0) {
        serial_print_str("[INIT] evdev server port: ");
        crate::print_number(p);
        serial_print_str("\n");
        // Opt-in: serial-console bytes also typed on a "serial-kbd" evdev
        // node (openbugs L12 #67; off by default, the serial line is a tty).
        if crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "evdev.serialkbd=1")) {
            let n = evdev_server::set_serial_kbd(true);
            serial_print_str("[INIT] evdev.serialkbd=1: serial-kbd is event");
            crate::print_number(n as _);
            serial_print_str("\n");
        }
    }
    crate::fstype::init();
    crate::f2fsfs::set_cmdline(crate::boot_cmdline().unwrap_or(""));
    memfs_server::set_cmdline(crate::boot_cmdline().unwrap_or(""));
    // /dev is a memfs instance (docs/design/devtmpfs.md).
    vfs_server::devtmpfs::set_cmdline(crate::boot_cmdline().unwrap_or(""));
    {
        let r = memfs_server::devtmpfs_init();
        if r != 0 { panic!("devtmpfs: mounting /dev on memfs failed (rc={}); refusing to boot with a degraded /dev", r); }
        serial_print_str("[INIT] devtmpfs on memfs\n");
    }
    // tmpfs.builtin=: /tmp, /dev/shm and /run on memfs instances (docs/design/fscore-memfs.md).
    if crate::syscall::mount_builtin_tmpfs() != 0 { serial_print_str("[INIT] built-in tmpfs trees on memfs\n"); }
    #[cfg(feature = "drv-fuse-fs")]
    if let Some(p) = fuse_server::init(0) {
        serial_print_str("[INIT] fuse server port: ");
        crate::print_number(p);
        serial_print_str("\n");
    }
    drivers::virtio_keyboard::init();

    // Initialize DRM server and check for success
    if let Some(p) = drm_server::init(0) {
        serial_print_str("[INIT] DRM server port: ");
        crate::print_number(p);
        serial_print_str("\n");
    } else {
        serial_print_str("[INIT] ERROR: DRM server initialization failed\n");
    }

    // /dev/video0: V4L2 capture over UVC cameras (ENODEV until one enumerates).
    crate::syscall::v4l2::init();
    #[cfg(feature = "drv-i2c-chardev")]
    crate::i2c_dev::init();
    crate::kvm_slot::init();

    // Initialize PipeWire server
    match pipewire_server::init(crate::boot_cmdline().unwrap_or("")) {
        Ok(p) => {
            serial_print_str("[INIT] PipeWire server port: ");
            crate::print_number(p);
            serial_print_str("\n");
            crate::syscall::set_audio_server_port(p);
        },
        Err(_) => {
            serial_print_str("[INIT] ERROR: PipeWire server initialization failed\n");
        }
    }

    // K2 poll-deadline tick hook: wakes finite-timeout poll/select/epoll_wait
    // waiters and timerfd sleepers on time (audio keeps its own hook slot).
    sched::register_tick_hook(crate::syscall::poll_deadline_tick);
    // …and the same service from each CPU's one-shot deadline interrupt, so a
    // timed wait wakes at its deadline rather than at the next tick edge.
    sched::register_deadline_hook(crate::syscall::poll_deadline_service);
    sched::register_clock_ns(crate::syscall::clock_ns_for_sched);
    // Address-space teardown passes a reschedule point every few hundred
    // pages, so a multi-GiB exit does not hold its CPU with IRQs masked.
    mm::vmm::register_teardown_resched(sched::kthread::cond_resched);
    // CPU-clock timers (ITIMER_VIRTUAL/PROF, CPU-time POSIX timers) fire on
    // their group's returns to user space.
    sched::register_cpu_timer_hook(tty_server::service_cpu_timers);
    sched::register_timer_dequeue_hook(tty_server::timer_dequeued);
    sched::register_log_hook(crate::stat_line);

    // ── Block Devices & Filesystems ──────────────────────────────────────────
    // SD-card boards: `sdhci.multi=1` / `sdhci.multitest=1` before the probe.
    #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
    drivers::sdhci::configure_opt(crate::boot_cmdline());
    drivers::blkdev::set_rw_list(crate::boot_cmdline().unwrap_or(""));
    drivers::blkdev::init();
    // Raspberry Pi 5: ACT LED on SD I/O and the power button (KEY_POWER);
    // BCM2712 GPIO only, no PCIe. `pi5.board=0` disables it.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    if !crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "pi5.board=0")) {
        drivers::pi5_board::init();
    }
    // Raspberry Pi 5: PCIe root complex for RP1 (Ethernet, USB). On by default;
    // `pcie.rpi5=0` turns it off. Bounded (<= ~0.4 s) and inert on failure.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    if crate::boot_cmdline().map_or(true, |c| !c.split_ascii_whitespace().any(|t| t == "pcie.rpi5=0")) {
        drivers::rp1::GEM_IRQ.store(crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "rp1.irq=1")),
            core::sync::atomic::Ordering::Relaxed);
        drivers::rp1::GEM_DIRECT.store(crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "macb.attach=direct")),
            core::sync::atomic::Ordering::Relaxed);
        drivers::brcmstb_pcie::configure(crate::boot_cmdline().unwrap_or(""));
        drivers::rp1_fan::configure(crate::boot_cmdline().unwrap_or(""));
        drivers::brcmstb_pcie::init();
        if drivers::brcmstb_pcie::is_up() && drivers::brcmstb_pcie::stage(16) {
            drivers::rp1::probe();
        }
        drivers::brcmstb_pcie::stage_done();
        drivers::pci::serial_debug("[pcie] state=");
        drivers::pci::serial_debug(drivers::brcmstb_pcie::state());
        drivers::pci::serial_debug("\n");
    } else {
        drivers::pci::serial_debug("[pcie] off (pcie.rpi5=0)\n");
    }
    // Raspberry Pi 5: power the CYW43455 and bring sdio2 up as an SDIO host.
    // One `[sdio]` line either way; inert on failure, bounded to ~2 s.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "drv-brcmf"))]
    drivers::brcmf::sdio_host::boot_probe();
    // Publish the disks to the VFS, which owns /dev/vd*, /dev/loopN and the
    // synthesized /sys/class/block tree. `vfs-server` deliberately does not
    // depend on `drivers` (the VFS sits below the device layer), so the
    // backend crosses the boundary as this vtable — the same shape the DRM
    // dmabuf hook uses. Registered here because this crate is the one place
    // that already depends on both.
    // procfs: partial synth mount at /proc (families moved off the VFS intercepts).
    if procfs_server::mount() != 0 { serial_print_str("[procfs] mount failed\n"); }
    mm::kstack::set_trace(crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|w| w == "kstack.trace=1")));
    if crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|w| w == "memcg=1")) && !sched::memcg_init() {
        serial_print_str("[memcg] no memory for the page table of the accounting: memory.max is not enforced\n");
    }
    // sysfs: the synthetic tree (fscore::synth) at /sys, replacing the staged-on-disk skeleton.
    {
        sysfs_server::kern::TEST_ATTR.store(crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|w| w == "sysfs.test=1")), core::sync::atomic::Ordering::Relaxed);
        sysfs_server::cpu::set(cpu_topology(boot_info));
        sysfs_server::params::set_modules(sysfs_server::params::Modules { each: crate::kmod::exports::params, store: crate::kmod::exports::param_store });
        let r = sysfs_server::mount(cfg!(feature = "rpi5"));
        if r != 0 { serial_print_str("[sysfs] mount failed\n"); }
    }
    if let Some(n) = crate::boot_cmdline().and_then(|c| c.split_ascii_whitespace()
        .find_map(|t| t.strip_prefix("sched.check=")?.parse::<u64>().ok())) {
        sched::set_percpu_check_ticks(n);
    }
    // `sched.sysacct=1`: per-syscall census rows from boot (else the first
    // /proc/sysstat read turns them on).
    if crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "sched.sysacct=1")) {
        sched::sysacct::set_census(true);
    }
    if let Some(c) = crate::boot_cmdline() {
        serial_print_str("[BLK] kernel cmdline: ");
        vfs_server::cmdline_redact::redact(c, serial_print_str); // never echo wifi.psk= etc.
        serial_print_str("\n");
        // Test hook (espresettest, openbugs #80): a kernel that never reaches
        // userland -- it hangs before init runs, so this boot cannot change
        // anything on the boot medium.
        if c.split_ascii_whitespace().any(|t| t == "leandros.testhang=1") {
            serial_print_str("[BOOT] leandros.testhang=1: hanging before userland\n");
            loop {
                core::hint::spin_loop();
            }
        }
    }
    drivers::cmdline_secrets::stashed_keys(|k| {
        serial_print_str("[BLK] kernel cmdline: secret knob ");
        serial_print_str(k);
        serial_print_str("= lifted off the command line (deprecated; use a root-only file)\n");
    });
    // The disk Limine loaded us from: the /dev/root tie-break when several
    // removable f2fs volumes qualify. Logged so a wrong pick can be explained.
    {
        let mut txt = [0u8; 36];
        let (kind, n) = match crate::boot_disk() {
            Some(drivers::blkdev::BootDisk::Gpt(g)) =>
                ("GPT disk GUID ", drivers::partscan::PartUuid::Gpt(g).format(&mut txt)),
            Some(drivers::blkdev::BootDisk::Mbr(s)) =>
                ("MBR disk signature ", drivers::partscan::PartUuid::Mbr { disk_sig: s, pno: 0 }.format(&mut txt) - 3),
            None => ("unknown", 0),
        };
        serial_print_str("[BLK] boot disk: ");
        serial_print_str(kind);
        serial_print_str(core::str::from_utf8(&txt[..n]).unwrap_or("?"));
        serial_print_str("\n");
    }
    static DISK_OPS: vfs_server::block::DiskOps = vfs_server::block::DiskOps {
        disk_slots: || drivers::blkdev::device_count(),
        disk_at: |slot| drivers::blkdev::id_at(slot),
        // Names, parents and sizes straight from the registry (no I/O): the
        // VFS mirrors every disk and kernel-scanned partition, including ones
        // a USB disk registers long after boot.
        // (Not a mounted loop device: that has its node.)
        describe: |i| drivers::blkdev::describe(i).filter(|d| d.class != "loop").map(|d| vfs_server::block::DiskInfo {
            name: d.name,
            nlen: d.nlen,
            parent: d.parent,
            pno: d.pno,
            start: d.start_bytes,
            bytes: d.bytes,
            lbs: d.sector_size,
            removable: d.removable,
            scsi: d.class == "sd",
            cdrom: d.class == "sr",
            nvme: d.class == "nvme",
            mmc: d.class == "mmcblk",
            private: d.class == "mmcblk",
            ro: d.read_only,
            ordinal: d.ordinal,
            gone: d.gone,
            special: d.special,
            ident: nvme_ident(&d),
            sys_parent: d.sys_parent,
            product: d.product,
        }),
        registry_gen: || drivers::blkdev::registry_generation(),
        busy: |i| drivers::blkdev::busy_range(i),
        busy_hits: |i, off, len| drivers::blkdev::busy_hits(i, off, len),
        part_add: |i, pno, start, bytes| drivers::blkdev::part_add(i, pno, start, bytes).is_ok(),
        part_del: |i, pno| drivers::blkdev::part_del(i, pno),
        rescan: |i| drivers::blkdev::rescan(i).is_ok(),
        part_mounted: |i, pno| drivers::blkdev::part_indices(i).into_iter().any(|x| {
            (pno == 0 || drivers::blkdev::describe(x).map_or(false, |d| d.pno == pno)) && (crate::f2fsfs::dev_mounted(x) || crate::fstype::dev_mounted(x))
        }),
        mounted_hits: |i, off, len| core::iter::once(i).chain(drivers::blkdev::part_indices(i)).any(|x| {
            drivers::blkdev::describe(x).map_or(false, |d| off < d.start_bytes.saturating_add(d.bytes) && d.start_bytes < off.saturating_add(len))
                && (crate::f2fsfs::dev_mounted(x) || crate::fstype::dev_mounted(x))
        }),
        fs_hits: |i, off, len| core::iter::once(i).chain(drivers::blkdev::part_indices(i)).any(|x| {
            drivers::blkdev::describe(x).map_or(false, |d| off < d.start_bytes.saturating_add(d.bytes) && d.start_bytes < off.saturating_add(len))
                && (crate::f2fsfs::dev_mounted(x) || crate::fstype::dev_mounted_here(x))
        }),
        start_stop: |i, cdb| {
            let Some(op) = drivers::blockdev::start_stop_op(&cdb) else { return -25 };
            let _claim = if op & 1 == 0 { match drivers::blkdev::claim_eject(i) { Some(c) => Some(c), None => return -16 } } else { None };
            let mounted = |x: usize| crate::f2fsfs::dev_mounted(x) || crate::fstype::dev_mounted(x);
            // Linux lets a disk go with its mounts (only a CD drive answers EBUSY); here nothing is lost by accident.
            if op & 1 == 0 && (drivers::blkdev::busy_range(i).is_some() || mounted(i) || drivers::blkdev::part_indices(i).into_iter().any(mounted)) { return -16; }
            drivers::blkdev::start_stop(i, op)
        },
        read_blocks: |i, blk, buf| drivers::blkdev::read_blocks(i, blk, buf),
        write_block: |i, blk, buf| match <&[u8; 4096]>::try_from(buf) {
            Ok(b) => drivers::blkdev::write_block(i, blk, b),
            Err(_) => false,
        },
        write_blocks: |i, blk, buf| drivers::blkdev::write_blocks(i, blk, buf),
        rw_pages: |i, w, blk, p| {
            use drivers::blkdev::ZcRes as D;
            use vfs_server::block::ZcRes as V;
            match drivers::blkdev::rw_pages(i, w, blk, p) { D::Done => V::Done, D::NoZc => V::NoZc, D::Failed => V::Failed, D::Hung(e) => V::Hung(e) }
        },
        dma_epoch: |i| drivers::blkdev::dma_epoch(i),
        flush: |i| drivers::blkdev::flush(i),
        io_stats: |i| drivers::blkdev::io_stats(i),
        io_merges: |i| drivers::blkdev::io_write_merges(i),
        io_discards: |i| drivers::blkdev::io_discards(i),
        discard_info: |i| drivers::blkdev::discard_info(i),
        discard: |i, off, len, allowed| {
            use drivers::blockdev::{BlkErr, RawWriteErr as E};
            match drivers::blkdev::raw_discard(i, off, len, allowed) {
                Ok(()) => 0,
                Err(E::Io(BlkErr::Unsupported)) => -95,
                Err(E::ReadOnly | E::Io(BlkErr::ReadOnly)) => -1,
                Err(E::Fenced) => -16,
                Err(E::Unaligned | E::OutOfRange) => -22,
                Err(E::NoDevice | E::Io(BlkErr::NoDevice)) => -6,
                Err(_) => -5,
            }
        },
        set_rw: |i| match drivers::blkdev::describe(i) {
            Some(d) if d.class == "nvme" && d.parent.is_none() =>
                drivers::blkdev::set_access(i, drivers::blockdev::Access::Writable),
            // An SD card of another system, for an installer. LeandrOS's own card stays read-only outside a window.
            #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
            Some(d) if d.class == "mmcblk" && d.parent.is_none() => {
                let ok = drivers::sdhci::unlock_foreign();
                if ok { let _ = drivers::blkdev::rescan(i); } // its partitions can be mounted from now on
                ok
            }
            _ => false,
        },
        // LeandrOS's own SD card only: the driver refuses a write to any other.
        #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
        window: |_| drivers::sdhci::window_grantable(),
        #[cfg(not(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci")))]
        window: |_| true,
        set_ro: |i| match drivers::blkdev::describe(i) {
            Some(d) if d.class == "nvme" && d.parent.is_none() =>
                drivers::blkdev::set_access(i, drivers::blockdev::Access::ReadOnly),
            #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
            Some(d) if d.class == "mmcblk" && d.parent.is_none() => drivers::sdhci::lock_foreign(),
            _ => false,
        },
    };
    vfs_server::block::init(&DISK_OPS);
    vfs_server::alias::MAPPED.call_once(|| |id| crate::syscall::mapped_through(u16::MAX, id));
    vfs_server::sysctl::PANIC.call_once(|| (crate::power::panic_timeout, crate::power::set_panic_timeout));
    fscore::textbusy::MOVED.call_once(|| sched::exe_moved);
    vfs_server::mnt::MAPPED.call_once(|| crate::syscall::mapped_in_ns);
    vfs_server::mnt::END_APART.call_once(|| crate::syscall::end_volumes_apart);

    // ── USB ───────────────────────────────────────────────────────────────────
    usb::xhci::isoch::set_cmdline(crate::boot_cmdline().unwrap_or(""));
    #[cfg(feature = "drv-usb-video-class")]
    {
        usb::uvc::set_cmdline(crate::boot_cmdline().unwrap_or(""));
        usb::uvc::register_fake();
    }
    usb::class::set_autoload(crate::kmod::autoload::usb_hook);
    #[cfg(feature = "drv-usb-devio")]
    crate::usbfs_builtin::init(); // before enumeration: the class registry decides which devices get configured
    usb::set_change_hook(|| vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::USB));
    sysfs_server::usb::set_source(|| (0..usb::controller_count())
        .filter_map(|i| usb::controller_ports(i).map(|(ports, usb3)| sysfs_server::usb::Dev::root(i as u8 + 1, ports, usb3))).chain(usb::devices().into_iter().map(|d| sysfs_server::usb::Dev {
        bus: d.bus, port: d.port, route: d.route, address: d.address, vendor: d.vendor, product: d.product,
        speed_mbps: match d.speed { 2 => "1.5", 1 => "12", 3 => "480", 4 => "5000", 5 => "10000", _ => "unknown" },
        class: d.class, manufacturer: d.manufacturer, product_name: d.product_name, storage: d.storage_iface, ports: 0,
        descriptors: d.descriptors,
    })).collect());
    sysfs_server::usb::set_remover(usb_remove);
    drivers::usb_hcd::init();
    // USB Bluetooth (btusb + Intel firmware): a kthread that registers
    // /dev/hci0 once the controller is set up ([btusb] lines).
    drivers::bt::usb::start(crate::boot_cmdline().unwrap_or(""), |port| vfs_server::register_device_notify_open("/dev/hci0", port, 0, vfs_server::HCI_MAJOR, vfs_server::HCI_MINOR));
    // Permanent canary (lane kexit): kernel threads whose closure returns must
    // leave no process behind; pstest/sudotest/ps fail if one ever does.
    let _ = sched::kthread::spawn("kexit0", || {});
    let _ = sched::kthread::spawn("kexit1", || sched::kthread::msleep(50));
    // The xHCI BIOS handoff above ends the firmware's USB legacy (PS/2)
    // emulation: an i8042 that was only ever that emulation is gone now.
    #[cfg(target_arch = "x86_64")]
    arch_x86_64::keyboard::recheck("after the xHCI BIOS handoff");
    // USB sticks become sdX block devices (and their partitions sdXN) before
    // userspace init runs, so its /dev/root lookup finds a USB root on the
    // first try; init still retries for 30 s for anything slower.
    // Before the sticks are probed: usb-storage.discard, usb-storage.fua and usbms.wryield are looked up then.
    drivers::nvidia_probe::set_cmdline(crate::boot_cmdline().unwrap_or(""));
    drivers::usb_storage::set_cmdline(crate::boot_cmdline().unwrap_or(""));
    drivers::usb_storage::init();
    // Read-only NVIDIA GPU probe (no-op unless an NVIDIA display function
    // exists). Runs before klog::init so its lines sit in the RAM ring and are
    // written out by the registration flush. Options: `nvprobe.*` on the
    // Limine cmdline.
    crate::warn_cmdline_truncated();
    // PS/2 mouse / touchpad on the i8042 AUX port (needs the command line
    // for its psmouse.* knobs, and the xHCI handoff done).
    #[cfg(target_arch = "x86_64")]
    arch_x86_64::psmouse::init();
    vfs_server::set_kernel_cmdline(crate::boot_cmdline().unwrap_or("")); // /proc/cmdline
    vfs_server::set_proc_pcipm(drivers::pci::pm_report); // /proc/pcipm
    crate::seccomp_fd::init();
    vfs_server::set_kernel_obj_count(|| (crate::syscall::epoll_live(), memfs_server::anon_live())); // /proc/kobjcount
    vfs_server::set_proc_link_text(|t, what| crate::syscall::proc_link_text(t, what).map_err(|e| e as i32)); // /proc/<pid>/fd/N
    vfs_server::set_kobj_extra(|w| { // /proc/kobjcount: where memfds are made; USB and GPU objects
        let _ = write!(w, "memfd_memfs {}\nmemfd_fallbacks {}\n", memfs_server::memfd_wanted() as u32, memfs_server::memfd_fallbacks());
        let _ = write!(w, "usb_dev {}\n", usb::device_count());
        crate::kmod::exports::usb_counts(w);
        let (ctxs, objs, handles) = drivers::drm_device_interface::obj_counts();
        let _ = write!(w, "gpu_ctx {}\ngpu_bo {}\ngpu_handle {}\n", ctxs, objs, handles);
    });
    vfs_server::set_char_autoload(Some(crate::kmod::autoload::char_hook)); // open of an unclaimed char node (lane fsautoload)
    #[cfg(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"), feature = "drv-sdhci"))]
    {
        vfs_server::set_proc_sd(drivers::sdhci::proc_text); // /proc/leandros_sd
        sysfs_server::mmc::set_source(|| drivers::sdhci::card_regs().map(|(cid, csd, rca)| sysfs_server::mmc::Card { place: drivers::sdhci::sys_parent(), cid, csd, rca }));
    }
    vfs_server::set_proc_klog_ram(crate::klog::ram_only); // /proc/klog_ram (klogpersist gate)
    if crate::kexec::prevlog::keeping() { vfs_server::set_proc_klog_prev(crate::kexec::prevlog::kept_text); } // /proc/klog_prev
    vfs_server::set_proc_klog(|f| crate::klog::tail_chunks(256 << 10, f)); // /proc/klog (dmesg; boards with no ESP)
    vfs_server::klog_cmdline(crate::boot_cmdline().unwrap_or("")); // kernel.dmesg_restrict
    {
        // Wedge diagnostics: on by default on the Pi 5 (wedge=0 turns them
        // off), opt-in (wedge=1) elsewhere.
        let cl = crate::boot_cmdline().unwrap_or("");
        let off = cl.split_ascii_whitespace().any(|t| t == "wedge=0");
        let on = cl.split_ascii_whitespace().any(|t| t == "wedge=1");
        sched::wedge::set_enabled(on || (cfg!(feature = "rpi5") && !off));
        sched::wedge::armed_banner(sched::active_cpu_count());
    }
    let cl = crate::boot_cmdline().unwrap_or("");
    if cl.split_ascii_whitespace().any(|t| t == "wdog.selftest=1") {
        sched::wdog_selftest_arm();
    } else if cl.split_ascii_whitespace().any(|t| t == "wdog.selftest=2") {
        sched::wdog_selftest_arm_forever();
    }
    // Stall / soft-lockup / watchdog-stop evidence goes to the persistent klog too: default on
    // for the Pi 5 (no serial port in the field), `wdog.klog=0` opts out, `=1` forces it elsewhere.
    if cl.split_ascii_whitespace().any(|t| t == "wdog.klog=1")
        || (cfg!(feature = "rpi5") && !cl.split_ascii_whitespace().any(|t| t == "wdog.klog=0")) { sched::wdog_klog_enable(); }
    // /dev/watchdog (lane piwdt): `wdt.user=0` removes the device and keeps the kernel feeding.
    sched::wdtdev::configure(!cl.split_ascii_whitespace().any(|t| t == "wdt.user=0"));
    #[cfg(target_arch = "x86_64")]
    drivers::lapinv::run(boot_info.rsdp_addr, boot_info.hhdm_offset, crate::boot_cmdline().unwrap_or(""));
    #[cfg(all(target_arch = "x86_64", feature = "drv-i2c-i801"))]
    drivers::i2c_i801::init(crate::boot_cmdline().unwrap_or(""));
    drivers::nvidia_probe::run(
        boot_info.rsdp_addr, boot_info.hhdm_offset,
        boot_info.framebuffer_base, boot_info.framebuffer_width,
        boot_info.framebuffer_height, boot_info.framebuffer_pitch_bytes() as u32,
    );
    #[cfg(target_arch = "x86_64")]
    vfs_server::set_proc_kbdled(arch_x86_64::keyboard::led_proc_text);
    // NVMe SSDs (read-only unless nvme.rw=1): registered before klog::init so
    // the bring-up diagnostics reach the stick's log partition.
    if drivers::nvme::init(crate::boot_cmdline().unwrap_or("")) != 0 { vfs_server::set_proc_nvme(drivers::nvme::proc_text); }
    // SATA disks on AHCI (CONFIG_AHCI): registered here for the same reason.
    drivers::ahci::init(crate::boot_cmdline().unwrap_or(""));
    // Amazon (EBS) controller holding the booted root: writable without nvme.rw=1. Disks of the module: `kapi_blk_register`.
    {
        let _ = drivers::blkdev::resolve_root(crate::boot_cmdline(), crate::boot_disk());
        for i in (0..drivers::blkdev::device_count()).filter_map(drivers::blkdev::id_at) {
            if drivers::blkdev::describe(i).map_or(false, |d| d.class == "nvme" && d.parent.is_none()) {
                drivers::blkdev::boot_root_access(i, crate::boot_cmdline(), crate::boot_disk());
            }
        }
    }
    crate::kmod::exports::set_boot_fb(boot_info.framebuffer_base, boot_info.framebuffer_width, boot_info.framebuffer_height, boot_info.framebuffer_pitch_bytes() as u32);
    drivers::i915::run(&drivers::i915::BootEnv { fb_phys: boot_info.framebuffer_base, fb_width: boot_info.framebuffer_width, fb_height: boot_info.framebuffer_height, fb_pitch: boot_info.framebuffer_pitch_bytes() as u32 }); // Intel Gen9 GPU probe (+ `i915.*` bring-up)
    drivers::amdgpu::run(); // `amdgpu.fake=1`: the fake amdgpu UAPI node (QEMU testing)
    #[cfg(target_arch = "aarch64")] arch_aarch64::exception::SERROR_ERRREC.store(crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "serror.errrec=1")), core::sync::atomic::Ordering::Relaxed);
    // V3D probe (opt-in v3d.probe=1), bracketed by SError checkpoints: one before, so an
    // abort left by an earlier probe is not pinned on V3D, and the probe's own after
    // each hardware phase. Any SError is logged and survived (arch exception.rs).
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))] {
        if let Some(syn) = arch_aarch64::exception::serror_checkpoint() {
            drivers::pci::serial_debug(&alloc::format!("[SERROR] pending before the v3d probe syn=0x{:016x} (an earlier probe)\n", syn));
        }
        #[cfg(feature = "drv-v3d")]
        drivers::v3d::probe_boot(crate::boot_cmdline().unwrap_or(""), boot_info.hhdm_offset, arch_aarch64::exception::serror_checkpoint);
        // RNG, firmware RTC, PM watchdog, thermal, ARM clock: one line each (lane pimisc).
        drivers::rpi_misc::boot(crate::boot_cmdline().unwrap_or(""), boot_info.hhdm_offset);
        // Serial reset sequence on uart10 (lane piwdt): 5x Ctrl-] in 2 s or BREAK 'b'.
        if let Some(h) = drivers::rpi_misc::serial_reset_hook() {
            arch_aarch64::uart::RX_BYTE_HOOK.store(h as usize, core::sync::atomic::Ordering::Release);
        }
        // BCM2712 GPIO/pinctrl/l2-intc (one [gpio] line) and OTP serial + MACs (one [otp] line), lane pigio.
        drivers::bcm2712_gpio::boot(arch_aarch64::exception::serror_checkpoint);
        drivers::bcm2712_otp::boot();
    }
    // HDMI0/1 read-only probe (hdmi.probe=0 disables): no display-register writes,
    // SError checkpoint after each block read.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))] {
        if let Some(syn) = arch_aarch64::exception::serror_checkpoint() {
            drivers::pci::serial_debug(&alloc::format!("[SERROR] pending before the hdmi probe syn=0x{:016x} (an earlier probe)\n", syn));
        }
        drivers::hdmi_probe::probe_boot(crate::boot_cmdline().unwrap_or(""), boot_info.hhdm_offset, arch_aarch64::exception::serror_checkpoint);
        // BCM2712 HVS read-only probe, opt-in with hvs.probe=1 (no register writes).
        drivers::hvs_probe::probe_boot(crate::boot_cmdline().unwrap_or(""), arch_aarch64::exception::serror_checkpoint);
        // HEVC decoder phase-0 probe, opt-in with hevc.probe=1 (lane hevccore).
        #[cfg(feature = "drv-rpi-hevc")]
        drivers::rpi_hevc::probe_boot(crate::boot_cmdline().unwrap_or(""), boot_info.hhdm_offset, arch_aarch64::exception::serror_checkpoint);
    }
    // dma40 engine self-test (64 KiB mem-to-mem copy, one [dma40] line), checkpointed like v3d.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))] {
        if let Some(syn) = arch_aarch64::exception::serror_checkpoint() {
            drivers::pci::serial_debug(&alloc::format!("[SERROR] pending before the dma40 selftest syn=0x{:016x} (an earlier probe)\n", syn));
        }
        drivers::bcm2712_dma40::boot(crate::boot_cmdline().unwrap_or(""), arch_aarch64::exception::serror_checkpoint);
    }
    // HDMI audio binds late: PipeWire's first init ran before the HDMI probe, so retry once now.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))] {
        drivers::hdmi_audio::set_serror_check(arch_aarch64::exception::serror_checkpoint);
        drivers::hdmi_plat::announce();
        if !pipewire_server::is_initialized() {
            if let Ok(p) = pipewire_server::init(crate::boot_cmdline().unwrap_or("")) {
                serial_print_str("[INIT] PipeWire server port (HDMI audio): ");
                crate::print_number(p);
                serial_print_str("\n");
                crate::syscall::set_audio_server_port(p);
            }
        }
    }
     #[cfg(all(target_arch = "aarch64", feature = "rpi5"))] { #[cfg(feature = "drv-brcmf")] drivers::brcmf_boot::start(crate::boot_cmdline().unwrap_or("")); drivers::bt::boot::start(crate::boot_cmdline().unwrap_or(""), arch_aarch64::exception::serror_checkpoint, |port| vfs_server::register_device_notify_open("/dev/hci0", port, 0, vfs_server::HCI_MAJOR, vfs_server::HCI_MINOR)); } // Pi 5 V3D power-up + ident (one [v3d] line); CYW43455 firmware bring-up on a kthread ([brcmf] lines)
    // Persist the console log on the boot disk's log partition, if it has one.
    crate::klog::init(); crate::iostat::init(); crate::hungtask::init(); crate::hb::init(); // + the 5 s [usbms]/[fslock] summary task
    #[cfg(all(feature = "nvidia", target_arch = "x86_64"))] nvidia_rm::init(&nvidia_rm::BootEnv { cmdline: crate::boot_cmdline().unwrap_or(""), fb_phys: boot_info.framebuffer_base, fb_width: boot_info.framebuffer_width, fb_height: boot_info.framebuffer_height, fb_pitch: boot_info.framebuffer_pitch_bytes() as u32, log_flush: crate::klog::flush_now, rsdp_phys: boot_info.rsdp_addr }); // OpenRM; one line so the default kernel's panic line numbers (and bytes) stay unchanged
    // ── Network Stack ────────────────────────────────────────────────────────
    drivers::netdev::init(crate::boot_cmdline().unwrap_or(""));
    // Thermal/hwmon framework (lane thermcore): the seam is always on; the core is built in with CONFIG_THERMAL=y
    // (=m: modules/thermal), thermal_sim only with CONFIG_THERMAL_SIM=y (=m: thermal.sim=1 announces it below).
    crate::thermal_glue::init();
    #[cfg(feature = "drv-thermal")] { let r = drivers::thermal_core::init(); if r != 0 { serial_print_str("[thermal] built-in core failed\n"); } }
    #[cfg(feature = "drv-thermal-sim")] { let _ = drivers::thermal::sim::init(); }
    // This runs BEFORE every autoload route (platform announcements, PCI aliases, modules.load): a sensor module loaded earlier
    // would find no core (-ENODEV). With the core =m the sensor modules pull it in through their softdep instead.
    // `plat.scan=0` (bisect knob): no DT compatible walk and no OF autoload hook.
    if crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "plat.scan=0")) {
        crate::serial_print_str("[plat] DT scan skipped (plat.scan=0)\n");
    } else {
    drivers::platform::set_autoload(crate::kmod::autoload::of_hook);
    // RPI_HEVC=m: no DT node; announce the board compatible so the alias autoloads rpi_hevc.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "mod-rpi-hevc", not(feature = "drv-rpi-hevc")))] { let d = drivers::platform::announce_board("leandros,rpi5-hevc-dec"); crate::serial_print_str(if d { "[plat] announced leandros,rpi5-hevc-dec (dt)\n" } else { "[plat] announced leandros,rpi5-hevc-dec (board)\n" }); }
    // BRCMF=m: the sdio2 `wifi@1` child is not announced by scan_dt; announce it so the alias autoloads brcmf.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5", not(feature = "drv-brcmf")))] { let d = drivers::platform::announce_board("brcm,bcm4329-fmac"); crate::serial_print_str(if d { "[plat] announced brcm,bcm4329-fmac (dt)\n" } else { "[plat] announced brcm,bcm4329-fmac (board)\n" }); }
    // V3D=m: the node is disabled in the DT and a kexec FDT is synthetic; announce the board compatible so the alias autoloads v3d.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "mod-v3d"))] { let d = drivers::platform::announce_board("brcm,2712-v3d"); crate::serial_print_str(if d { "[plat] announced brcm,2712-v3d (dt)\n" } else { "[plat] announced brcm,2712-v3d (board)\n" }); }
    // THERMAL_SIM=m: `thermal.sim=1` announces the test provider so the alias autoloads thermal_sim (and its softdep, the core).
    #[cfg(all(feature = "mod-thermal-sim", not(feature = "drv-thermal-sim")))]
    if crate::boot_cmdline().map_or(false, |c| c.split_ascii_whitespace().any(|t| t == "thermal.sim=1")) { let _ = drivers::platform::announce_board("leandros,thermal-sim"); }
    // BCM2711_THERMAL=m: the AVS monitor is a syscon child the DT walker does not announce; announce the compatible so the alias autoloads bcm2711_thermal.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "mod-bcm2711-thermal"))] { let d = drivers::platform::announce_board("brcm,bcm2711-thermal"); crate::serial_print_str(if d { "[plat] announced brcm,bcm2711-thermal\n" } else { "[plat] announced brcm,bcm2711-thermal (no consumer)\n" }); }
    // SENSORS_CORETEMP=m: announce the x86 DTS platform device (Intel with CPUID.06H:EAX[0]/[6]) so the alias autoloads coretemp.
    #[cfg(all(target_arch = "x86_64", feature = "mod-sensors-coretemp"))] { if coretemp_supported() { drivers::platform::announce_board("leandros,x86-coretemp"); crate::serial_print_str("[plat] announced leandros,x86-coretemp\n"); } }
    { let n = drivers::platform::scan_dt(); let (t, u) = drivers::platform::counts(); crate::serial_print_str(&alloc::format!("[plat] DT compatibles {} announced {} unclaimed {}\n", n, t, u)); }
    }
    crate::kmod::autoload::boot(); // modules.load= / kmod=0
    net_server::init();
    sched::spawn(net_server::net_daemon, 0).map(|p| sched::set_comm(p, b"netd"));
    // Mounts in use are detached by umount2 and by the end of a mount namespace; without it the latter's would stay for good.
    crate::fsdetach::start_reaper();
    crate::netwatch::init();
    crate::tryboot::init();
    crate::softdog::init();
    #[cfg(target_arch = "x86_64")] crate::lappower::init(boot_info.rsdp_addr, boot_info.hhdm_offset, crate::boot_cmdline().unwrap_or("")); // ACPI power poll + /sys/class/{power_supply,backlight} + lid/power-button evdev
    // BCM2711_THERMAL=y: the Pi 5 AVS zone goes on the core only now (rpi_misc::boot ran before the core existed).
    #[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "drv-bcm2711-thermal"))] drivers::rpi_misc::thermal_publish();
    // ACPI_THERMAL: =y registers one acpitz zone per ThermalZone now; =m announces `leandros,acpi-thermal` so the alias autoloads acpi_thermal.
    #[cfg(all(target_arch = "x86_64", feature = "drv-acpi-thermal"))] { let r = crate::thermal_acpi::init(); crate::serial_print_str(&alloc::format!("[thermal] acpitz init {}\n", r)); }
    #[cfg(all(target_arch = "x86_64", feature = "mod-acpi-thermal"))] if crate::thermal_acpi::has_zone() { let d = drivers::platform::announce_board("leandros,acpi-thermal"); crate::serial_print_str(if d { "[plat] announced leandros,acpi-thermal (in dtb)\n" } else { "[plat] announced leandros,acpi-thermal\n" }); }
    // INTEL_RAPL: =y registers the RAPL domains the CPU has; =m announces `leandros,intel-rapl` so the alias autoloads intel_rapl.
    #[cfg(all(target_arch = "x86_64", feature = "drv-intel-rapl"))] { let r = crate::powercap_rapl::init(); serial_print_str(&alloc::format!("[powercap] intel-rapl init {}\n", r)); }
    #[cfg(all(target_arch = "x86_64", feature = "mod-intel-rapl"))] if crate::powercap_rapl::wanted() { let d = drivers::platform::announce_board("leandros,intel-rapl"); serial_print_str(if d { "[plat] announced leandros,intel-rapl\n" } else { "[plat] announced leandros,intel-rapl (no consumer)\n" }); }
    // Built-in hardware sensor providers (=y) register AFTER the core: each answers -19 where its device is absent.
    #[cfg(all(target_arch = "x86_64", feature = "drv-sensors-k10temp"))]
    { let _ = drivers::hwmon::k10temp::init(); }
    #[cfg(all(target_arch = "x86_64", feature = "drv-sensors-coretemp"))] { let r = drivers::hwmon::coretemp::init(); if r != 0 { crate::serial_print_str(&alloc::format!("[coretemp] not registered ({})\n", r)); } }
    #[cfg(all(target_arch = "x86_64", feature = "drv-intel-pch-thermal"))] { let r = drivers::thermal::pch::init(); if r != 0 && r != -19 { crate::serial_print_str(&alloc::format!("[intel_pch_thermal] not registered ({})\n", r)); } }
    crate::pm::init(); // /sys/power, /sys/class/rtc, pm.s3 knobs (inert by default); replaces lappower's ops table with a delegating one
    net_server::netctl::init(crate::boot_cmdline().unwrap_or("")); // /dev/netctl
    net_server::tundev::init(); // /dev/net/tun
    crate::kmsg::init(); // /dev/kmsg, /proc/kmsg
    // Block devices are initialized, but f2fs disk mounting is deferred to userspace init.

    // ── Userspace Init ───────────────────────────────────────────────────────
    // We attempt to load the 'init' server from the initrd.
    serial_print_str("[INIT] Loading userspace init ELF binary from initrd\n");
    
    let mut actual_initrd_base = boot_info.initrd_base as usize;
    let mut actual_initrd_size = boot_info.initrd_size as usize;

    if actual_initrd_base == 0 {
        serial_print_str("[INIT] No initrd in boot info, trying memory scan...\n");
        if let Some((base, size)) = scan_memory_for_initrd() {
            actual_initrd_base = base;
            actual_initrd_size = size;

            // Persist the scanned location back into the global BootInfo so
            // later consumers — notably sys_execve, which reads it through
            // BOOT_INFO_PTR — can also find the initrd (e.g. for /bin/shell).
            let bi_ptr = crate::BOOT_INFO_PTR.load(core::sync::atomic::Ordering::SeqCst);
            if bi_ptr != 0 {
                unsafe {
                    let bi = &mut *(bi_ptr as *mut boot::BootInfo);
                    bi.initrd_base = base as u64;
                    bi.initrd_size = size as u64;
                }
            }
        }
    }

    if actual_initrd_base != 0 {
        serial_print_str("[INIT] Found initrd at physical ");
        serial_print_hex(actual_initrd_base);
        serial_print_str(" size ");
        serial_print_hex(actual_initrd_size);
        serial_print_str("\n");

        // Create a temporary BootInfo for extraction
        let tmp_info = boot::BootInfo {
            memory_map:          boot_info.memory_map,
            memory_map_len:      boot_info.memory_map_len,
            framebuffer_base:    boot_info.framebuffer_base,
            framebuffer_width:   boot_info.framebuffer_width,
            framebuffer_height:  boot_info.framebuffer_height,
            framebuffer_pitch:   boot_info.framebuffer_pitch,
            framebuffer_size:    boot_info.framebuffer_size,
            rsdp_addr:           boot_info.rsdp_addr,
            uart_base:           boot_info.uart_base,
            pci_ecam_base:       boot_info.pci_ecam_base,
            // Use the values resolved above (which may come from the memory
            // scan), not the raw boot_info fields — on direct boot the latter
            // are zero and the CPIO parser would see no initrd.
            initrd_base:         actual_initrd_base as u64,
            initrd_size:         actual_initrd_size as u64,
            hhdm_offset:         boot_info.hhdm_offset,
            cmdline_ptr:         boot_info.cmdline_ptr,
            cmdline_len:         boot_info.cmdline_len,
            efi_system_table:    boot_info.efi_system_table,
        };


        if let Some(init_elf) = extract_binary_from_initrd("bin/init", &tmp_info) {
            serial_print_str("[INIT] Successfully extracted init binary from initrd\n");
            
            // Register initrd with VFS so it can find files later (like doom1.wad)
            vfs_server::set_initrd(actual_initrd_base, actual_initrd_size);

            // Debug framebuffer and HHDM before registering with VFS
            serial_print_str("[INIT] Framebuffer debug info:\n");
            serial_print_str("[INIT]   Physical base: ");
            crate::serial_print_hex(boot_info.framebuffer_base as usize);
            serial_print_str("\n[INIT]   Resolution: ");
            crate::print_number(boot_info.framebuffer_width);
            serial_print_str("x");
            crate::print_number(boot_info.framebuffer_height);
            serial_print_str("\n[INIT]   Pitch: ");
            crate::print_number(boot_info.framebuffer_pitch);

            // Test virtual address conversion
            let fb_virt = mm::phys_to_virt(boot_info.framebuffer_base as usize);
            serial_print_str("\n[INIT]   Virtual address: ");
            crate::serial_print_hex(fb_virt);

            // Check if virtual address is in valid kernel space
            if fb_virt >= 0xFFFF_0000_0000_0000 {
                serial_print_str("\n[INIT]   Virtual address is in kernel space - OK\n");
            } else {
                serial_print_str("\n[INIT]   WARNING: Virtual address is NOT in kernel space!\n");
            }

            // Registering framebuffer with VFS is now centralized in main.rs
            // to ensure correct pitch heuristics are applied.

            // Debug: Log framebuffer console resolution
            serial_print_str("[INIT] Framebuffer console resolution: ");
            crate::print_number(boot_info.framebuffer_width);
            serial_print_str("x");
            crate::print_number(boot_info.framebuffer_height);
            serial_print_str(" pitch=");
            crate::print_number(boot_info.framebuffer_pitch);
            serial_print_str("\n");

            // Load and spawn the ELF
            let pid = load_and_spawn_elf(init_elf);
            serial_print_str("[INIT] Userspace init spawned with PID: ");
            crate::print_number(pid);
            serial_print_str("\n");
        } else {
            serial_print_str("[INIT] Error: Could not find bin/init in initrd\n");
            
            // Fallback: try "init" (no bin prefix)
             if let Some(init_elf) = extract_binary_from_initrd("init", &tmp_info) {
                serial_print_str("[INIT] Successfully extracted 'init' (fallback) from initrd\n");
                let pid = load_and_spawn_elf(init_elf);
                serial_print_str("[INIT] Userspace init spawned with PID: ");
                crate::print_number(pid);
                serial_print_str("\n");
             }
        }
    } else {
        serial_print_str("[INIT] Error: No initrd found!\n");
    }

    // Deferred-work worker and the request_firmware backend (lane kfacil),
    // then the boot self-tests if `ktest=` is on the command line.
    if !sched::workqueue::init_system() {
        serial_print_str("[INIT] could not start the system workqueue\n");
    }
    crate::firmware::init();
    sched::register_dump_hook(sched::workqueue::dump);
    crate::ktest::maybe_start();
    drivers::gpu_hooks::run_late_start(); // GPU driver threads ([nvrm]), after init took its pid; one line, see above
    serial_print_str("[INIT] Starting scheduler loop...\n");
    crate::early_stack_report();
    crate::console_staging_enable();
    sched::run();
}

/// Walk a CPIO (newc) archive at `base_virt` and return its total length up to
/// and including the `TRAILER!!!` sentinel. Returns 0 if there is no valid CPIO
/// archive at that address. `base_virt` must be a directly-readable address
/// (identity- or HHDM-mapped).
pub fn cpio_image_size(base_virt: usize) -> usize {
    let p = base_virt as *const u8;
    let rd = |o: usize| unsafe { core::ptr::read_volatile(p.add(o)) };
    let parse_hex = |start: usize| -> usize {
        let mut v = 0usize;
        for i in 0..8 {
            let c = rd(start + i);
            let d = match c {
                b'0'..=b'9' => (c - b'0') as usize,
                b'a'..=b'f' => (c - b'a' + 10) as usize,
                b'A'..=b'F' => (c - b'A' + 10) as usize,
                _ => return v,
            };
            v = (v << 4) | d;
        }
        v
    };

    let mut offset = 0usize;
    loop {
        // Validate the newc magic "070701" at the current entry.
        for (i, b) in b"070701".iter().enumerate() {
            if rd(offset + i) != *b { return offset; }
        }
        let namesize = parse_hex(offset + 94);
        let filesize = parse_hex(offset + 54);
        let name_start = offset + 110;

        // The archive ends at the TRAILER!!! entry (which carries no data).
        let trailer = b"TRAILER!!!";
        if namesize >= trailer.len() + 1
            && trailer.iter().enumerate().all(|(i, b)| rd(name_start + i) == *b)
        {
            return (name_start + namesize + 3) & !3;
        }

        let file_start = (name_start + namesize + 3) & !3;
        offset = (file_start + filesize + 3) & !3;
        // Sanity bound: never walk past 1.5 GiB of archive.
        if offset > 0x6000_0000 { return offset; }
    }
}

/// Locate a file in the CPIO initrd and return its data.
pub fn extract_binary_from_initrd(name: &str, boot_info: &boot::BootInfo) -> Option<&'static [u8]> {
    let base = boot_info.initrd_base;
    let size = boot_info.initrd_size;

    if base == 0 || size == 0 { 
        serial_print_str("[CPIO] No initrd available\n");
        return None; 
    }

    let initrd_virt = mm::phys_to_virt(base as usize) as *const u8;
    let initrd_slice = unsafe { core::slice::from_raw_parts(initrd_virt, size as usize) };

    // Make sure the initrd is valid before trying to parse it
    if initrd_slice.len() < 110 {
        serial_print_str("[CPIO] Initrd too small to contain CPIO header\n");
        return None;
    }

    // Diagnostic
    if DBG_CPIO {
    serial_print_str("[CPIO] First 16 bytes of initrd: ");
    for i in 0..16 {
        if i < initrd_slice.len() {
            crate::serial_print_hex(initrd_slice[i] as usize);
            serial_print_str(" ");
        }
    }
    serial_print_str("\n");
    }

    // ── Simple CPIO (newc) parser ───────────────────────────────────────────
    let mut offset = 0;
    let target_name = name.trim_start_matches('/').trim_start_matches("./");
    if DBG_CPIO {
    serial_print_str("[CPIO] Looking for file: ");
    serial_print_str(target_name);
    serial_print_str("\n");
    }

    while offset + 110 <= initrd_slice.len() {
        // Check for valid CPIO header
        if initrd_slice[offset] != b'0' || initrd_slice[offset+1] != b'7' || 
           initrd_slice[offset+2] != b'0' || initrd_slice[offset+3] != b'7' || 
           initrd_slice[offset+4] != b'0' || initrd_slice[offset+5] != b'1' {
            // Check for GZIP magic 1f 8b
            if initrd_slice[offset] == 0x1f && initrd_slice[offset+1] == 0x8b {
                serial_print_str("[CPIO] Found GZIP initrd - extraction NOT SUPPORTED\n");
            } else if offset == 0 {
                serial_print_str("[CPIO] Invalid magic at offset 0: ");
                serial_print_str(unsafe { core::str::from_utf8_unchecked(&initrd_slice[offset..offset+6]) });
                serial_print_str("\n");
            }
            break;
        }

        let namesize = usize::from_str_radix(core::str::from_utf8(&initrd_slice[offset+94..offset+102]).unwrap_or("0"), 16).unwrap_or(0);
        let filesize = usize::from_str_radix(core::str::from_utf8(&initrd_slice[offset+54..offset+62]).unwrap_or("0"), 16).unwrap_or(0);

        if namesize == 0 { 
            serial_print_str("[CPIO] Zero namesize, breaking\n");
            break; 
        }

        let name_start = offset + 110;
        if name_start + namesize > initrd_slice.len() { 
            serial_print_str("[CPIO] Name start + namesize exceeds slice length\n");
            break; 
        }
        
        let file_name = core::str::from_utf8(&initrd_slice[name_start..name_start + namesize - 1]).unwrap_or("");
        let current_entry_name = file_name.trim_start_matches('/').trim_start_matches("./");
        
        // Debug: Print the file name being compared
        if DBG_CPIO {
        serial_print_str("[CPIO] Comparing with file: ");
        serial_print_str(current_entry_name);
        serial_print_str("\n");
        }
        
        // Align to 4 bytes
        let file_start = (name_start + namesize + 3) & !3;
        
        if current_entry_name == target_name {
            if file_start + filesize > initrd_slice.len() { 
                serial_print_str("[CPIO] File data out of bounds\n");
                return None; 
            }
            serial_print_str("[CPIO] Found file in initrd\n");
            return Some(unsafe { core::slice::from_raw_parts(initrd_virt.add(file_start), filesize) });
        }

        offset = (file_start + filesize + 3) & !3;
    }

    // Silent: a miss here is the normal case for every exec PATH probe once
    // the F2FS root is mounted (binaries live in the VFS, not the initrd).
    None
}

/// Helper to load an ELF binary and create a task for it.
fn load_and_spawn_elf(elf_data: &[u8]) -> u32 {
    let root = unsafe { arch_alloc_page_table_root() };
    let mut as_ = mm::vmm::AddressSpace::new(root);
    // The boot init binary is a static ET_EXEC (musl); bias 0 keeps the
    // historical literal-vaddr placement.
    let elf_info = elf::load(elf_data, &mut as_, 0).expect("failed to load ELF");
    let entry = elf_info.entry;
    
    // ── Map userspace stack ─────────────────────────────────────────────────
    // 1 MiB stack ending at 0x0000_1000_0000 (256MB)
    let stack_top = 0x1000_0000usize;
    let stack_size = 0x100000usize;
    let stack_base = stack_top - stack_size;
    let user_sp = stack_top - 64; // Well within mapping and 16-byte aligned
    
    // Demand-paged like an exec'd stack; only the top page is populated.
    let ok = as_.map_lazy(
        stack_base,
        stack_size,
        PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE,
        false,
    );
    if !ok { panic!("failed to map userspace stack"); }
    as_.set_main_stack(stack_top);
    let _ = as_.prefault_range(stack_top - 4096, 4096); // anonymous stack: never stops at a file page

    // ── Initialize userspace stack with zeros ───────────────────────────────
    let zero = [0u8; 64];
    if !as_.write_user_buf(user_sp, &zero) { panic!("failed to initialize user stack"); }

    let pid = sched::spawn_user_with_address_space(entry, user_sp, as_).expect("failed to spawn init");
    // The first (and only) boot-loaded ELF is init: the process every orphan
    // is reparented to.
    if sched::init_pid() == 0 { sched::set_init_pid(pid); }
    
    serial_print_str("[INIT] load_and_spawn_elf: entry=");
    serial_print_hex(entry);
    serial_print_str(" sp=");
    serial_print_hex(user_sp);
    serial_print_str("\n");

    pid
}

/// Scan a range of physical memory for a CPIO signature.
fn scan_memory_for_initrd() -> Option<(usize, usize)> {
    serial_print_str("[INIT-SCAN] Searching for initrd magic (070701)...\n");

    let start: usize;
    let end: usize;

    #[cfg(target_arch = "x86_64")]
    {
        start = 0x01000000;
        end   = 0x20000000;
    }

    #[cfg(target_arch = "aarch64")]
    {
        start = 0x40000000;
        end   = 0xC0000000; // Search full 2GB RAM (-m 2G); QEMU places the
                            // initrd high, above the low 1GB window.
    }

    serial_print_str("[INIT-SCAN] Searching from ");
    serial_print_hex(start);
    serial_print_str(" to ");
    serial_print_hex(end);
    serial_print_str("...\n");

    let mut ptr = start;
    while ptr + 6 < end {
        let v_ptr = mm::phys_to_virt(ptr) as *const u8;
        unsafe {
            if core::ptr::read_volatile(v_ptr) == b'0' &&
               core::ptr::read_volatile(v_ptr.add(1)) == b'7' &&
               core::ptr::read_volatile(v_ptr.add(2)) == b'0' &&
               core::ptr::read_volatile(v_ptr.add(3)) == b'7' &&
               core::ptr::read_volatile(v_ptr.add(4)) == b'0' &&
               core::ptr::read_volatile(v_ptr.add(5)) == b'1' {
                
                serial_print_str("[INIT-SCAN] Found CPIO magic at physical ");
                serial_print_hex(ptr);
                serial_print_str("\n");
                
                return Some((ptr, 0x2000000)); // Default to 32MB max
            }
        }
        ptr += 4096;
    }
    serial_print_str("[INIT-SCAN] No initrd signature found.\n");
    None
}


/// Intel with the digital thermal sensor (CPUID.06H:EAX[0]) or package sensor (EAX[6]): the `coretemp` autoload condition.
#[cfg(all(target_arch = "x86_64", feature = "mod-sensors-coretemp"))]
fn coretemp_supported() -> bool {
    use core::arch::x86_64::__cpuid_count;
    let (v, l6) = (__cpuid_count(0, 0), __cpuid_count(6, 0));
    v.ebx == 0x756e_6547 && v.edx == 0x4965_6e69 && v.ecx == 0x6c65_746e && v.eax >= 6 && l6.eax & ((1 << 0) | (1 << 6)) != 0
}
