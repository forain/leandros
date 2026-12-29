//! Root mode: root-only positives, set-ID exec and write stripping, nosuid /
//! noexec mounts, pidfd_getfd, fsuid, the audio device, then the unprivileged
//! cases in a child that drops to PRIVTEST_UID.

use crate::sys::*;
use crate::{drop_and_run, CapData, CapHdr, Ctx};
use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

/// kill(-pgrp) where the group mixes a root process and one of ours:
/// delivered to ours, EPERM swallowed, return 0, root process untouched.
struct PgArg { pg: pid_t, root_member: pid_t }
unsafe fn mixed_pgrp_case(arg: *mut c_void) {
    let a = &*(arg as *const PgArg);
    if setpgid(0, a.pg) < 0 { out!("killpg_mixed: FAIL (setpgid {})\n", ename(errno()).s()); add_fail(1); return; }
    if drop_to(u(), g()) < 0 { out!("killpg_mixed: FAIL (drop)\n"); add_fail(1); return; }
    signal(SIGUSR1, SIG_IGN);
    let k = spawn_sleeper(false);
    expect("killpg_mixed_group_ok", kill(-a.pg, SIGUSR1) as i64, 0);
    check("killpg_mixed_group_own_member_killed", killed_by(k, SIGUSR1), "own member not killed");
    let ok = kill(a.root_member, 0) == -1 && errno() == EPERM;
    check("killpg_mixed_group_root_member_alive", ok, "root member gone or probe allowed");
}

/// kill(-1) as a uid that owns only its own children: Linux signals what it
/// may, counts everything, and returns 0 even though most targets were EPERM.
unsafe fn kill_all_case(arg: *mut c_void) {
    let root_member = *(arg as *const pid_t);
    if drop_to(4242, 4242) < 0 { out!("kill_minus1: FAIL (drop)\n"); add_fail(1); return; }
    signal(SIGUSR1, SIG_IGN);
    let k = spawn_sleeper(false);
    expect("kill_minus1_user_ok", kill(-1, SIGUSR1) as i64, 0);
    check("kill_minus1_own_process_killed", killed_by(k, SIGUSR1), "own process not killed");
    let ok = kill(root_member, 0) == -1 && errno() == EPERM;
    check("kill_minus1_root_process_alive", ok, "root process gone");
}

// A user process must not act as another process's open of /dev/pipewire:
// the VFS tags on the audio port (auxv 258) carry the kernel-filled open_id,
// so a raw LOS_IPC_CALL naming the holder's open_id — VFS_CLOSE (0x13)
// releases its claim, VFS_IOCTL (0x28) SET_PARAMS (0x101) passes the
// holder-only check — would forge it. An unprivileged child tries every
// small open_id; each call must be EPERM and the device must stay held.
unsafe fn root_audio_forged_open_cases() {
    let port = match audio_port() { Some(p) => p, None => { skip("audio_forged_open_id_*", "no audio port in auxv"); return; } };
    let k = fork();
    if k == 0 {
        if setgroups(0, core::ptr::null()) != 0 || setgid(65534) != 0 || setuid(65534) != 0 { _exit(3); }
        let mut bad = 0;
        let params = [0x44u8, 0xac, 0, 0, 2, 0, 0, 0];
        for id in 1..=1024u64 {
            let mut m = Lmsg::new();
            m.tag = 0x28; m.put_u64s(&[0, 0x101, params.as_ptr() as u64, 0, id]);
            let mut r = sc!(LOS_IPC_CALL, port, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>());
            if !(r < 0 && errno() == EPERM) { bad |= 1; }
            m = Lmsg::new();
            m.tag = 0x13; m.put_u64s(&[0, id]);
            r = sc!(LOS_IPC_CALL, port, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>());
            if !(r < 0 && errno() == EPERM) { bad |= 2; }
        }
        _exit(bad);
    }
    let mut st = 0;
    waitpid(k, &mut st, 0);
    let rc = if wifexited(st) { wexitstatus(st) } else { 99 };
    check("audio_forged_open_id_raw_ipc_eperm", rc == 0,
          if rc == 3 { "could not drop to nobody" } else { "raw VFS-tag IPC to the audio port was not refused" });
    let x = open(AUDIO_NODE.as_ptr(), O_WRONLY);
    expect("audio_forged_open_id_holder_kept", x as i64, EBUSY);
    if x >= 0 { close(x); }
}

// openbugs L1.19: handler ports are deny-by-default for user senders. A
// handler that also serves a user protocol names the tags user code may send
// (register_user_filter); every other handler port is kernel-only. A child
// dropped to a uid no other process has (so no queue port accepts it) sends
// every VFS tag to every small port id: none may succeed. The audio server's
// PING (0x1000, auxv 258) is the one allowlisted pair: it must still work,
// which shows the scan reaches handler ports at all. fd/open_id = -1 and
// null buffers keep an unfixed kernel from acting on a real open.
unsafe fn root_handler_ports_deny_default() {
    if !on_leandros() { skip("los_ipc_handler_ports_deny_default", "not LeandrOS"); return; }
    let mut pfd = [0i32; 2];
    if pipe(pfd.as_mut_ptr()) != 0 { skip("los_ipc_handler_ports_deny_default", "pipe"); return; }
    let p = fork();
    if p == 0 {
        close(pfd[0]);
        if drop_to(54321, 54321) != 0 { _exit(91); }
        const TAGS: [u32; 34] = [0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19,
                                 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23,
                                 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d,
                                 0x2e, 0x2f, 0x30, 0x101];
        let mut list = Buf::<512>::new();
        let mut bad = 0;
        for port in 1..1024i64 {
            for t in TAGS.iter() {
                let mut m = Lmsg::new();
                m.tag = *t as u64; m.reply_port = 0xffff_ffff;
                m.put_u64s(&[u64::MAX, 0, 0, 0, u64::MAX, 0]);
                if sc!(LOS_IPC_SEND, port, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>()) == 0 {
                    bad += 1;
                    if list.n < 512 - 24 { let _ = core::fmt::Write::write_fmt(&mut list, format_args!(" {}/0x{:x}", port, t)); }
                    break;
                }
            }
        }
        let mut ping = -2i64;
        if let Some(ap) = audio_port() {
            let mut m = Lmsg::new(); m.tag = 0x1000; m.reply_port = 0xffff_ffff;
            ping = if sc!(LOS_IPC_SEND, ap, &mut m as *mut Lmsg, core::mem::size_of::<Lmsg>()) == 0 { 0 } else { errno() as i64 };
        }
        let line = bf!(600, "{} {}{})\n", bad, ping, list.s());
        write(pfd[1], line.p() as *const c_void, line.n);
        _exit(0);
    }
    close(pfd[1]);
    let mut buf = [0u8; 600];
    let r = read(pfd[0], buf.as_mut_ptr() as *mut c_void, 599);
    close(pfd[0]);
    let mut st = 0;
    waitpid(p, &mut st, 0);
    let (mut bad, mut ping) = (-1i64, -3i64);
    let body = &buf[..if r > 0 { r as usize } else { 0 }];
    if r > 0 {
        let (b, n) = parse_i64(body);
        let rest = &body[n..];
        let sk = rest.iter().take_while(|&&c| c == b' ').count();
        bad = b;
        ping = parse_i64(&rest[sk..]).0;
    }
    if bad == 0 { out!("los_ipc_handler_ports_deny_default: PASS\n"); NPASS.fetch_add(1, Ordering::Relaxed); }
    else {
        // list = text from the second space of "bad ping[ port/tag...])"
        let l = body.iter().position(|&c| c == b' ')
            .and_then(|i| body[i + 1..].iter().position(|&c| c == b' ').map(|j| i + 1 + j));
        match l {
            Some(i) => out!("los_ipc_handler_ports_deny_default: FAIL ({} ports accepted a user VFS tag:{}",
                            bad, core::str::from_utf8(&body[i..]).unwrap_or("?")),
            None => out!("los_ipc_handler_ports_deny_default: FAIL ({} ports accepted a user VFS tag:)\n", bad),
        }
        NFAIL.fetch_add(1, Ordering::Relaxed);
    }
    if ping == -2 { skip("los_ipc_audio_ping_allowlisted_ok", "no audio port in auxv"); }
    else if ping == 0 { out!("los_ipc_audio_ping_allowlisted_ok: PASS\n"); NPASS.fetch_add(1, Ordering::Relaxed); }
    else { out!("los_ipc_audio_ping_allowlisted_ok: FAIL (errno {})\n", ping); NFAIL.fetch_add(1, Ordering::Relaxed); }
}

// Root: the node's metadata, and the single-writer rule (a second writer
// gets EBUSY — by open or by IPC — readers are not writers, and the device
// is free again once the holder's last fd closes). SKIPped while something
// (a PipeWire session) holds the device.
unsafe fn root_audio_cases() {
    let mut st = Stat::new();
    if stat(AUDIO_NODE.as_ptr(), &mut st) != 0 { skip("root_audio_*", "no /dev/pipewire"); return; }
    let major = (st.rdev() >> 8) & 0xfff;
    check("audio_node_root_audio_0660",
          st.mode() & S_IFMT == S_IFCHR && st.mode() & 0o7777 == 0o660 && st.uid() == 0 && st.gid() == 29 && major == 116,
          "want crw-rw---- root:audio(29), major 116");
    let a = open(AUDIO_NODE.as_ptr(), O_WRONLY);
    if a < 0 && errno() == EBUSY { skip("root_audio_exclusive_*", "device held (PipeWire session?)"); return; }
    expect("root_audio_open_first_writer_ok", a as i64, 0);
    if a < 0 { return; }
    expect("root_audio_open_second_writer_ebusy", open(AUDIO_NODE.as_ptr(), O_WRONLY) as i64, EBUSY);
    let r = open(AUDIO_NODE.as_ptr(), O_RDONLY);
    expect("root_audio_open_reader_ok", r as i64, 0);
    if r >= 0 { close(r); }
    let ip = audio_ipc_set_params();
    if ip == -2 { skip("root_audio_ipc_while_held_ebusy", "no audio port in auxv"); }
    else { expect("root_audio_ipc_while_held_ebusy", ip, EBUSY); }
    root_audio_forged_open_cases();
    root_handler_ports_deny_default();
    let d = dup(a);
    close(a);
    expect("root_audio_dup_keeps_device", open(AUDIO_NODE.as_ptr(), O_WRONLY) as i64, EBUSY);
    close(d);
    let b = open(AUDIO_NODE.as_ptr(), O_WRONLY);
    expect("root_audio_reopen_after_close_ok", b as i64, 0);
    if b >= 0 { close(b); }
    root_audio_mode_cases();
}

/// Who may use the audio port is what the device node says now: chmod of the node opens and closes it, as it does for an open.
/// The node has its mode back at the end.
unsafe fn root_audio_mode_cases() {
    if audio_port().is_none() { skip("root_audio_port_mode", "no audio port in auxv"); return; }
    for (mode, gid, want, name) in [
        (0o666, 1000, 0, "root_audio_port_0666_everybody"),
        (0o600, 29, EACCES, "root_audio_port_0600_not_the_group"),
        (0o660, 29, 0, "root_audio_port_0660_the_group"),
        (0o660, 1000, EACCES, "root_audio_port_0660_nobody_else"),
    ] {
        if chmod(AUDIO_NODE.as_ptr(), mode) != 0 { check("root_audio_chmod", false, "chmod of the node"); break; }
        let p = fork();
        if p == 0 {
            if drop_to(1000, gid) != 0 { _exit(200); }
            // The open first: the port takes the device for as long as the process lives.
            let f = open(AUDIO_NODE.as_ptr(), O_WRONLY);
            let o = if f >= 0 { close(f); 0 } else { errno() };
            let e = if audio_ipc_set_params() == 0 { 0 } else { errno() };
            _exit(if e == want && o == want { 0 } else if e != want { 100 + e.min(99) } else { 1 + o.min(98) });
        }
        let mut st = 0;
        waitpid(p, &mut st, 0);
        check(name, p > 0 && st == 0, "the open or the port gave another answer (exit status 1..: open, 100..: port)");
    }
    chmod(AUDIO_NODE.as_ptr(), 0o660);
}

unsafe fn root_cases(c: &Ctx) {
    out!("-- root cases (pid {})\n", getpid());
    root_audio_cases();
    let mut hdr = CapHdr { version: 0x20080522, pid: 0 };
    let mut data = [crate::CapData { eff: 0, perm: 0, inh: 0 }; 2];
    let r = sc!(SYS_CAPGET, &mut hdr as *mut CapHdr, data.as_mut_ptr());
    check("capget_root_has_cap_kill_sys_admin",
          r == 0 && data[0].eff & (1 << 5) != 0 && data[0].eff & (1 << 21) != 0, "missing caps");
    expect("root_kill_probe_ok", kill(c.victim, 0) as i64, 0);
    expect("root_tgkill_probe_ok", sc!(SYS_TGKILL, c.victim, c.victim, 0), 0);
    expect("root_setpriority_lower_nice_ok", setpriority(PRIO_PROCESS, c.victim as u32, -5) as i64, 0);
    let mut old = Rlimit { cur: 0, max: 0 };
    expect("root_prlimit_other_ok", prlimit(c.victim, RLIMIT_NOFILE, core::ptr::null(), &mut old) as i64, 0);
    let mut un = [0u8; 400];
    uname(un.as_mut_ptr());
    let nn = un.as_ptr().add(65);
    expect("root_sethostname_same_ok", sethostname(nn, cstr_len(nn)) as i64, 0);
    if on_leandros() {
        expect("los_dbg_serial_write_root_ok", sc!(LOS_DBG_SERIAL_WRITE, b"\0".as_ptr(), 0), 0);
        if c.rootport != 0 { expect("los_ipc_send_root_own_port_ok", los_send(c.rootport, 0xffff_ffff), 0); }
    } else { skip("los_root_*", "not LeandrOS"); }
    let mut p = fork();
    if p == 0 {
        let mut f = 0;
        let mut rl = Rlimit { cur: 0, max: 0 };
        getrlimit(RLIMIT_NOFILE, &mut rl);
        let v = if rl.cur == RLIM_INFINITY { 4096 } else { rl.cur };
        let lo = Rlimit { cur: v, max: v };
        let hi = Rlimit { cur: v, max: v + 100 };
        if setrlimit(RLIMIT_NOFILE, &lo) != 0 { f |= 1; }
        if setrlimit(RLIMIT_NOFILE, &hi) != 0 { f |= 2; }   // CAP_SYS_RESOURCE
        if setresuid(u(), u(), 0) != 0 { f |= 4; }           // root: any ids
        if setuid(0) != 0 { f |= 8; }                        // euid back to saved 0
        if geteuid() != 0 { f |= 16; }
        if setresuid(0, 0, 0) != 0 { f |= 32; }
        let gs = [5u32, 7];
        if setgroups(2, gs.as_ptr()) != 0 { f |= 64; }
        _exit(f);
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    check("root_rlimit_creds_positive", wifexited(st) && wexitstatus(st) == 0,
          "a root-only operation failed (bitmask in exit code)");
    if wifexited(st) && wexitstatus(st) != 0 { out!("  mask=0x{:x}\n", wexitstatus(st)); }
    // setuid() as euid 0 is permanent: all three ids change, no way back.
    p = fork();
    if p == 0 {
        if setuid(u()) != 0 { _exit(1); }
        let (mut r2, mut e2, mut s2) = (0u32, 0u32, 0u32);
        getresuid(&mut r2, &mut e2, &mut s2);
        if r2 != u() || e2 != u() || s2 != u() { _exit(2); }
        if setuid(0) == 0 || errno() != EPERM { _exit(3); }
        _exit(0);
    }
    waitpid(p, &mut st, 0);
    check("root_setuid_is_permanent", wifexited(st) && wexitstatus(st) == 0, "setuid(U) as root not permanent");
}

// ── set-user-ID / set-group-ID execve ──────────────────────────────────────
// The kernel ignored the S_ISUID/S_ISGID bits, so a setuid-root program (a
// launcher) ran with its caller's ids. A copy of this binary is
// exec'd as `privtest --ids R E S RG EG SG SECURE` and exits 0 only when
// getresuid/getresgid/AT_SECURE match.

/// fork; in the child optionally keep root with saved uid U, drop to U/G,
/// set no_new_privs, then exec the copy expecting `want`; returns its status.
unsafe fn exec_ids(bin: *const u8, drop: bool, nnp: bool, saved_u: bool, want: &str) -> i32 {
    let p = fork();
    if p == 0 {
        if saved_u && setresuid(0, 0, u()) != 0 { _exit(90); }
        if drop && drop_to(u(), g()) != 0 { _exit(91); }
        if nnp {
            if prctl(PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) != 0 { _exit(92); }
            if prctl(PR_GET_NO_NEW_PRIVS, 0usize, 0usize, 0usize, 0usize) != 1 { _exit(93); }
        }
        let mut w = [0u8; 160];
        let n = want.len().min(159);
        w[..n].copy_from_slice(&want.as_bytes()[..n]);
        let mut av: [*const u8; 10] = [core::ptr::null(); 10];
        av[0] = bin; av[1] = b"--ids\0".as_ptr();
        let mut na = 2;
        let mut i = 0;
        while i < n && na < 9 {
            while i < n && w[i] == b' ' { i += 1; }
            if i >= n { break; }
            av[na] = w.as_ptr().add(i); na += 1;
            while i < n && w[i] != b' ' { i += 1; }
            w[i] = 0; i += 1;
        }
        execv(bin, av.as_ptr());
        _exit(94);
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    if wifexited(st) { wexitstatus(st) } else { 128 + wtermsig(st) }
}
fn want_suid(uu: u32, gg: u32) -> Buf<160> { bf!(160, "{} 0 0 {} {} {} 1", uu, gg, gg, gg) }
fn want_plain(uu: u32, gg: u32) -> Buf<160> { bf!(160, "{} {} {} {} {} {} 0", uu, uu, uu, gg, gg, gg) }

unsafe fn root_setid_exec_cases() {
    let (uu, gg) = (u(), g());
    // A disk filesystem: hosts commonly mount /tmp nosuid.
    let bin = bf!(96, "/var/tmp/privtest-suid.{}", getpid());
    if mkdir(b"/var/tmp\0".as_ptr(), 0o1777) == 0 { chmod(b"/var/tmp\0".as_ptr(), 0o1777); }
    let inn = open(b"/proc/self/exe\0".as_ptr(), O_RDONLY);
    let out = open(bin.p(), O_CREAT | O_WRONLY | O_TRUNC, 0o700u32);
    let mut buf = [0u8; 65536];
    let mut ok = inn >= 0 && out >= 0;
    while ok {
        let n = read(inn, buf.as_mut_ptr() as *mut c_void, buf.len());
        if n <= 0 { break; }
        ok = write(out, buf.as_ptr() as *const c_void, n as usize) == n;
    }
    if inn >= 0 { close(inn); }
    if out >= 0 { close(out); }
    if !ok || chown(bin.p(), 0, 0) != 0 { skip("setuid_exec", "cannot copy the binary"); unlink(bin.p()); return; }
    chmod(bin.p(), 0o4755);
    let w = want_suid(uu, gg);
    check("setuid_exec_gives_owner_euid", exec_ids(bin.p(), true, false, false, w.s()) == 0, "euid/suid not the owner, or AT_SECURE clear");
    let w = want_plain(uu, gg);
    check("setuid_exec_ignored_with_no_new_privs", exec_ids(bin.p(), true, true, false, w.s()) == 0, "no_new_privs did not stop the set-user-ID");
    chmod(bin.p(), 0o2755);
    let w = bf!(160, "{} {} {} {} 0 0 1", uu, uu, uu, gg);
    check("setgid_exec_gives_group_egid", exec_ids(bin.p(), true, false, false, w.s()) == 0, "egid/sgid not the file's group");
    chmod(bin.p(), 0o2745); // S_ISGID without group execute: not set-group-ID
    let w = want_plain(uu, gg);
    check("setgid_without_gx_is_not_setgid", exec_ids(bin.p(), true, false, false, w.s()) == 0, "S_ISGID without g+x granted the group");
    chmod(bin.p(), 0o755);
    // No set-ID bit: the saved uid becomes the effective one (root, here).
    check("exec_saved_uid_follows_euid", exec_ids(bin.p(), false, false, true, "0 0 0 0 0 0 0") == 0, "suid not reset to euid at exec");
    chmod(bin.p(), 0o4755);
    expect("chown_root_file", chown(bin.p(), 0, 0) as i64, 0);
    let mut st = Stat::new();
    check("chown_drops_setuid_bit", stat(bin.p(), &mut st) == 0 && st.mode() & 0o4000 == 0, "S_ISUID survived chown");
    unlink(bin.p());
}

// ── set-ID bits stripped by writes (Linux file_remove_privs) ───────────────
// A write, ftruncate or O_TRUNC open by anyone but root clears S_ISUID, and
// S_ISGID when group execute is set. Root (CAP_FSETID) keeps them.
struct WrArg { path: *const u8, how: i32 } // 0 write, 1 ftruncate, 2 O_TRUNC, 3 fallocate
unsafe fn wr_as_user(a: *mut c_void) {
    let w = &*(a as *const WrArg);
    if drop_to(u(), g()) != 0 { _exit(90); }
    let fd = open(w.path, O_WRONLY | if w.how == 2 { O_TRUNC } else { 0 });
    if fd < 0 { _exit(91); }
    if w.how == 0 && write(fd, b"x".as_ptr() as *const c_void, 1) != 1 { _exit(92); }
    if w.how == 1 && ftruncate(fd, 0) != 0 { _exit(93); }
    if w.how == 3 && fallocate(fd, 0, 0, 4096) != 0 { _exit(94); }
    close(fd);
}
unsafe fn mode_of(p: *const u8) -> u32 { let mut st = Stat::new(); if stat(p, &mut st) == 0 { st.mode() & 0o7777 } else { 0 } }
unsafe fn setid_write_cases_in(dir: &str, fs: &str) {
    let f = bf!(128, "{}/privtest-wr.{}", dir, getpid());
    let mut fd = open(f.p(), O_CREAT | O_WRONLY | O_TRUNC, 0o600u32);
    if fd < 0 { skip(bf!(96, "setid_write_{}", fs).s(), "cannot create the file"); return; }
    close(fd);
    let how = ["write", "ftruncate", "otrunc", "fallocate"];
    for h in 0..4 {
        let mut w = WrArg { path: f.p(), how: h };
        chmod(f.p(), 0o6777);
        let st = in_child(wr_as_user, &mut w as *mut WrArg as *mut c_void);
        let n = bf!(96, "setid_{}_by_user_strips_{}", how[h as usize], fs);
        check(n.s(), st == 0 && mode_of(f.p()) == 0o777, "S_ISUID/S_ISGID survived, or the user could not write");
    }
    // S_ISGID without group execute is not set-group-ID: it stays.
    chmod(f.p(), 0o6767);
    let mut w = WrArg { path: f.p(), how: 0 };
    let st = in_child(wr_as_user, &mut w as *mut WrArg as *mut c_void);
    let n = bf!(96, "setgid_without_gx_survives_write_{}", fs);
    check(n.s(), st == 0 && mode_of(f.p()) == 0o2767, "mode not 02767 after the write");
    // Root writes keep the bits.
    chmod(f.p(), 0o6777);
    fd = open(f.p(), O_WRONLY | O_TRUNC);
    let ok = fd >= 0 && write(fd, b"x".as_ptr() as *const c_void, 1) == 1;
    if fd >= 0 { close(fd); }
    let n = bf!(96, "setid_write_by_root_keeps_{}", fs);
    check(n.s(), ok && mode_of(f.p()) == 0o6777, "root's write stripped the set-ID bits");
    unlink(f.p());
}
unsafe fn root_setid_write_cases() {
    if mkdir(b"/var/tmp\0".as_ptr(), 0o1777) == 0 { chmod(b"/var/tmp\0".as_ptr(), 0o1777); }
    setid_write_cases_in("/var/tmp", "disk");
    setid_write_cases_in("/tmp", "tmpfs");
}

// ── a new owner does not take over set-ID bits and file capabilities ────────
// Linux chown_common: everything but a directory loses S_ISUID, S_ISGID when the
// group may execute, and security.capability, root's chown included.
extern "C" {
    fn fallocate(fd: i32, mode: i32, off: i64, len: i64) -> i32;
    fn lchown(p: *const u8, u: u32, g: u32) -> i32;
    fn fchownat(dir: i32, p: *const u8, u: u32, g: u32, flags: i32) -> i32;
    fn setxattr(p: *const u8, name: *const u8, val: *const u8, size: usize, flags: i32) -> i32;
    fn getxattr(p: *const u8, name: *const u8, val: *mut u8, size: usize) -> isize;
}
const CAP_NAME: *const u8 = b"security.capability\0".as_ptr();
/// Revision 2, permitted: CAP_NET_BIND_SERVICE.
unsafe fn set_filecap(p: *const u8) -> bool {
    let v: [u8; 20] = [0, 0, 0, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    setxattr(p, CAP_NAME, v.as_ptr(), v.len(), 0) == 0 && has_filecap(p)
}
unsafe fn has_filecap(p: *const u8) -> bool { let mut b = [0u8; 64]; getxattr(p, CAP_NAME, b.as_mut_ptr(), b.len()) > 0 }
unsafe fn chown_as(how: usize, p: *const u8, uid: u32, gid: u32) -> i32 {
    match how {
        0 => chown(p, uid, gid),
        1 => lchown(p, uid, gid),
        2 => { let fd = open(p, O_RDONLY); if fd < 0 { return -1; } let r = fchown(fd, uid, gid); close(fd); r }
        _ => fchownat(-100, p, uid, gid, 0),
    }
}
unsafe fn setid_chown_cases_in(dir: &str, fs: &str) {
    let f = bf!(128, "{}/privtest-ch.{}", dir, getpid());
    let fd = open(f.p(), O_CREAT | O_WRONLY | O_TRUNC, 0o600u32);
    if fd < 0 { skip(bf!(96, "setid_chown_{}", fs).s(), "cannot create the file"); return; }
    let wrote = write(fd, b"body".as_ptr() as *const c_void, 4) == 4;
    close(fd);
    let how = ["chown", "lchown", "fchown", "fchownat"];
    for h in 0..4 {
        let ok = chown(f.p(), u(), g()) == 0 && chmod(f.p(), 0o6755) == 0 && mode_of(f.p()) == 0o6755;
        let n = bf!(96, "{}_drops_setid_{}", how[h], fs);
        check(n.s(), ok && chown_as(h, f.p(), 0, 0) == 0 && mode_of(f.p()) == 0o755, "mode not 0755 after the owner changed");
        // S_ISGID without group execute is not set-group-ID: it stays.
        let ok = chmod(f.p(), 0o6745) == 0 && mode_of(f.p()) == 0o6745;
        let n = bf!(96, "{}_keeps_sgid_without_gx_{}", how[h], fs);
        check(n.s(), ok && chown_as(h, f.p(), 0, 0) == 0 && mode_of(f.p()) == 0o2745, "mode not 02745 after the owner changed");
        let n = bf!(96, "{}_drops_filecap_{}", how[h], fs);
        if !set_filecap(f.p()) { skip(n.s(), "security.capability cannot be set here"); }
        else { check(n.s(), chown_as(h, f.p(), 0, 0) == 0 && !has_filecap(f.p()), "the file capabilities survived"); }
    }
    let mut b = [0u8; 8];
    let fd = open(f.p(), O_RDONLY);
    let n = bf!(96, "chown_keeps_content_{}", fs);
    check(n.s(), wrote && fd >= 0 && read(fd, b.as_mut_ptr() as *mut c_void, 8) == 4 && b[..4] == *b"body", "the content changed");
    if fd >= 0 { close(fd); }
    // One that names no owner and no group drops them too.
    let ok = chown(f.p(), 0, 0) == 0 && chmod(f.p(), 0o6755) == 0 && mode_of(f.p()) == 0o6755;
    let n = bf!(96, "chown_of_nothing_drops_setid_{}", fs);
    check(n.s(), ok && chown(f.p(), u32::MAX, u32::MAX) == 0 && mode_of(f.p()) == 0o755, "mode not 0755 after chown(-1, -1)");
    let n = bf!(96, "chown_of_nothing_drops_filecap_{}", fs);
    if !set_filecap(f.p()) { skip(n.s(), "security.capability cannot be set here"); }
    else { check(n.s(), chown(f.p(), u32::MAX, u32::MAX) == 0 && !has_filecap(f.p()), "the file capabilities survived"); }
    // Whoever writes, root too.
    let how = ["write", "ftruncate", "otrunc", "fallocate"];
    for h in 0..4 {
        let n = bf!(96, "{}_drops_filecap_{}", how[h], fs);
        if !set_filecap(f.p()) { skip(n.s(), "security.capability cannot be set here"); continue; }
        let fd = open(f.p(), O_WRONLY | if h == 2 { O_TRUNC } else { 0 });
        let ok = fd >= 0 && match h {
            0 => write(fd, b"x".as_ptr() as *const c_void, 1) == 1,
            1 => ftruncate(fd, 0) == 0,
            3 => fallocate(fd, 0, 0, 4096) == 0,
            _ => true,
        };
        if fd >= 0 { close(fd); }
        check(n.s(), ok && !has_filecap(f.p()), "the file capabilities survived");
    }
    unlink(f.p());
    let d = bf!(128, "{}/privtest-chd.{}", dir, getpid());
    let ok = mkdir(d.p(), 0o755) == 0 && chmod(d.p(), 0o6755) == 0 && chown(d.p(), u(), g()) == 0;
    let n = bf!(96, "chown_keeps_directory_bits_{}", fs);
    check(n.s(), ok && mode_of(d.p()) == 0o6755, "a directory lost its bits");
    rmdir(d.p());
}
unsafe fn root_setid_chown_cases() {
    if mkdir(b"/var/tmp\0".as_ptr(), 0o1777) == 0 { chmod(b"/var/tmp\0".as_ptr(), 0o1777); }
    setid_chown_cases_in("/var/tmp", "disk");
    setid_chown_cases_in("/tmp", "tmpfs");
}

// ── chmod by a non-member of the file's group drops S_ISGID ─────────────────
// Linux setattr_prepare: without CAP_FSETID, chmod by a caller not in the
// file's group clears S_ISGID; a member keeps it. tmpfs and the disk fs.
struct SgidArg { path: *const u8, fd: i32 }
unsafe fn sgid_chmod_child(a: *mut c_void) {
    let s = &*(a as *const SgidArg);
    if drop_to(u(), g()) != 0 { add_fail(1); return; }
    let r = if s.fd >= 0 { fchmod(s.fd, 0o2755) } else { chmod(s.path, 0o2755) };
    if r != 0 { add_fail(1); }
}
unsafe fn sgid_chmod_cases_in(dir: &str, fs: &str) {
    let f = bf!(96, "{}/privtest-sgid.{}", dir, getpid());
    let mut st = Stat::new();
    let fd = open(f.p(), O_CREAT | O_RDWR | O_TRUNC, 0o755u32);
    if fd < 0 { skip(bf!(96, "chmod_sgid_{}", fs).s(), "cannot create the file"); return; }
    let mut a = SgidArg { path: f.p(), fd: -1 };
    let _ = &a;
    let ap = &mut a as *mut SgidArg as *mut c_void;
    fchown(fd, u(), 0); // owner U, group root: U is not a member
    let n = bf!(96, "chmod_nonmember_drops_sgid_{}", fs);
    check(n.s(), in_child(sgid_chmod_child, ap) == 0 && stat(f.p(), &mut st) == 0 && st.mode() & 0o7777 == 0o755,
          "S_ISGID kept after chmod by a non-member");
    (*(ap as *mut SgidArg)).fd = fd;
    let n = bf!(96, "fchmod_nonmember_drops_sgid_{}", fs);
    check(n.s(), in_child(sgid_chmod_child, ap) == 0 && stat(f.p(), &mut st) == 0 && st.mode() & 0o7777 == 0o755,
          "S_ISGID kept after fchmod by a non-member");
    (*(ap as *mut SgidArg)).fd = -1;
    fchown(fd, u(), g());
    let n = bf!(96, "chmod_member_keeps_sgid_{}", fs);
    check(n.s(), in_child(sgid_chmod_child, ap) == 0 && stat(f.p(), &mut st) == 0 && st.mode() & 0o7777 == 0o2755,
          "S_ISGID dropped for a group member");
    fchown(fd, u(), 0);
    chmod(f.p(), 0o2755);
    let n = bf!(96, "chmod_root_keeps_sgid_{}", fs);
    check(n.s(), stat(f.p(), &mut st) == 0 && st.mode() & 0o7777 == 0o2755, "root's chmod lost S_ISGID");
    close(fd); unlink(f.p());
}
unsafe fn root_sgid_chmod_cases() {
    if mkdir(b"/var/tmp\0".as_ptr(), 0o1777) == 0 { chmod(b"/var/tmp\0".as_ptr(), 0o1777); }
    sgid_chmod_cases_in("/var/tmp", "disk");
    sgid_chmod_cases_in("/tmp", "tmpfs");
}

// ── tmpfs roots take nosuid / nodev / noexec ────────────────────────────────
// /dev/shm is remounted (and mounted over) with the flags, then restored.
unsafe fn exec_errno(bin: *const u8) -> i32 {
    let p = fork();
    if p == 0 {
        let av = [bin, b"--atrandom\0".as_ptr(), core::ptr::null()];
        execv(bin, av.as_ptr());
        _exit(if errno() == EACCES { 42 } else { 2 });
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    if wifexited(st) { wexitstatus(st) } else { 3 }
}
unsafe fn root_tmpfs_flag_cases() {
    let (uu, gg) = (u(), g());
    let mp = b"/dev/shm\0";
    let mps = &mp[..mp.len() - 1];
    let plain = want_plain(uu, gg);
    let bin = bf!(96, "/dev/shm/privtest-tf.{}", getpid());
    if !copy_self(bin.p(), 0o4755) { skip("tmpfs_flags", "cannot copy the binary to /dev/shm"); unlink(bin.p()); return; }
    let tm = b"tmpfs\0".as_ptr();
    let z = core::ptr::null();
    check("tmpfs_shm_ignores_setuid", exec_ids(bin.p(), true, false, false, plain.s()) == 0, "set-user-ID honoured on /dev/shm");
    check("tmpfs_remount_nosuid_nodev", mount(tm, mp.as_ptr(), tm, MS_REMOUNT | MS_NOSUID | MS_NODEV, z) == 0,
          "remount,nosuid,nodev failed");
    check("tmpfs_nosuid_exec_ignores_setuid", exec_ids(bin.p(), true, false, false, plain.s()) == 0, "set-user-ID honoured on a nosuid tmpfs");
    {
        let mut sf = Statfs::new(); let fd = open(bin.p(), O_RDONLY);
        check("tmpfs_statfs_nosuid_nodev", statfs(mp.as_ptr(), &mut sf) == 0 && sf.f_flags & 6 == 6 && sf.f_flags & 8 == 0,
              "statfs f_flags lacks ST_NOSUID|ST_NODEV");
        check("tmpfs_fstatfs_nosuid_nodev", fd >= 0 && fstatfs(fd, &mut sf) == 0 && sf.f_flags & 6 == 6,
              "fstatfs f_flags lacks ST_NOSUID|ST_NODEV");
        if fd >= 0 { close(fd); }
    }
    check("tmpfs_nosuid_nodev_listed", mounts_has_opt(mps, b"nosuid") && mounts_has_opt(mps, b"nodev"),
          "/proc/mounts lacks nosuid/nodev");
    check("tmpfs_mount_noexec", mount(tm, mp.as_ptr(), tm, MS_NOEXEC, z) == 0, "mount -t tmpfs -o noexec failed");
    check("tmpfs_noexec_exec_eacces", exec_errno(bin.p()) == 42, "execve on a noexec tmpfs was not EACCES");
    {
        let mut sf = Statfs::new(); let fd = open(bin.p(), O_RDONLY);
        check("tmpfs_statfs_noexec", statfs(mp.as_ptr(), &mut sf) == 0 && sf.f_flags & 8 != 0 && sf.f_flags & 2 != 0,
              "statfs f_flags lacks ST_NOEXEC or ST_NOSUID");
        check("tmpfs_fstatfs_noexec", fd >= 0 && fstatfs(fd, &mut sf) == 0 && sf.f_flags & 8 != 0,
              "fstatfs f_flags lacks ST_NOEXEC");
        let np = core::ptr::null_mut();
        let mut m = mmap(np, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
        let ok = m == MAP_FAILED && errno() == EPERM;
        check("tmpfs_noexec_mmap_private_eperm", ok, "PROT_EXEC MAP_PRIVATE not EPERM");
        m = mmap(np, 4096, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
        let ok = m == MAP_FAILED && errno() == EPERM;
        check("tmpfs_noexec_mmap_shared_eperm", ok, "PROT_EXEC MAP_SHARED not EPERM");
        m = mmap(np, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
        check("tmpfs_noexec_mmap_read_ok", m != MAP_FAILED, "PROT_READ mapping refused on noexec");
        if m != MAP_FAILED {
            let ok = mprotect(m, 4096, PROT_READ | PROT_EXEC) != 0 && errno() == EACCES; // Linux: no VM_MAYEXEC
            check("tmpfs_noexec_mprotect_exec_eacces", ok, "mprotect +PROT_EXEC not EACCES");
            munmap(m, 4096);
        }
        let a = mmap(np, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        check("tmpfs_noexec_anon_exec_ok", a != MAP_FAILED, "anonymous PROT_EXEC refused");
        if a != MAP_FAILED { munmap(a, 4096); }
        if fd >= 0 { close(fd); }
    }
    check("tmpfs_noexec_listed", mounts_has_opt(mps, b"noexec") && mounts_has_opt(mps, b"nosuid"),
          "/proc/mounts options wrong after mount -o noexec");
    {   // Linux: tmpfs mounts on any directory (an old LeandrOS limit made it EINVAL off the usual roots).
        let elsewhere = bf!(96, "/var/tmp/privtest-tm.{}", getpid());
        let mut e = 0;
        let mk = mkdir(elsewhere.p(), 0o755);
        let mo = if mk == 0 { mount(tm, elsewhere.p(), tm, 0, z) } else { -1 };
        if mo != 0 { e = errno(); }
        check("tmpfs_mount_elsewhere_ok", mk == 0 && mo == 0, "tmpfs mount on an ordinary directory failed");
        if mo != 0 && mk == 0 { out!("   tmpfs_mount_elsewhere errno {}\n", e); }
        if mo == 0 { umount(elsewhere.p()); }
        if mk == 0 { rmdir(elsewhere.p()); }
    }
    check("tmpfs_remount_clears_flags", mount(core::ptr::null(), mp.as_ptr(), core::ptr::null(), MS_REMOUNT, z) == 0 && !mounts_has_opt(mps, b"noexec")
          && mounts_has_opt(mps, b"nosuid"), "remount without flags kept noexec, or cleared nosuid");
    {
        let fd = open(bin.p(), O_RDONLY);
        let m = mmap(core::ptr::null_mut(), 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
        check("tmpfs_mmap_exec_after_clear", m != MAP_FAILED, "PROT_EXEC mmap refused after the flags were cleared");
        if m != MAP_FAILED { munmap(m, 4096); }
        if fd >= 0 { close(fd); }
    }
    check("tmpfs_exec_after_clear", exec_ids(bin.p(), true, false, false, plain.s()) == 0, "not run, or set-user-ID honoured, after the flags were cleared");
    unlink(bin.p());
}

// ── nosuid mounts ────────────────────────────────────────────────────────────
// exec ignores set-ID bits on an MS_NOSUID mount (Linux mnt_may_suid), and
// /proc/mounts says so. A bind mount gets nosuid by remount (as on Linux);
// a second, read-only mount of the root f2fs volume takes MS_NOSUID directly.
unsafe fn root_nosuid_cases() {
    let (uu, gg) = (u(), g());
    let w = want_suid(uu, gg);       // setuid honoured
    let plain = want_plain(uu, gg);  // ignored
    let pid = getpid();
    let bin = bf!(96, "/var/tmp/privtest-ns.{}", pid);
    let mp = bf!(96, "/var/tmp/privtest-nsb.{}", pid);
    if !copy_self(bin.p(), 0o4755) { skip("nosuid_bind", "cannot copy the binary"); unlink(bin.p()); return; }
    let fd = open(mp.p(), O_CREAT | O_WRONLY, 0o755u32);
    if fd >= 0 { close(fd); }
    let z = core::ptr::null();
    if mount(bin.p(), mp.p(), core::ptr::null(), MS_BIND, z) != 0 {
        skip("nosuid_bind", "bind mount failed");
    } else {
        let ok = mount(core::ptr::null(), mp.p(), core::ptr::null(), MS_REMOUNT | MS_BIND | MS_NOSUID, z) == 0;
        check("nosuid_bind_remount", ok, "remount,bind,nosuid failed");
        check("nosuid_bind_exec_ignores_setuid", exec_ids(mp.p(), true, false, false, plain.s()) == 0, "set-user-ID honoured on a nosuid mount");
        check("nosuid_bind_listed", mounts_has_opt(mp.bytes(), b"nosuid"), "/proc/mounts lacks nosuid");
        umount(mp.p());
    }
    unlink(mp.p());

    // The root's f2fs device mounted again (no extra disk needed). Like Linux, a second mount of a mounted device shares
    // the instance and must have the root's read-only state (the opposite one is EBUSY): mrd = that state.
    let mut dev = Buf::<256>::new();
    let mut mrd = 0u64;
    {
        static mut MB: [u8; 32768] = [0; 32768];
        let mb = &mut *core::ptr::addr_of_mut!(MB);
        let n = slurp(b"/proc/mounts\0".as_ptr(), mb);
        for line in mb[..n].split(|&c| c == b'\n') {
            if let Some((d, m, t, o)) = mount_fields(line) {
                if m == b"/" && t == b"f2fs" {
                    dev = Buf::new();
                    for &ch in d.iter().take(255) { dev.b[dev.n] = ch; dev.n += 1; }
                    mrd = if o.starts_with(b"ro,") || o == b"ro" { MS_RDONLY } else { 0 };
                }
            }
        }
    }
    let rbin = bf!(96, "/privtest-ns.{}", pid);
    let mnt = bf!(96, "/var/tmp/privtest-nsm.{}", pid);
    let inner = bf!(200, "{}{}", mnt.s(), rbin.s());
    if dev.n == 0 || access(dev.p(), F_OK) < 0 { skip("nosuid_mount", "root is not an f2fs block device"); unlink(bin.p()); return; }
    if !copy_self(rbin.p(), 0o4755) { skip("nosuid_mount", "cannot copy to /"); unlink(rbin.p()); unlink(bin.p()); return; }
    sync();
    mkdir(mnt.p(), 0o755);
    let f2 = b"f2fs\0".as_ptr();
    if mount(dev.p(), mnt.p(), f2, mrd, z) == 0 {
        check("suid_mount_exec_honours_setuid", exec_ids(inner.p(), true, false, false, w.s()) == 0, "control: set-user-ID not honoured");
        check("suid_mount_not_listed_nosuid", !mounts_has_opt(mnt.bytes(), b"nosuid"), "/proc/mounts says nosuid");
        umount(mnt.p());
    } else { skip("suid_mount_exec_honours_setuid", "mount failed"); }
    if mount(dev.p(), mnt.p(), f2, mrd | MS_NOSUID, z) == 0 {
        check("nosuid_mount_exec_ignores_setuid", exec_ids(inner.p(), true, false, false, plain.s()) == 0, "set-user-ID honoured on a nosuid mount");
        check("nosuid_mount_listed", mounts_has_opt(mnt.bytes(), b"nosuid"), "/proc/mounts lacks nosuid");
        umount(mnt.p());
    } else { check("nosuid_mount", false, "mount -o nosuid on the root device failed"); }
    rmdir(mnt.p());
    unlink(rbin.p());
    unlink(bin.p());
}

// ── pidfd_getfd: the ptrace-attach check ─────────────────────────────────────
// PTRACE_MODE_ATTACH_REALCREDS: the caller's real uid/gid must be every one
// of the target's real/effective/saved ids, and the target dumpable. Same
// real uid alone (a set-user-ID program the user started) is not enough.
const TARGET_FD: i32 = 40;
const F_SETFD: i32 = 2;
const FD_CLOEXEC: i32 = 1;
unsafe fn spawn_target(mode: i32) -> pid_t {
    let (uu, gg) = (u(), g());
    let mut fds = [0i32; 2];
    let mut ch = 0u8;
    if pipe(fds.as_mut_ptr()) < 0 { return -1; }
    let p = fork();
    if p == 0 {
        close(fds[0]);
        let mut ok = true;
        if mode == 1 { ok = setgroups(0, core::ptr::null()) == 0 && setresgid(gg, gg, gg) == 0 && setresuid(uu, 0, 0) == 0; }
        if mode >= 2 { ok = drop_to(uu, gg) == 0; }
        if mode == 2 { ok = ok && prctl(PR_SET_DUMPABLE, 1usize, 0usize, 0usize, 0usize) == 0; }
        if mode == 3 { ok = ok && prctl(PR_SET_DUMPABLE, 0usize, 0usize, 0usize, 0usize) == 0; }
        // mode 4: dropped ids only, which alone makes it non-dumpable.
        if mode == 4 { ok = ok && prctl(PR_GET_DUMPABLE, 0usize, 0usize, 0usize, 0usize) == 0; }
        // The descriptor the attacker asks for: a pipe end at a fixed number.
        let mut pp = [0i32; 2];
        ok = ok && pipe(pp.as_mut_ptr()) == 0 && dup2(pp[0], TARGET_FD) == TARGET_FD;
        write(fds[1], if ok { b"y".as_ptr() } else { b"n".as_ptr() } as *const c_void, 1);
        close(fds[1]);
        loop { pause(); }
    }
    close(fds[1]);
    if p > 0 { read(fds[0], &mut ch as *mut u8 as *mut c_void, 1); }
    close(fds[0]);
    if ch != b'y' { if p > 0 { reap(p); } return -1; }
    p
}
unsafe fn getfd_of(t: pid_t) -> i64 {
    let pfd = sc!(SYS_PIDFD_OPEN, t, 0);
    if pfd < 0 { return -1; }
    let r = sc!(SYS_PIDFD_GETFD, pfd, TARGET_FD, 0);
    let e = errno();
    if r >= 0 { close(r as i32); }
    close(pfd as i32);
    set_errno(e);
    r
}
unsafe fn getfd_as_user(a: *mut c_void) {
    let t = &*(a as *const [pid_t; 5]);
    if drop_to(u(), g()) != 0 { check("pidfd_getfd_drop", false, "drop failed"); return; }
    expect("pidfd_getfd_setuid_target_eperm", getfd_of(t[1]), EPERM);
    expect("pidfd_getfd_same_user_ok", getfd_of(t[2]), 0);
    expect("pidfd_getfd_undumpable_eperm", getfd_of(t[3]), EPERM);
    expect("pidfd_getfd_after_id_change_eperm", getfd_of(t[4]), EPERM);
    expect("pidfd_getfd_root_target_eperm", getfd_of(getppid()), EPERM);
}
unsafe fn root_pidfd_getfd_cases() {
    let mut t = [0 as pid_t; 5];
    let mut ok = true;
    for m in 1..=4 { t[m] = spawn_target(m as i32); if t[m] <= 0 { ok = false; } }
    check("dumpable_cleared_by_id_change", t[4] > 0, "PR_GET_DUMPABLE not 0 after dropping ids");
    expect("prctl_set_dumpable_2_einval", prctl(PR_SET_DUMPABLE, 2usize, 0usize, 0usize, 0usize) as i64, EINVAL);
    if ok { add_fail(in_child(getfd_as_user, &mut t as *mut [pid_t; 5] as *mut c_void)); }
    else { skip("pidfd_getfd", "target setup failed"); }
    for m in 1..=4 { if t[m] > 0 { reap(t[m]); } }
}

// ── One rule for looking into another process ────────────────────────────────
// ptrace_may_access, over all ways in: files and links of /proc/<pid>, pidfd_getfd, get_robust_list. Equal ids are not
// enough: the target must be dumpable, and have no capability and no user namespace that the caller doesn't.
const CAP_DAC_OVERRIDE: u32 = 1;
const CAP_NET_RAW: u32 = 13;
const CAP_SYS_PTRACE: u32 = 19;
const CAP_SYS_RESOURCE: u32 = 24;
const CLONE_NEWUSER: i64 = 0x1000_0000;
const PR_SET_KEEPCAPS: i32 = 8;
/// Exactly the capabilities `mask` (permitted and effective).
unsafe fn only_caps(mask: u32) -> bool {
    let mut hdr = CapHdr { version: 0x20080522, pid: 0 };
    let mut data = [CapData { eff: 0, perm: 0, inh: 0 }; 2];
    data[0].eff = mask; data[0].perm = mask;
    sc!(SYS_CAPSET, &mut hdr as *mut CapHdr, data.as_mut_ptr()) == 0
}
/// A process of the test user with TARGET_FD open. 0: an ordinary one; 1: not dumpable; 2: with CAP_NET_RAW; 3: in a user
/// namespace of its own.
unsafe fn spawn_access_target(kind: i32) -> pid_t {
    let mut fds = [0i32; 2];
    let mut ch = 0u8;
    if pipe(fds.as_mut_ptr()) < 0 { return -1; }
    let p = fork();
    if p == 0 {
        close(fds[0]);
        let mut ok = true;
        if kind == 2 { ok = prctl(PR_SET_KEEPCAPS, 1usize, 0usize, 0usize, 0usize) == 0; }
        ok = ok && drop_to(u(), g()) == 0;
        if kind == 2 { ok = ok && only_caps(1 << CAP_NET_RAW); }
        ok = ok && prctl(PR_SET_DUMPABLE, (kind != 1) as usize, 0usize, 0usize, 0usize) == 0;
        if kind == 3 { ok = ok && sc!(SYS_UNSHARE, CLONE_NEWUSER) == 0; }
        let mut pp = [0i32; 2];
        ok = ok && pipe(pp.as_mut_ptr()) == 0 && dup2(pp[0], TARGET_FD) == TARGET_FD;
        write(fds[1], if ok { b"y".as_ptr() } else { b"n".as_ptr() } as *const c_void, 1);
        close(fds[1]);
        loop { pause(); }
    }
    close(fds[1]);
    if p > 0 { read(fds[0], &mut ch as *mut u8 as *mut c_void, 1); }
    close(fds[0]);
    if ch != b'y' { if p > 0 { reap(p); } return -1; }
    p
}
/// Every way into `t`: all of them work, or all are refused, /proc with EACCES and the system calls with EPERM.
unsafe fn ways_in(what: &str, t: pid_t, allowed: bool) {
    let (file, call) = if allowed { (0, 0) } else { (EACCES, EPERM) };
    let mut link = [0u8; 64];
    let env = open(bf!(64, "/proc/{}/environ", t).p(), O_RDONLY);
    expect(bf!(64, "access_{}_environ", what).s(), env as i64, file);
    if env >= 0 { close(env); }
    let maps = open(bf!(64, "/proc/{}/maps", t).p(), O_RDONLY);
    expect(bf!(64, "access_{}_maps", what).s(), maps as i64, file);
    if maps >= 0 { close(maps); }
    for name in ["exe", "ns/net", "ns/user"] {
        let r = readlink(bf!(64, "/proc/{}/{}", t, name).p(), link.as_mut_ptr(), link.len());
        expect(bf!(64, "access_{}_link_{}", what, name).s(), r as i64, file);
    }
    let r = readlink(bf!(64, "/proc/{}/fd/{}", t, TARGET_FD).p(), link.as_mut_ptr(), link.len());
    expect(bf!(64, "access_{}_link_fd", what).s(), r as i64, file);
    let (mut head, mut len) = (0usize, 0usize);
    expect(bf!(64, "access_{}_robust_list", what).s(),
           sc!(SYS_GET_ROBUST_LIST, t, &mut head as *mut usize, &mut len as *mut usize), call);
    expect(bf!(64, "access_{}_getfd", what).s(), getfd_of(t), call);
}
/// The list of descriptors has mode 0500 and no other rule: 0, or the errno of the open.
unsafe fn open_fd_list(t: pid_t) -> i64 {
    let fd = open(bf!(64, "/proc/{}/fd", t).p(), O_RDONLY);
    let e = errno();
    if fd >= 0 { close(fd); }
    set_errno(e);
    fd as i64
}
unsafe fn open_oom_adj(t: pid_t) -> i64 {
    let fd = open(bf!(64, "/proc/{}/oom_score_adj", t).p(), O_WRONLY);
    let e = errno();
    if fd >= 0 { close(fd); }
    set_errno(e);
    fd as i64
}
unsafe fn access_as_user(a: *mut c_void) {
    let t = &*(a as *const [pid_t; 4]);
    if drop_to(u(), g()) != 0 { check("access_drop", false, "drop failed"); return; }
    ways_in("same_user", t[0], true);
    ways_in("undumpable", t[1], false);
    ways_in("more_caps", t[2], false);
    // The user who made the namespace has every capability in it.
    ways_in("own_userns", t[3], true);
    expect("fd_list_same_user_ok", open_fd_list(t[0]), 0);
    expect("fd_list_undumpable_eacces", open_fd_list(t[1]), EACCES);
    expect("fd_list_more_caps_ok", open_fd_list(t[2]), 0);
    expect("oom_adj_same_user_ok", open_oom_adj(t[0]), 0);
    expect("oom_adj_undumpable_eacces", open_oom_adj(t[1]), EACCES);
}
unsafe fn access_from_userns(a: *mut c_void) {
    let t = &*(a as *const [pid_t; 4]);
    if drop_to(u(), g()) != 0 || sc!(SYS_UNSHARE, CLONE_NEWUSER) != 0 { check("access_userns", false, "setup failed"); return; }
    ways_in("from_userns", t[0], false);
}
unsafe fn access_with_ptrace_cap(a: *mut c_void) {
    let t = &*(a as *const [pid_t; 4]);
    // The second one for the file rights of root without capabilities on another user's files.
    if !only_caps(1 << CAP_SYS_PTRACE | 1 << CAP_DAC_OVERRIDE) { check("access_capset", false, "capset failed"); return; }
    ways_in("cap_undumpable", t[1], true);
    ways_in("cap_more_caps", t[2], true);
    let mut old = Rlimit { cur: 0, max: 0 };
    expect("prlimit_other_ptrace_cap_eperm", prlimit(t[0], RLIMIT_NOFILE, core::ptr::null(), &mut old) as i64, EPERM);
}
unsafe fn prlimit_with_resource_cap(a: *mut c_void) {
    let t = &*(a as *const [pid_t; 4]);
    if !only_caps(1 << CAP_SYS_RESOURCE) { check("access_capset", false, "capset failed"); return; }
    let mut old = Rlimit { cur: 0, max: 0 };
    expect("prlimit_other_resource_cap_ok", prlimit(t[0], RLIMIT_NOFILE, core::ptr::null(), &mut old) as i64, 0);
}
/// A page of memory behind this descriptor, which goes through every execve: the rounds the other process has looked, and whether
/// it has stopped.
const ROUNDS_FD: i32 = 41;
unsafe fn rounds() -> Option<&'static [AtomicU32; 2]> {
    let p = mmap(core::ptr::null_mut(), 4096, PROT_READ | PROT_WRITE, MAP_SHARED, ROUNDS_FD, 0);
    if p as isize == -1 { None } else { Some(&*(p as *const [AtomicU32; 2])) }
}
/// `privtest --exec-hidden N`: not dumpable, then with a close-on-exec TARGET_FD, then N-1 of itself. Nobody else may ever get
/// TARGET_FD: the image that has it is not dumpable, and the next one is, but does not have it.
///
/// An image is dumpable at its start. Whoever was allowed in then may still be on the way in when the same image has become not
/// dumpable and made its descriptor (on Linux too: only an execve waits for him). So the descriptor is made after the others
/// have ended a whole round that began later.
pub unsafe fn exec_hidden(left: *const u8) -> i32 {
    if prctl(PR_SET_DUMPABLE, 0usize, 0usize, 0usize, 0usize) != 0 { return 2; }
    let mut n = 0u32;
    let mut i = 0;
    while (*left.add(i)).is_ascii_digit() { n = n * 10 + (*left.add(i) - b'0') as u32; i += 1; }
    if n == 0 { return 0; }
    let Some(s) = rounds() else { return 7 };
    let from = s[0].load(Ordering::SeqCst);
    let mut ms = 0;
    while s[0].load(Ordering::SeqCst).wrapping_sub(from) < 2 && s[1].load(Ordering::SeqCst) == 0 {
        if ms == 60_000 { return 8; }
        usleep(if ms < 100 { 50 } else { 1000 });
        ms += 1;
    }
    let mut pp = [0i32; 2];
    if pipe(pp.as_mut_ptr()) != 0 || dup2(pp[0], TARGET_FD) != TARGET_FD { return 3; }
    for fd in [pp[0], pp[1], TARGET_FD] { if fcntl(fd, F_SETFD, FD_CLOEXEC) != 0 { return 4; } }
    // An empty list, whose address the next image doesn't have either: its own is null.
    static mut LIST: [usize; 3] = [0; 3];
    let list = &raw mut LIST;
    (*list)[0] = list as usize;
    if sc!(SYS_SET_ROBUST_LIST, list as usize, core::mem::size_of::<[usize; 3]>()) != 0 { return 6; }
    let mut me = [0u8; 256];
    crate::self_path(&mut me);
    let next = bf!(16, "{}", n - 1);
    let av = [b"privtest\0".as_ptr(), b"--exec-hidden\0".as_ptr(), next.p(), core::ptr::null()];
    execv(me.as_ptr(), av.as_ptr());
    5
}
unsafe fn look_during_exec(a: *mut c_void) {
    let t = *(a as *const pid_t);
    if drop_to(u(), g()) != 0 { check("access_drop", false, "drop failed"); return; }
    let Some(s) = rounds() else { check("exec_race_rounds", false, "no shared page"); return; };
    let (mut refused, mut got, mut links, mut lists, mut ended) = (0u32, 0u32, 0u32, 0u32, 0u32);
    let mut link = [0u8; 64];
    let path = bf!(64, "/proc/{}/fd/{}", t, TARGET_FD);
    loop {
        let r = getfd_of(t);
        let e = errno();
        if r >= 0 { got += 1; }
        if r < 0 && e == EPERM { refused += 1; ended = 0; } else { ended += 1; }
        // The end: no process, or (a zombie on some kernels) never again one that refuses.
        if r < 0 && e == ESRCH || ended > 50_000 { break; }
        if readlink(path.p(), link.as_mut_ptr(), link.len()) >= 0 { links += 1; }
        let (mut head, mut len) = (0usize, 0usize);
        if sc!(SYS_GET_ROBUST_LIST, t, &mut head as *mut usize, &mut len as *mut usize) == 0 && head != 0 { lists += 1; }
        s[0].fetch_add(1, Ordering::SeqCst);
    }
    out!("   refused {}, descriptors {}, links {}, robust lists {}\n", refused, got, links, lists);
    check("exec_race_looked", refused > 0, "the target was never seen while not dumpable");
    check("exec_race_no_descriptor", got == 0, "a descriptor of the image that is not dumpable came out");
    check("exec_race_no_robust_list", lists == 0, "the robust list of the image that is not dumpable was read");
    check("exec_race_no_link", links == 0, "a link of the image that is not dumpable was read");
}
unsafe fn root_exec_race_case() {
    let m = sc!(SYS_MEMFD_CREATE, b"rounds\0".as_ptr(), 0) as i32;
    if m < 0 || ftruncate(m, 4096) != 0 || dup2(m, ROUNDS_FD) != ROUNDS_FD { skip("exec_race", "no shared memory"); return; }
    close(m);
    let Some(s) = rounds() else { skip("exec_race", "no shared memory"); close(ROUNDS_FD); return; };
    let mut t = fork();
    if t == 0 {
        if drop_to(u(), g()) != 0 { _exit(6); }
        _exit(exec_hidden(b"300\0".as_ptr()));
    }
    if t < 0 { skip("exec_race", "fork failed"); close(ROUNDS_FD); return; }
    add_fail(in_child(look_during_exec, &mut t as *mut pid_t as *mut c_void));
    // However it ended: nobody waits for more rounds.
    s[1].store(1, Ordering::SeqCst);
    close(ROUNDS_FD);
    let mut st = 0;
    waitpid(t, &mut st, 0);
    check("exec_race_target_done", wifexited(st) && wexitstatus(st) == 0, "the chain of execs did not come to its end");
}
unsafe fn root_access_cases() {
    let mut t = [0 as pid_t; 4];
    for (k, p) in t.iter_mut().enumerate() { *p = spawn_access_target(k as i32); }
    let ok = t.iter().all(|&p| p > 0);
    check("access_targets", ok, "a target could not be set up");
    if ok {
        let a = &mut t as *mut [pid_t; 4] as *mut c_void;
        for f in [access_as_user as unsafe fn(*mut c_void), access_from_userns, access_with_ptrace_cap, prlimit_with_resource_cap] {
            add_fail(in_child(f, a));
        }
    }
    for p in t { if p > 0 { reap(p); } }
    root_exec_race_case();
}

// ── fsuid / fsgid ────────────────────────────────────────────────────────────
// setfsuid/setfsgid answer the previous filesystem id; file access and the
// owner of a new file follow the fs ids, not the effective ones.
unsafe fn status_fsuid() -> u32 {
    let mut buf = [0u8; 2048];
    let n = slurp(b"/proc/self/status\0".as_ptr(), &mut buf);
    let mut r = 0u32;
    for line in buf[..n].split(|&c| c == b'\n') {
        if let Some(rest) = line.strip_prefix(b"Uid:") {
            let f: [i64; 4] = {
                let mut v = [0i64; 4]; let mut it = rest.split(|&c| c == b' ' || c == b'\t').filter(|s| !s.is_empty());
                let mut ok = true;
                for x in v.iter_mut() { match it.next() { Some(s) => *x = parse_i64(s).0, None => ok = false } }
                if !ok { continue; }
                v
            };
            r = f[3] as u32;
        }
    }
    r
}
unsafe fn fsuid_root_child(a: *mut c_void) {
    let c = &*(a as *const Ctx);
    let (uu, gg) = (u(), g());
    let f = bf!(96, "/tmp/privtest-fs.{}", getpid());
    let mut st = Stat::new();
    check("setfsuid_returns_previous", setfsuid(uu) == 0, "setfsuid(U) did not answer 0");
    check("setfsuid_query", setfsuid(u32::MAX) == uu as i32, "setfsuid(-1) did not answer U");
    check("setfsgid_returns_previous", setfsgid(gg) == 0, "setfsgid(G) did not answer 0");
    check("setfsuid_keeps_euid", getuid() == 0 && geteuid() == 0, "real/effective uid changed");
    check("status_shows_fsuid", status_fsuid() == uu, "/proc/self/status fs uid is not U");
    let mut fd = open(c.rootsecret.as_ptr(), O_RDONLY);
    let ok = fd < 0 && errno() == EACCES;
    check("fsuid_used_for_access", ok, "root-only file opened with fsuid U");
    if fd >= 0 { close(fd); }
    fd = open(f.p(), O_CREAT | O_WRONLY | O_EXCL, 0o644u32);
    check("fsuid_owns_new_file", fd >= 0 && fstat(fd, &mut st) == 0 && st.uid() == uu && st.gid() == gg,
          "new file not owned by fsuid/fsgid");
    if fd >= 0 { close(fd); }
    unlink(f.p()); // sticky /tmp: still the owner (fsuid U)
    check("setfsuid_back_to_root", setfsuid(0) == uu as i32, "setfsuid(0) did not answer U");
    fd = open(c.rootsecret.as_ptr(), O_RDONLY);
    check("fsuid_root_access_again", fd >= 0, "fsuid 0 cannot open the root-only file");
    if fd >= 0 { close(fd); }
    // fsuid follows every euid change.
    if setresuid(u32::MAX, uu, u32::MAX) == 0 {
        check("fsuid_follows_euid", setfsuid(u32::MAX) == uu as i32, "fsuid did not follow seteuid");
        setresuid(u32::MAX, 0, u32::MAX);
        check("fsuid_follows_euid_back", setfsuid(u32::MAX) == 0, "fsuid did not follow seteuid(0)");
    }
}
unsafe fn fsuid_user_child(_a: *mut c_void) {
    let (uu, gg) = (u(), g());
    if drop_to(uu, gg) != 0 { check("fsuid_drop", false, "drop failed"); return; }
    check("setfsuid_user_refused", setfsuid(0) == uu as i32 && setfsuid(u32::MAX) == uu as i32, "unprivileged setfsuid(0) took effect");
    check("setfsgid_user_refused", setfsgid(0) == gg as i32 && setfsgid(u32::MAX) == gg as i32, "unprivileged setfsgid(0) took effect");
}
/// What a thread is to do: take these filesystem ids, then make a pipe.
struct PipeMaker { uid: u32, gid: u32, fds: [i32; 2] }
extern "C" fn pipe_maker(a: *mut c_void) -> *mut c_void {
    unsafe {
        let m = &mut *(a as *mut PipeMaker);
        setfsgid(m.gid);
        setfsuid(m.uid);
        if pipe(m.fds.as_mut_ptr()) != 0 { m.fds = [-1; 2]; }
    }
    core::ptr::null_mut()
}
/// Do both ends of the pipe belong to `uid` and `gid`? Closes them.
unsafe fn pipe_owned_by(fds: [i32; 2], uid: u32, gid: u32) -> bool {
    let mut ok = true;
    for fd in fds {
        let mut st = Stat::new();
        ok &= fd >= 0 && fstat(fd, &mut st) == 0 && st.uid() == uid && st.gid() == gid;
        if fd >= 0 { close(fd); }
    }
    ok
}
// A pipe belongs to the filesystem ids of the thread that makes it, not to those of the thread group's leader.
unsafe fn fsuid_pipe_child(_a: *mut c_void) {
    extern "C" {
        fn pthread_create(t: *mut usize, attr: *const c_void, f: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> i32;
        fn pthread_join(t: usize, ret: *mut *mut c_void) -> i32;
    }
    let (uu, gg) = (u(), g());
    let by_thread = |uid, gid| {
        let mut m = PipeMaker { uid, gid, fds: [-1; 2] };
        let mut t = 0usize;
        let ran = pthread_create(&mut t, core::ptr::null(), pipe_maker, &mut m as *mut PipeMaker as *mut c_void) == 0
            && pthread_join(t, core::ptr::null_mut()) == 0;
        if ran { m.fds } else { [-1; 2] }
    };
    let mut own = [-1i32; 2];
    check("pipe_of_thread_with_own_fsuid", pipe_owned_by(by_thread(uu, gg), uu, gg), "not owned by the thread's fsuid/fsgid");
    check("pipe_of_leader_beside_it", pipe(own.as_mut_ptr()) == 0 && pipe_owned_by(own, 0, 0), "not owned by the leader's ids");
    setfsgid(gg);
    setfsuid(uu);
    check("pipe_of_root_thread", pipe_owned_by(by_thread(0, 0), 0, 0), "not owned by the thread's fsuid/fsgid");
    own = [-1; 2];
    check("pipe_of_leader_with_own_fsuid", pipe(own.as_mut_ptr()) == 0 && pipe_owned_by(own, uu, gg), "not owned by the leader's fsuid/fsgid");
}
unsafe fn root_fsuid_cases(c: &mut Ctx) {
    add_fail(in_child(fsuid_root_child, c as *mut Ctx as *mut c_void));
    add_fail(in_child(fsuid_user_child, core::ptr::null_mut()));
    add_fail(in_child(fsuid_pipe_child, core::ptr::null_mut()));
}

/// The root-mode run; returns the failure count.
pub unsafe fn root_main(c: &mut Ctx) -> i32 {
    let mut fails = 0;
    signal(SIGUSR1, SIG_IGN); // kill(-pgrp) cases must not hit us
    c.victim = spawn_sleeper(false);
    c.victim_pg = spawn_sleeper(true);
    let pid = getpid();
    let rf = bf!(64, "/tmp/privtest.{}.root", pid);
    let rs = bf!(64, "/tmp/privtest.{}.secret", pid);
    c.rootfile[..rf.n + 1].copy_from_slice(&rf.b[..rf.n + 1]);
    c.rootsecret[..rs.n + 1].copy_from_slice(&rs.b[..rs.n + 1]);
    let mut fd = open(c.rootfile.as_ptr(), O_CREAT | O_WRONLY | O_TRUNC, 0o644u32);
    if fd >= 0 { close(fd); }
    chmod(c.rootfile.as_ptr(), 0o644);
    fd = open(c.rootsecret.as_ptr(), O_CREAT | O_WRONLY | O_TRUNC, 0o600u32);
    if fd >= 0 { close(fd); }
    if on_leandros() {
        c.rootport = sc!(LOS_PORT_CREATE);
        if c.rootport < 0 { c.rootport = 0; }
    }
    usleep(50000);
    root_cases(c);
    crate::root_access_cases();
    root_setid_exec_cases();
    root_setid_write_cases();
    root_setid_chown_cases();
    root_nosuid_cases();
    root_sgid_chmod_cases();
    root_tmpfs_flag_cases();
    root_pidfd_getfd_cases();
    root_access_cases();
    root_fsuid_cases(c);
    crate::hardening::root_hardening_cases();
    crate::sticky::root_sticky_cases();
    add_fail(in_child(crate::rlimits::root_fsize_cwd, core::ptr::null_mut()));
    fails += in_child(drop_and_run, c as *mut Ctx as *mut c_void);
    let mut pa = PgArg { pg: c.victim_pg, root_member: c.victim_pg };
    fails += in_child(mixed_pgrp_case, &mut pa as *mut PgArg as *mut c_void);
    let mut vm = c.victim;
    fails += in_child(kill_all_case, &mut vm as *mut pid_t as *mut c_void);
    check("victim_survived_all", child_alive(c.victim) && child_alive(c.victim_pg), "root victim died");
    fails += nfail();
    reap(c.victim); reap(c.victim_pg);
    unlink(c.rootfile.as_ptr()); unlink(c.rootsecret.as_ptr());
    fails
}
