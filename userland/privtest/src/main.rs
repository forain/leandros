//! privtest — privilege checks that must hold for an unprivileged process,
//! with the results Linux gives (credentials(7), kill(2), mount(2),
//! capabilities(7)).
//!
//!   privtest            as a normal user: the unprivileged cases only
//!   privtest            as root: root-only positives (set-user-ID and
//!                       set-group-ID execve, no_new_privs), then the unprivileged
//!                       cases in a child that drops to PRIVTEST_UID (default
//!                       1000), plus the cross-uid cases that need a root
//!                       process to aim at (a root "victim" in the caller's
//!                       session, root-owned files in sticky /tmp)
//!
//! Output: "<name>: PASS" / "<name>: FAIL ..." per case, "<name>: SKIP ..."
//! where the environment cannot express the case, and a final summary line
//! "privtest: PASS|FAIL (N failures)". Exit status = failures (capped).
//!
//! Shape as exectest: no_std against static musl (userland/muslrt).

#![no_std]
#![no_main]
#![feature(c_variadic)]
#![allow(static_mut_refs, clippy::missing_safety_doc)]

#[path = "../../muslrt/rt.rs"]
mod rt;
#[macro_use]
mod sys;
mod root;
mod rlimits;
mod hardening;
mod sticky;

use core::ffi::c_void;
use core::sync::atomic::Ordering;
use sys::*;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { _exit(134) }
}

/// Context shared by the unprivileged cases.
pub struct Ctx {
    pub victim: pid_t,      // root process in our session (root mode), else 0
    pub victim_pg: pid_t,   // root process leading its own pgrp (root mode), else 0
    pub rootfile: [u8; 64], // root-owned 0644 file in /tmp (root mode), else ""
    pub rootsecret: [u8; 64], // root-owned 0600 file in /tmp (root mode), else ""
    pub rootport: i64,      // LeandrOS queue port created by the root parent, else 0
    pub blkfd: i32,         // block device opened by root and inherited (root mode), else -1
}
impl Ctx {
    pub fn new() -> Ctx { Ctx { victim: 0, victim_pg: 0, rootfile: [0; 64], rootsecret: [0; 64], rootport: 0, blkfd: -1 } }
    pub fn has_rootfile(&self) -> bool { self.rootfile[0] != 0 }
}

/// A process owned by someone else: the root victim, else pid 1.
fn other_pid(c: &Ctx) -> pid_t { if c.victim != 0 { c.victim } else { 1 } }

unsafe fn user_kill_cases(c: &Ctx) {
    let o = other_pid(c);
    expect("kill_other_uid_probe_eperm", kill(o, 0) as i64, EPERM);
    expect("kill_other_uid_term_eperm", kill(o, SIGTERM) as i64, EPERM);
    expect("kill_nonexistent_esrch", kill(0x3ffffff0, 0) as i64, ESRCH);
    expect("tkill_other_uid_eperm", sc!(SYS_TKILL, o, SIGTERM), EPERM);
    expect("tgkill_other_uid_eperm", sc!(SYS_TGKILL, o, o, SIGTERM), EPERM);
    {
        let mut si = SigInfo::new();
        si.set(SIGUSR1, SI_QUEUE, getpid(), getuid());
        expect("rt_sigqueueinfo_other_uid_eperm", sc!(SYS_RT_SIGQUEUEINFO, o, SIGUSR1, &mut si as *mut SigInfo), EPERM);
    }
    if c.victim != 0 {
        // Linux (and init on LeandrOS) — init's own session differs from ours.
        expect("kill_sigcont_same_session_ok", kill(c.victim, SIGCONT) as i64, 0);
        let ok = kill(c.victim, 0) == -1 && errno() == EPERM;
        check("kill_sigcont_victim_survives", ok, "victim gone");
    } else { skip("kill_sigcont_same_session_ok", "needs root mode"); }
    if kill(1, 0) == -1 && errno() == ESRCH { skip("kill_sigcont_other_session_eperm", "no pid 1"); }
    else if getsid(1) == getsid(0) { skip("kill_sigcont_other_session_eperm", "pid 1 shares our session"); }
    else { expect("kill_sigcont_other_session_eperm", kill(1, SIGCONT) as i64, EPERM); }
    if c.victim_pg != 0 {
        expect("killpg_other_uid_eperm", kill(-c.victim_pg, SIGTERM) as i64, EPERM);
        expect("killpg_other_uid_probe_eperm", kill(-c.victim_pg, 0) as i64, EPERM);
    } else { skip("killpg_other_uid_eperm", "needs root mode"); }
    expect("killpg_nonexistent_esrch", kill(-0x3ffffff0, SIGTERM) as i64, ESRCH);

    // Same uid, own child: allowed, and the signal lands.
    let mut k = spawn_sleeper(false);
    expect("kill_own_child_ok", kill(k, SIGTERM) as i64, 0);
    check("kill_own_child_delivered", killed_by(k, SIGTERM), "child not killed by SIGTERM");
    k = spawn_sleeper(false);
    expect("tgkill_wrong_tgid_esrch", sc!(SYS_TGKILL, getpid(), k, 0), ESRCH);
    expect("tgkill_own_child_ok", sc!(SYS_TGKILL, k, k, SIGTERM), 0);
    check("tgkill_own_child_delivered", killed_by(k, SIGTERM), "child not killed");
    k = spawn_sleeper(false);
    {
        let mut si = SigInfo::new();
        si.set(SIGUSR1, SI_USER, 0, 0);
        expect("rt_sigqueueinfo_si_user_spoof_eperm", sc!(SYS_RT_SIGQUEUEINFO, k, SIGUSR1, &mut si as *mut SigInfo), EPERM);
        si.set(SIGUSR1, SI_QUEUE, 0, 0);
        expect("rt_sigqueueinfo_own_child_ok", sc!(SYS_RT_SIGQUEUEINFO, k, SIGUSR1, &mut si as *mut SigInfo), 0);
        check("rt_sigqueueinfo_delivered", killed_by(k, SIGUSR1), "child not killed by SIGUSR1");
    }
}

unsafe fn user_mount_cases() {
    let z = core::ptr::null();
    expect("mount_tmpfs_eperm", mount(b"none\0".as_ptr(), b"/tmp\0".as_ptr(), b"tmpfs\0".as_ptr(), 0, z) as i64, EPERM);
    expect("mount_remount_eperm", mount(core::ptr::null(), b"/\0".as_ptr(), core::ptr::null(), MS_REMOUNT | MS_RDONLY, z) as i64, EPERM);
    expect("umount2_eperm", umount2(b"/tmp\0".as_ptr(), 0) as i64, EPERM);
    expect("umount2_root_eperm", umount2(b"/\0".as_ptr(), MNT_DETACH) as i64, EPERM);
    expect("pivot_root_eperm", sc!(SYS_PIVOT_ROOT, b"/tmp\0".as_ptr(), b"/tmp\0".as_ptr()), EPERM);
    expect("chroot_eperm", chroot(b"/\0".as_ptr()) as i64, EPERM);
}

unsafe fn user_cred_cases() {
    let uu = getuid(); let gg = getgid();
    let m1 = u32::MAX;
    expect("setuid_0_eperm", setuid(0) as i64, EPERM);
    expect("setgid_0_eperm", setgid(0) as i64, EPERM);
    expect("seteuid_0_eperm", seteuid(0) as i64, EPERM);
    expect("setresuid_e0_eperm", setresuid(m1, 0, m1) as i64, EPERM);
    expect("setresuid_s0_eperm", setresuid(m1, m1, 0) as i64, EPERM);
    expect("setresgid_r0_eperm", setresgid(0, m1, m1) as i64, EPERM);
    expect("setreuid_e0_eperm", sc!(SYS_SETREUID, -1, 0), EPERM);
    expect("setreuid_r0_eperm", sc!(SYS_SETREUID, 0, -1), EPERM);
    expect("setregid_e0_eperm", sc!(SYS_SETREGID, -1, 0), EPERM);
    expect("setreuid_self_ok", sc!(SYS_SETREUID, uu, uu), 0);
    expect("setregid_self_ok", sc!(SYS_SETREGID, gg, gg), 0);
    expect("setuid_self_ok", setuid(uu) as i64, 0);
    let zero = 0u32;
    expect("setgroups_eperm", setgroups(1, &zero) as i64, EPERM);
    expect("setgroups_empty_eperm", setgroups(0, core::ptr::null()) as i64, EPERM);
    let (mut r, mut e, mut s) = (0u32, 0u32, 0u32);
    getresuid(&mut r, &mut e, &mut s);
    check("creds_unchanged", r == uu && e == uu && s == uu, "uid changed");
}

unsafe fn user_file_cases(c: &Ctx) {
    let pid = getpid();
    let f = bf!(64, "/tmp/privtest.{}.own", pid);
    unlink(f.p());
    let fd = open(f.p(), O_CREAT | O_WRONLY | O_EXCL, 0o644u32);
    if fd < 0 { skip("chown_*", "cannot create own file"); }
    else {
        close(fd);
        expect("chown_own_to_root_eperm", chown(f.p(), 0, u32::MAX) as i64, EPERM);
        expect("chgrp_own_to_foreign_group_eperm", chown(f.p(), u32::MAX, 0) as i64, EPERM);
        expect("chgrp_own_to_own_group_ok", chown(f.p(), u32::MAX, getgid()) as i64, 0);
        expect("chmod_own_ok", chmod(f.p(), 0o600) as i64, 0);
        unlink(f.p());
    }
    expect("chmod_root_dir_eperm", chmod(b"/tmp\0".as_ptr(), 0o1777) as i64, EPERM);
    expect("chown_root_dir_eperm", chown(b"/tmp\0".as_ptr(), getuid(), u32::MAX) as i64, EPERM);
    expect("mknod_chr_eperm", mknod(b"/tmp/privtest.chr\0".as_ptr(), S_IFCHR | 0o600, (1 << 8) | 3) as i64, EPERM);
    expect("mknod_blk_eperm", mknod(b"/tmp/privtest.blk\0".as_ptr(), S_IFBLK | 0o600, 7 << 8) as i64, EPERM);
    let ff = bf!(64, "/tmp/privtest.{}.fifo", pid);
    unlink(ff.p());
    expect("mknod_fifo_ok", mknod(ff.p(), S_IFIFO | 0o600, 0) as i64, 0);
    unlink(ff.p());

    if c.has_rootfile() {
        let d = bf!(80, "/tmp/privtest.{}.moved", pid);
        let l = bf!(80, "/tmp/privtest.{}.lnk", pid);
        let rf = c.rootfile.as_ptr();
        let rs = c.rootsecret.as_ptr();
        expect("sticky_unlink_other_eperm", unlink(rf) as i64, EPERM);
        expect("sticky_rename_other_eperm", rename(rf, d.p()) as i64, EPERM);
        expect("open_other_0644_wronly_eacces", open(rf, O_WRONLY) as i64, EACCES);
        expect("chmod_other_file_eperm", chmod(rf, 0o666) as i64, EPERM);
        expect("chown_other_file_eperm", chown(rf, getuid(), u32::MAX) as i64, EPERM);
        let tv = [1i64, 0];
        let tvs = [tv, tv];
        expect("utimes_other_file_eperm", utimes(rf, tvs.as_ptr()) as i64, EPERM);
        expect("open_other_0600_eacces", open(rs, O_RDONLY) as i64, EACCES);
        // fs.protected_hardlinks: a file we neither own nor can read+write.
        expect("link_other_0600_eperm", link(rs, l.p()) as i64, EPERM);
        unlink(l.p()); unlink(d.p());
    } else { skip("sticky_*", "needs root mode"); }
}

#[repr(C)]
pub struct CapHdr { pub version: u32, pub pid: i32 }
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CapData { pub eff: u32, pub perm: u32, pub inh: u32 }

unsafe fn user_misc_cases() {
    let mut tv = [0i64; 2];
    gettimeofday(&mut tv, core::ptr::null_mut());
    expect("settimeofday_eperm", settimeofday(&tv, core::ptr::null()) as i64, EPERM);
    let mut ts = Timespec { sec: 0, nsec: 0 };
    clock_gettime(0, &mut ts);
    expect("clock_settime_eperm", clock_settime(0, &ts) as i64, EPERM);
    let mut un = [0u8; 400];
    uname(un.as_mut_ptr());
    let nn = un.as_ptr().add(65);
    expect("sethostname_eperm", sethostname(nn, cstr_len(nn)) as i64, EPERM);
    expect("setdomainname_eperm", setdomainname(b"x\0".as_ptr(), 1) as i64, EPERM);
    expect("reboot_cad_on_eperm", sc!(SYS_REBOOT, 0xfee1deadu32, 672274793, 0x89ABCDEFu32, 0), EPERM);
    #[cfg(target_arch = "x86_64")]
    {
        expect("iopl_eperm", sc!(SYS_IOPL, 3), EPERM);
        expect("ioperm_eperm", sc!(SYS_IOPERM, 0x80, 1, 1), EPERM);
    }
    expect("kexec_load_eperm", sc!(SYS_KEXEC_LOAD, 0, 0, 0, 0), EPERM);
    expect("swapon_eperm", sc!(SYS_SWAPON, b"/tmp/nonexistent-swap\0".as_ptr(), 0), EPERM);
    expect("swapoff_eperm", sc!(SYS_SWAPOFF, b"/tmp/nonexistent-swap\0".as_ptr()), EPERM);
    expect("init_module_eperm", sc!(SYS_INIT_MODULE, 0, 0, b"\0".as_ptr()), EPERM);
    expect("finit_module_eperm", sc!(SYS_FINIT_MODULE, -1, b"\0".as_ptr(), 0), EPERM);
    expect("delete_module_eperm", sc!(SYS_DELETE_MODULE, b"nonexistent\0".as_ptr(), 0), EPERM);
    expect("acct_eperm", sc!(SYS_ACCT, 0), EPERM);
    expect("vhangup_eperm", sc!(SYS_VHANGUP), EPERM);

    // capabilities(7): an unprivileged process holds none and cannot raise any.
    let mut hdr = CapHdr { version: 0x20080522, pid: 0 };
    let mut data = [CapData { eff: !0, perm: !0, inh: !0 }; 2];
    let r = sc!(SYS_CAPGET, &mut hdr as *mut CapHdr, data.as_mut_ptr());
    check("capget_user_no_caps", r == 0 && data[0].eff == 0 && data[0].perm == 0 && data[1].eff == 0,
          "non-zero effective/permitted set");
    hdr.version = 0x20080522; hdr.pid = 0;
    data = [CapData { eff: 0, perm: 0, inh: 0 }; 2];
    data[0].eff = 1 << 5; data[0].perm = 1 << 5; // CAP_KILL
    expect("capset_raise_eperm", sc!(SYS_CAPSET, &mut hdr as *mut CapHdr, data.as_mut_ptr()), EPERM);
    hdr.version = 0x20080522; hdr.pid = 0;
    data = [CapData { eff: 0, perm: 0, inh: 0 }; 2];
    expect("capset_empty_ok", sc!(SYS_CAPSET, &mut hdr as *mut CapHdr, data.as_mut_ptr()), 0);
}

unsafe fn user_sched_cases(c: &Ctx) {
    let o = other_pid(c);
    // Pin RLIMIT_NICE / RLIMIT_RTPRIO to 0 (lowering is always allowed) so the
    // host's pam_limits grants (e.g. an audio "realtime" group) don't apply.
    let z = Rlimit { cur: 0, max: 0 };
    expect("setrlimit_nice_lower_ok", setrlimit(RLIMIT_NICE, &z) as i64, 0);
    expect("setrlimit_rtprio_lower_ok", setrlimit(RLIMIT_RTPRIO, &z) as i64, 0);
    set_errno(0);
    let cur = getpriority(PRIO_PROCESS, 0);
    let up = if cur + 5 > 19 { 19 } else { cur + 5 };
    expect("setpriority_raise_nice_ok", setpriority(PRIO_PROCESS, 0, up) as i64, 0);
    expect("setpriority_lower_nice_eacces", setpriority(PRIO_PROCESS, 0, up - 1) as i64, EACCES);
    expect("setpriority_other_uid_eperm", setpriority(PRIO_PROCESS, o as u32, 19) as i64, EPERM);
    // Raw syscalls: musl's sched_setscheduler() is a deliberate ENOSYS stub.
    let mut sp = [1i32, 0];
    expect("sched_setscheduler_fifo_eperm", sc!(SYS_SCHED_SETSCHEDULER, 0, SCHED_FIFO, sp.as_mut_ptr()), EPERM);
    expect("sched_setscheduler_rr_eperm", sc!(SYS_SCHED_SETSCHEDULER, 0, SCHED_RR, sp.as_mut_ptr()), EPERM);
    sp[0] = 0;
    expect("sched_setscheduler_other_self_ok", sc!(SYS_SCHED_SETSCHEDULER, 0, SCHED_OTHER, sp.as_mut_ptr()), 0);
    expect("sched_setscheduler_other_uid_eperm", sc!(SYS_SCHED_SETSCHEDULER, o, SCHED_OTHER, sp.as_mut_ptr()), EPERM);
    expect("sched_setscheduler_bad_policy_einval", sc!(SYS_SCHED_SETSCHEDULER, 0, 77, sp.as_mut_ptr()), EINVAL);

    let mut rl = Rlimit { cur: 0, max: 0 };
    getrlimit(RLIMIT_NOFILE, &mut rl);
    let v = if rl.cur == RLIM_INFINITY { 4096 } else { rl.cur };
    let lo = Rlimit { cur: v, max: v };
    expect("setrlimit_lower_hard_ok", setrlimit(RLIMIT_NOFILE, &lo) as i64, 0);
    let hi = Rlimit { cur: v, max: v + 1 };
    expect("setrlimit_raise_hard_eperm", setrlimit(RLIMIT_NOFILE, &hi) as i64, EPERM);
    let inv = Rlimit { cur: v, max: v - 1 };
    expect("setrlimit_cur_gt_max_einval", setrlimit(RLIMIT_NOFILE, &inv) as i64, EINVAL);
    getrlimit(RLIMIT_NOFILE, &mut rl);
    check("getrlimit_reflects_lowered", rl.cur == v && rl.max == v, "limit not stored");
    let mut old = Rlimit { cur: 0, max: 0 };
    expect("prlimit_other_uid_eperm", prlimit(o, RLIMIT_NOFILE, core::ptr::null(), &mut old) as i64, EPERM);
}

unsafe fn user_pgid_cases(c: &Ctx) {
    expect("setpgid_not_child_esrch", setpgid(other_pid(c), other_pid(c)) as i64, ESRCH);
    expect("setpgid_foreign_session_group_eperm", setpgid(0, 1) as i64, EPERM);
    expect("setpgid_negative_einval", setpgid(0, -5) as i64, EINVAL);
    let mut k = spawn_sleeper(false);
    expect("setpgid_own_child_ok", setpgid(k, k) as i64, 0);
    reap(k);
    // A child that has become a session leader is in another session.
    let mut pfd = [0i32; 2];
    pipe(pfd.as_mut_ptr());
    k = fork();
    if k == 0 {
        setsid(); write(pfd[1], b"x".as_ptr() as *const c_void, 1);
        loop { pause(); }
    }
    let mut ch = 0u8;
    read(pfd[0], &mut ch as *mut u8 as *mut c_void, 1); close(pfd[0]); close(pfd[1]);
    expect("setpgid_child_other_session_eperm", setpgid(k, getpgrp()) as i64, EPERM);
    reap(k);
}

// ── the audio device (LeandrOS only; SKIP elsewhere) ───────────────────────
// /dev/pipewire is root:audio 0660 and single-writer (servers/pipewire). The
// legacy players reach the same device through the audio server's IPC port
// (auxv 258, SET_PARAMS = tag 0x100), which must apply the same checks.

/// access(2) of files that the kernel makes up goes by their owner and mode, as an open of them does.
unsafe fn user_access_cases() {
    for (name, p) in [("access_w_sysctl_eacces", &b"/proc/sys/kernel/pid_max\0"[..]), ("access_w_net_sysctl_eacces", b"/proc/sys/net/ipv4/ip_forward\0"),
                      ("access_w_proc_dir_eacces", b"/proc\0"), ("access_w_meminfo_eacces", b"/proc/meminfo\0"), ("access_w_devpts_eacces", b"/dev/pts\0")] {
        expect(name, access(p.as_ptr(), W_OK) as i64, EACCES);
    }
    expect("access_r_kmsg_eacces", access(b"/proc/kmsg\0".as_ptr(), R_OK) as i64, EACCES);
    for (name, p) in [("access_r_sysctl_ok", &b"/proc/sys/kernel/pid_max\0"[..]), ("access_r_meminfo_ok", b"/proc/meminfo\0")] {
        expect(name, access(p.as_ptr(), R_OK) as i64, 0);
    }
    expect("access_rx_proc_dir_ok", access(b"/proc\0".as_ptr(), R_OK | X_OK) as i64, 0);
    expect("access_rwx_tmp_ok", access(b"/tmp\0".as_ptr(), R_OK | W_OK | X_OK) as i64, 0);
    let cg = b"/sys/fs/cgroup/cgroup.procs\0";
    if access(cg.as_ptr(), F_OK) == 0 {
        expect("access_w_cgroup_procs_eacces", access(cg.as_ptr(), W_OK) as i64, EACCES);
        expect("access_r_cgroup_procs_ok", access(cg.as_ptr(), R_OK) as i64, 0);
    } else { skip("access_*_cgroup_procs", "no cgroup2 there"); }
    let m = open(b"/dev/ptmx\0".as_ptr(), O_RDWR | O_NOCTTY);
    let mut n = 0u32;
    if m >= 0 && sc!(SYS_IOCTL, m, 0x80045430u32 /* TIOCGPTN */, &mut n as *mut u32) == 0 {
        let s = bf!(32, "/dev/pts/{}", n);
        expect("access_rw_own_pts_ok", access(s.p(), R_OK | W_OK) as i64, 0);
        expect("access_x_own_pts_eacces", access(s.p(), X_OK) as i64, EACCES);
    } else { skip("access_*_own_pts", "no pty"); }
    if m >= 0 { close(m); }
}
/// The same as root; and an open virtual console has the owner and mode of its node.
unsafe fn root_access_cases() {
    expect("root_access_w_sysctl_ok", access(b"/proc/sys/kernel/pid_max\0".as_ptr(), W_OK) as i64, 0);
    expect("root_access_w_fixed_sysctl_eacces", access(b"/proc/sys/kernel/random/boot_id\0".as_ptr(), W_OK) as i64, EACCES);
    expect("root_access_x_sysctl_eacces", access(b"/proc/sys/kernel/pid_max\0".as_ptr(), X_OK) as i64, EACCES);
    expect("root_access_w_meminfo_ok", access(b"/proc/meminfo\0".as_ptr(), W_OK) as i64, 0);
    let p = b"/dev/tty3\0".as_ptr();
    let (mut old, mut a, mut b) = (Stat::new(), Stat::new(), Stat::new());
    let fd = open(p, O_RDWR | O_NOCTTY | O_NONBLOCK);
    if fd < 0 || stat(p, &mut old) != 0 { skip("fstat_vt_is_its_node", "no /dev/tty3"); if fd >= 0 { close(fd); } return; }
    let ok = chown(p, u(), g()) == 0 && chmod(p, 0o600) == 0 && stat(p, &mut a) == 0 && fstat(fd, &mut b) == 0;
    chown(p, old.uid(), old.gid());
    chmod(p, old.mode() & 0o7777);
    close(fd);
    check("fstat_vt_is_its_node", ok && b.uid() == u() && b.mode() == 0o020600
          && (&a.0[..16], a.gid(), a.rdev()) == (&b.0[..16], b.gid(), b.rdev()) /* device and number come first */, "another owner, mode or number");
}

/// Partition table and buffer controls ask for CAP_SYS_ADMIN, whoever opened the descriptor.
unsafe fn user_blk_ioctl_cases(c: &Ctx) {
    if c.blkfd < 0 { skip("blk_ioctl_*", "no block device opened by root"); return; }
    expect("blkpg_eacces", sc!(SYS_IOCTL, c.blkfd, 0x1269, 0), EACCES);
    expect("blkrrpart_eacces", sc!(SYS_IOCTL, c.blkfd, 0x125F, 0), EACCES);
    expect("blkflsbuf_eacces", sc!(SYS_IOCTL, c.blkfd, 0x1261, 0), EACCES);
}

unsafe fn user_dev_net_cases() {
    let blk: [&[u8]; 3] = [b"/dev/vda\0", b"/dev/nvme0n1\0", b"/dev/sda\0"];
    let mut b: Option<&[u8]> = None;
    for n in blk.iter() { if access(n.as_ptr(), F_OK) == 0 { b = Some(n); break; } }
    if let Some(b) = b {
        expect("open_blockdev_rdonly_eacces", open(b.as_ptr(), O_RDONLY) as i64, EACCES);
        expect("open_blockdev_rdwr_eacces", open(b.as_ptr(), O_RDWR) as i64, EACCES);
    } else { skip("open_blockdev_*", "no block device node"); }
    if access(b"/dev/loop-control\0".as_ptr(), F_OK) == 0 {
        expect("open_loop_control_eacces", open(b"/dev/loop-control\0".as_ptr(), O_RDWR) as i64, EACCES);
    } else { skip("open_loop_control_eacces", "no /dev/loop-control"); }
    expect2("open_dev_mem_denied", open(b"/dev/mem\0".as_ptr(), O_RDONLY) as i64, EACCES, ENOENT);
    // Group-gated devices (root:input / root:video 0660): only meaningful for a
    // caller in neither group — the root-mode child, which drops every
    // supplementary group.
    let nogroups = getgroups(0, core::ptr::null_mut()) == 0 && getegid() != 0;
    if nogroups {
        let gated: [&[u8]; 3] = [b"/dev/input/event0\0", b"/dev/dri/card0\0", b"/dev/fb0\0"];
        let names = ["open_evdev_no_group_eacces", "open_drm_card_no_group_eacces", "open_fb0_no_group_eacces"];
        for i in 0..3 {
            if access(gated[i].as_ptr(), F_OK) == 0 { expect(names[i], open(gated[i].as_ptr(), O_RDWR) as i64, EACCES); }
            else { skip(names[i], "no such node"); }
        }
    } else { skip("open_evdev_no_group_eacces", "caller has supplementary groups"); }
    // Not in `audio`: neither the node nor the IPC port may be used.
    if access(AUDIO_NODE.as_ptr(), F_OK) != 0 { skip("audio_*_no_group_eacces", "no /dev/pipewire"); }
    else if nogroups {
        expect("audio_open_wronly_no_group_eacces", open(AUDIO_NODE.as_ptr(), O_WRONLY) as i64, EACCES);
        let r = audio_ipc_set_params();
        if r == -2 { skip("audio_ipc_no_group_eacces", "no audio port in auxv"); }
        else { expect("audio_ipc_no_group_eacces", r, EACCES); }
    } else { skip("audio_*_no_group_eacces", "caller has supplementary groups"); }

    let mut s = socket(AF_INET, SOCK_STREAM, 0);
    let mut a = SockaddrIn { family: AF_INET as u16, port: 80u16.to_be(), addr: 0x7f000001u32.to_be(), zero: [0; 8] };
    let al = core::mem::size_of::<SockaddrIn>() as u32;
    expect("bind_tcp_port80_eacces", bind(s, &a, al) as i64, EACCES);
    a.port = 0;
    expect("bind_tcp_port0_ok", bind(s, &a, al) as i64, 0);
    close(s);
    s = socket(AF_INET, SOCK_DGRAM, 0);
    a.port = 53u16.to_be();
    expect("bind_udp_port53_eacces", bind(s, &a, al) as i64, EACCES);
    let mut r = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    expect("socket_raw_icmp_eperm", r as i64, EPERM);
    if r >= 0 { close(r); }
    r = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    expect("socket_dgram_icmp_ok", r as i64, 0);
    if r >= 0 { close(r); }
}

// ── LeandrOS-private syscalls (SKIP on Linux, where auxv 256 is absent) ─────
// SYS_SPAWN (510) and SYS_DBG_SERIAL_WRITE (590) are root-only. SYS_IPC_SEND
// (511) / SYS_IPC_CALL (513) reach a server (handler) port or a queue port
// whose owner the caller could ptrace — never another user's queue, and never
// by naming that queue as the reply port of a server request (the server
// would then write its answer there: a forged reply).
unsafe fn user_leandros_cases(c: &Ctx) {
    if !on_leandros() { skip("los_*", "not LeandrOS"); return; }
    expect("los_spawn_non_root_eperm", sc!(LOS_SPAWN, 0x400000, 0x800000, 0), EPERM);
    expect("los_dbg_serial_write_non_root_eperm", sc!(LOS_DBG_SERIAL_WRITE, b"privtest\n\0".as_ptr(), 9), EPERM);
    let own = sc!(LOS_PORT_CREATE);
    check("los_port_create_ok", own > 0, "SYS_PORT_CREATE failed");
    if own > 0 { expect("los_ipc_send_own_port_ok", los_send(own, 0xffff_ffff), 0); }
    if c.rootport == 0 { skip("los_ipc_*_root_port", "no root-owned port (not run as root)"); return; }
    expect("los_ipc_send_root_port_eperm", los_send(c.rootport, 0xffff_ffff), EPERM);
    let mut m = Lmsg::new();
    expect("los_ipc_call_root_port_eperm", sc!(LOS_IPC_CALL, c.rootport, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>()), EPERM);
    // A server request whose reply would land in root's queue. The VFS port
    // itself is kernel-only (below), so aim at the audio server's port.
    match audio_port() {
        None => skip("los_ipc_send_reply_to_root_port_eperm", "no audio port in auxv"),
        Some(ap) => expect("los_ipc_send_reply_to_root_port_eperm", los_send(ap as i64, c.rootport as u32), EPERM),
    }
}

// The VFS server trusts the buffer pointers in its requests: the kernel's own
// syscall paths range-check them first and the in-kernel callers pass kernel
// buffers. A raw IPC request from user code would skip that check (a VFS_READ
// naming a kernel address is a kernel write), so user code may not send to
// the VFS port at all. fd = -1 keeps an unfixed kernel from dereferencing.
unsafe fn vfs_port_kernel_only() {
    if !on_leandros() { skip("los_ipc_vfs_port_*", "not LeandrOS"); return; }
    let vfs = getauxval(256) as i64;
    let mut m = Lmsg::new();
    m.tag = 0x11; // VFS_READ
    m.reply_port = 0xffff_ffff;
    let a = [u64::MAX, 0xffff800000000000u64, 16];
    m.put_u64s(&a);
    expect("los_ipc_call_vfs_port_eperm", sc!(LOS_IPC_CALL, vfs, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>()), EPERM);
    m = Lmsg::new(); m.tag = 0x11; m.reply_port = 0xffff_ffff; m.put_u64s(&a);
    expect("los_ipc_send_vfs_port_eperm", sc!(LOS_IPC_SEND, vfs, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>()), EPERM);
}

// openbugs L1.17: the evdev and DRM servers copy to/from the task whose pid
// is in request slot 3 — a value only the kernel's VFS forward may fill. An
// unprivileged process that sends the request itself must not be able to make
// them write ANOTHER process's memory. The ports are not published, so try
// every small port id with an EVIOCGNAME(64) aimed at a sibling's buffer
// (evdev) and a DRM_IOCTL_VERSION / VFS_READ (drm): the sibling's buffer
// must stay untouched, and no handler port may accept the request.
static mut PT_VICTIM_BUF: [u8; 64] = [0; 64];
unsafe fn device_ports_kernel_only() {
    if !on_leandros() { skip("los_ipc_evdev_foreign_pid_*", "not LeandrOS"); return; }
    let mut up = [0i32; 2]; let mut down = [0i32; 2];
    if pipe(up.as_mut_ptr()) != 0 || pipe(down.as_mut_ptr()) != 0 { skip("los_ipc_evdev_foreign_pid_*", "pipe"); return; }
    let buf = core::ptr::addr_of_mut!(PT_VICTIM_BUF) as *mut u8;
    for i in 0..64 { core::ptr::write_volatile(buf.add(i), 0xAA); }
    let victim = fork();
    if victim == 0 {
        let mut b = 0u8;
        write(up[1], b"r".as_ptr() as *const c_void, 1);
        read(down[0], &mut b as *mut u8 as *mut c_void, 1);
        for i in 0..64 { if core::ptr::read_volatile(buf.add(i)) != 0xAA { _exit(1); } }
        _exit(0);
    }
    let mut b = 0u8;
    read(up[0], &mut b as *mut u8 as *mut c_void, 1);
    let atk = fork();
    if atk == 0 {
        for p in 1..1024i64 {
            // evdev: EVIOCGNAME(64) into the victim's buffer, dev 0 and 1.
            for dev in 0..2u64 {
                let mut m = Lmsg::new(); m.tag = 0x28; m.reply_port = 0xffff_ffff;
                m.put_u64s(&[dev, 0x80404506, buf as u64, victim as u64, 0]);
                sc!(LOS_IPC_SEND, p, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>());
            }
            // drm: VFS_READ of page-flip events into the victim's buffer.
            let mut m = Lmsg::new(); m.tag = 0x11; m.reply_port = 0xffff_ffff;
            m.put_u64s(&[0, buf as u64, 64, victim as u64, 0]);
            sc!(LOS_IPC_SEND, p, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>());
        }
        _exit(0);
    }
    let mut st = 0;
    waitpid(atk, &mut st, 0);
    write(down[1], b"g".as_ptr() as *const c_void, 1);
    st = 0; waitpid(victim, &mut st, 0);
    let untouched = wifexited(st) && wexitstatus(st) == 0;
    if untouched { out!("los_ipc_evdev_foreign_pid_untouched: PASS\n"); NPASS.fetch_add(1, Ordering::Relaxed); }
    else { out!("los_ipc_evdev_foreign_pid_untouched: FAIL (victim buffer written via raw IPC)\n"); NFAIL.fetch_add(1, Ordering::Relaxed); }
    close(up[0]); close(up[1]); close(down[0]); close(down[1]);
}

/// AT_RANDOM must come from a real generator: distinct across execs, even
/// execs that land in the same timer tick (the old tick-derived bytes did
/// not). `privtest --atrandom` prints the 16 bytes as hex.
unsafe fn atrandom_report() -> i32 {
    let r = getauxval(AT_RANDOM) as *const u8;
    if r.is_null() { return 1; }
    let mut s = Buf::<40>::new();
    for i in 0..16 { let _ = core::fmt::Write::write_fmt(&mut s, format_args!("{:02x}", *r.add(i))); }
    out!("{}\n", s.s());
    0
}

pub unsafe fn self_path(buf: &mut [u8; 256]) {
    let sl = readlink(b"/proc/self/exe\0".as_ptr(), buf.as_mut_ptr(), 255);
    if sl > 0 { buf[sl as usize] = 0; }
    else { buf[..15].copy_from_slice(b"/proc/self/exe\0"); }
}

unsafe fn atrandom_cases() {
    const N: usize = 8;
    let mut got = [[0u8; 40]; N];
    let mut n = 0usize;
    let mut me = [0u8; 256];
    self_path(&mut me);
    for _ in 0..N {
        let mut pfd = [0i32; 2];
        if pipe(pfd.as_mut_ptr()) != 0 { break; }
        let p = fork();
        if p == 0 {
            dup2(pfd[1], 1); close(pfd[0]); close(pfd[1]);
            let av = [b"privtest\0".as_ptr(), b"--atrandom\0".as_ptr(), core::ptr::null()];
            execv(me.as_ptr(), av.as_ptr());
            _exit(127);
        }
        close(pfd[1]);
        got[n] = [0; 40];
        let mut t = 0usize;
        while t < 39 {
            let k = read(pfd[0], got[n].as_mut_ptr().add(t) as *mut c_void, 39 - t);
            if k <= 0 { break; }
            t += k as usize;
        }
        close(pfd[0]);
        let mut st = 0;
        waitpid(p, &mut st, 0);
        if wifexited(st) && wexitstatus(st) == 0 && t >= 32 { got[n][32] = 0; n += 1; }
    }
    if n < 2 {
        out!("  re-exec of {} failed\n", core::str::from_utf8(&me[..cstr_len(me.as_ptr())]).unwrap_or("?"));
        skip("atrandom_differs_across_execs", "cannot re-exec self");
        return;
    }
    let (mut dup, mut zero) = (false, false);
    for i in 0..n {
        if got[i][..32] == *b"00000000000000000000000000000000" { zero = true; }
        for j in 0..i { if got[i][..32] == got[j][..32] { dup = true; } }
    }
    check("atrandom_differs_across_execs", !dup && !zero, "two execs saw the same AT_RANDOM bytes");
    if dup { for i in 0..n { out!("  {}\n", core::str::from_utf8(&got[i][..32]).unwrap_or("?")); } }
}

// ── setsid ──────────────────────────────────────────────────────────────────
unsafe fn setsid_child_cases(_a: *mut c_void) {
    // A fresh child is not a group leader: setsid works.
    let mut k = fork();
    if k == 0 {
        let s = setsid();
        _exit(if s == getpid() && getsid(0) == getpid() && getpgrp() == getpid() { 0 } else { 1 });
    }
    let mut st = wait_ms(k, 5000);
    check("setsid_non_leader_ok", exited_ok(st), "setsid in a fresh child failed");
    // A process-group leader may not: EPERM.
    k = fork();
    if k == 0 {
        if setpgid(0, 0) != 0 { _exit(2); }
        set_errno(0);
        let r = setsid();
        _exit(if r == -1 && errno() == EPERM { 0 } else { 1 });
    }
    st = wait_ms(k, 5000);
    check("setsid_group_leader_eperm", exited_ok(st), "setsid by a group leader succeeded");
    // A session leader is a group leader too: a second setsid fails.
    k = fork();
    if k == 0 {
        if setsid() < 0 { _exit(2); }
        set_errno(0);
        let r = setsid();
        _exit(if r == -1 && errno() == EPERM { 0 } else { 1 });
    }
    st = wait_ms(k, 5000);
    check("setsid_twice_eperm", exited_ok(st), "second setsid succeeded");
}

unsafe fn user_session_rlimit_cases() {
    add_fail(in_child(setsid_child_cases, core::ptr::null_mut()));
    add_fail(in_child(rlimits::rlimit_child_cases, core::ptr::null_mut()));
}

unsafe fn user_cases(arg: *mut c_void) {
    let c = &*(arg as *const Ctx);
    out!("-- unprivileged cases as uid {} euid {} (pid {})\n", getuid(), geteuid(), getpid());
    user_kill_cases(c);
    user_mount_cases();
    user_misc_cases();
    user_file_cases(c);
    user_access_cases();
    user_sched_cases(c);
    user_pgid_cases(c);
    user_dev_net_cases();
    user_blk_ioctl_cases(c);
    user_leandros_cases(c);
    vfs_port_kernel_only();
    device_ports_kernel_only();
    atrandom_cases();
    user_cred_cases();
    user_session_rlimit_cases();
}

pub unsafe fn drop_and_run(arg: *mut c_void) {
    if drop_to(u(), g()) < 0 {
        out!("drop_to_uid: FAIL (errno {})\n", ename(errno()).s());
        add_fail(1);
        return;
    }
    user_cases(arg);
}

unsafe fn ids_report(v: &[*const u8]) -> i32 {
    let (mut r, mut e, mut s) = (0u32, 0u32, 0u32);
    let (mut rg, mut eg, mut sg) = (0u32, 0u32, 0u32);
    getresuid(&mut r, &mut e, &mut s); getresgid(&mut rg, &mut eg, &mut sg);
    let sec = getauxval(AT_SECURE) as i64;
    let got = [r as i64, e as i64, s as i64, rg as i64, eg as i64, sg as i64, sec];
    for i in 0..7 {
        let p = v[i];
        let want = parse_i64(core::slice::from_raw_parts(p, cstr_len(p))).0;
        if got[i] != want {
            out!("  ids: got {} {} {} / {} {} {} secure {}\n", got[0], got[1], got[2], got[3], got[4], got[5], got[6]);
            return 1;
        }
    }
    0
}

pub unsafe fn cstr_eq(p: *const u8, s: &[u8]) -> bool { core::slice::from_raw_parts(p, cstr_len(p)) == s }

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, _envp: *const *const u8) -> i32 {
    let args = core::slice::from_raw_parts(argv, argc as usize);
    if argc == 9 && cstr_eq(args[1], b"--ids") { return ids_report(&args[2..]); }
    if argc == 3 && cstr_eq(args[1], b"--exec-hidden") { return root::exec_hidden(args[2]); }
    if argc == 2 && cstr_eq(args[1], b"--atrandom") { return atrandom_report(); }
    if argc == 2 && cstr_eq(args[1], b"--stackprobe") { return rlimits::stackprobe(); }
    let eu = getenv(b"PRIVTEST_UID\0".as_ptr());
    if !eu.is_null() { UID.store(parse_i64(core::slice::from_raw_parts(eu, cstr_len(eu))).0 as u32, Ordering::Relaxed); }
    let eg = getenv(b"PRIVTEST_GID\0".as_ptr());
    if !eg.is_null() { GID.store(parse_i64(core::slice::from_raw_parts(eg, cstr_len(eg))).0 as u32, Ordering::Relaxed); }
    else { GID.store(u(), Ordering::Relaxed); }
    let mut c = Ctx::new();
    let mut fails = 0;
    if geteuid() != 0 {
        user_cases(&mut c as *mut Ctx as *mut c_void);
        fails = nfail();
    } else {
        for n in [&b"/dev/loop0\0"[..], b"/dev/vda\0", b"/dev/nvme0n1\0", b"/dev/sda\0"] {
            if c.blkfd < 0 { c.blkfd = open(n.as_ptr(), O_RDONLY); }
        }
        fails += root::root_main(&mut c);
    }
    out!("privtest: {} ({} failures)\n", if fails != 0 { "FAIL" } else { "PASS" }, fails);
    if fails > 100 { 100 } else { fails }
}
