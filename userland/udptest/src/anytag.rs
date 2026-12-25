//! A wildcard UDP server parks with a keyed poll mask (lane udpanytag).
//!
//! Firefox's QUIC socket is bound to 0.0.0.0:0, which the net server turns into a wildcard server with a socket on
//! every stack. Its poll answer used to carry no tag, so the kernel parked the whole pollfd set with a broadcast mask
//! (all ones) and every AF_UNIX message in the system woke it.
//!
//! udp_any_poll_tag: a thread polls {0.0.0.0:0 UDP socket, a pipe} for POLLIN with a long timeout. While it is parked:
//!   - its /proc/sysstat `w` line poll mask is not all ones;
//!   - AF_UNIX traffic between two other sockets does not wake it (its `pwakes` column, the last one, barely moves);
//!   - a datagram to 127.0.0.1:<port> (and, with a default route, to the NIC address: another stack's mirror, checked
//!     only when such a self-send is delivered at all) wakes it promptly with POLLIN.
//! Skipped without /proc/sysstat (a host kernel).

use crate::sys::*;
use crate::udp2::nic_addr;
use libc::{AF_INET, MSG_DONTWAIT, POLLIN, SOCK_DGRAM};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicI32, AtomicI64, Ordering::SeqCst};
use std::sync::Arc;

#[derive(Default)]
struct Sysw { found: bool, state: u8, mask: u64, pwakes: u64 }

/// The kernel writes these with 0x.
fn hex(s: &str) -> Result<u64, std::num::ParseIntError> { u64::from_str_radix(s.trim_start_matches("0x"), 16) }

/// The `w` line of task `tid`: `w tid tgid state sc port listen poll_mask in_sc_ns pwakes`.
fn sysstat_w(tid: i64) -> Sysw {
    // /proc/sysstat passes 256 KiB on a long-lived system
    let mut buf = Vec::new();
    let Ok(f) = std::fs::File::open("/proc/sysstat") else { return Sysw::default() };
    f.take((4 << 20) - 1).read_to_end(&mut buf).ok();
    let text = String::from_utf8_lossy(&buf);
    for line in text.split('\n') {
        if !line.starts_with("w ") { continue; }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 { continue; }
        let (Ok(t), Ok(_tg), Some(st), Ok(_sc), Ok(_port), Ok(_lis), Ok(mask), Ok(_insc), Ok(pw)) = (
            f[1].parse::<i64>(), f[2].parse::<i64>(), f[3].bytes().next(), f[4].parse::<i64>(),
            hex(f[5]), f[6].parse::<i64>(), hex(f[7]),
            f[8].parse::<u64>(), f[9].parse::<u64>()) else { continue };
        if t == tid { return Sysw { found: true, state: st, mask, pwakes: pw }; }
    }
    Sysw::default()
}

#[derive(Default)]
struct AnyPoll { tid: AtomicI64, done: AtomicBool, rc: AtomicI32, udp_rev: AtomicI16, woke_ms: AtomicI64 }

/// One round: park the poller, check mask + AF_UNIX quiet, then wake it with a datagram to `to_ip`. Returns false on
/// success, else reports and returns true.
fn anytag_round(n: &str, udp: c_int, port: u16, to_ip: &str, may_drop: bool) -> bool {
    let (mut pp, mut us) = ([0 as c_int; 2], [0 as c_int; 2]);
    if unsafe { libc::pipe(pp.as_mut_ptr()) } < 0 || unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, us.as_mut_ptr()) } < 0 {
        fail!(n, "pipe/socketpair");
        return true;
    }
    let a = Arc::new(AnyPoll::default());
    let th = {
        let a = a.clone();
        let prd = pp[0];
        std::thread::spawn(move || {
            a.tid.store(unsafe { libc::syscall(libc::SYS_gettid) } as i64, SeqCst);
            let mut f = [libc::pollfd { fd: udp, events: POLLIN, revents: 0 }, libc::pollfd { fd: prd, events: POLLIN, revents: 0 }];
            a.rc.store(unsafe { libc::poll(f.as_mut_ptr(), 2, 8000) }, SeqCst);
            a.woke_ms.store(now_ms(), SeqCst);
            a.udp_rev.store(f[0].revents, SeqCst);
            a.done.store(true, SeqCst);
        })
    };
    let (mut bad, mut dropped) = (false, false);
    let mut w = Sysw::default();
    // Parked: sleeping with a non-zero mask (up to 2 s).
    for _ in 0..200 {
        if a.tid.load(SeqCst) != 0 {
            w = sysstat_w(a.tid.load(SeqCst));
            if w.found && w.state == b'S' && w.mask != 0 { break; }
        }
        msleep(10);
    }
    if !w.found || w.state != b'S' || w.mask == 0 {
        fail!(n, "poller never parked (found {} state {} mask {:x})", w.found as i32, if w.state != 0 { w.state as char } else { '?' }, w.mask);
        bad = true;
    } else if w.mask == !0u64 {
        fail!(n, "parked with the broadcast mask (all ones)");
        bad = true;
    }
    // Unrelated AF_UNIX traffic: 300 round trips, each a keyed data wake.
    let p0 = w.pwakes;
    let mut c = [b'x'];
    for _ in 0..300 {
        if bad { break; }
        if write_fd(us[0], &c) != 1 || read_fd(us[1], &mut c) != 1 { fail!(n, "AF_UNIX io"); bad = true; }
    }
    if !bad {
        let w1 = sysstat_w(a.tid.load(SeqCst));
        let dw = w1.pwakes.wrapping_sub(p0);
        if a.done.load(SeqCst) {
            fail!(n, "poll returned on AF_UNIX traffic (rc {})", a.rc.load(SeqCst)); bad = true;
        } else if !w1.found || dw > 10 {
            fail!(n, "AF_UNIX traffic woke the poller {} times", dw); bad = true;
        }
    }
    // A datagram wakes it.
    let to = sin4(to_ip, port);
    let tx = socket(AF_INET, SOCK_DGRAM, 0);
    let t0 = now_ms();
    if tx < 0 || send_to(tx, b"q", &to) != 1 {
        if !bad { fail!(n, "sendto {}: errno {}", to_ip, errno()); }
        bad = true;
    }
    for _ in 0..300 { if a.done.load(SeqCst) { break; } msleep(10); }
    if !a.done.load(SeqCst) {
        let rd = wait_ev(udp, POLLIN, 0);
        if !bad && may_drop && rd == 0 {
            // Never delivered (a send to this host's own NIC address leaves through that stack and is not looped
            // back): no wake to test.
            println!("{n}: note: datagram to {to_ip} not delivered, NIC half not checked");
            dropped = true;
        } else {
            if !bad { fail!(n, "datagram to {} did not wake the poll within 3 s (readable now: {:#x})", to_ip, rd); }
            bad = true;
        }
        write_fd(pp[1], b"z"); // release the poller
    }
    th.join().ok();
    let (rc, rev) = (a.rc.load(SeqCst), a.udp_rev.load(SeqCst));
    if !bad && !dropped && (rc != 1 || rev & POLLIN == 0) {
        fail!(n, "poll rc {} udp revents {:#x}", rc, rev); bad = true;
    } else if !bad && !dropped && a.woke_ms.load(SeqCst) - t0 > 1000 {
        fail!(n, "woke {} ms after the datagram", a.woke_ms.load(SeqCst) - t0); bad = true;
    }
    let mut b = [0u8; 8];
    while recv(udp, &mut b, MSG_DONTWAIT) > 0 {}
    if tx >= 0 { close(tx); }
    for fd in [pp[0], pp[1], us[0], us[1]] { close(fd); }
    bad
}

pub fn udp_any_poll_tag() {
    let n = "udp_any_poll_tag";
    if skipped(n) { return; }
    // open, not access(): /proc/sysstat exists only as an open() snapshot.
    let sfd = open("/proc/sysstat", libc::O_RDONLY);
    if sfd < 0 { skip(n, "(no /proc/sysstat)"); return; }
    close(sfd);
    let mut me = zeroed();
    let udp = udp_bound("0.0.0.0", 0, Some(&mut me));
    if udp < 0 { fail!(n, "bind 0.0.0.0:0"); return; }
    let port = port_of(&me);
    let mut bad = anytag_round(n, udp, port, "127.0.0.1", false);
    if !bad { if let Some(ip) = nic_addr() { bad = anytag_round(n, udp, port, &ip, true); } }
    close(udp);
    if !bad { pass(n); }
}
