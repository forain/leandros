//! WAIT_VBLANK / DRM_VBLANK_EVENT checks (lane vblcore), shared by drmsmoke
//! (virtio-gpu: the DRM core's 60 Hz timer source) and i915test (the fake
//! device: the same timer source; the laptop: the display interrupt).
//!
//! `run(path)` is the functional suite (relative / absolute / NEXTONMISS,
//! EVENT, the 16-per-open cap, the 3 s timeout, EINTR, release on close);
//! `rate(path, n)` is `vblrate`: n chained relative-1 events plus a blocking
//! wake-latency pass, with the interval statistics. Only `core` is used.

#![allow(dead_code)]

use core::ffi::{c_int, c_ulong, c_void};

#[repr(C)]
struct PollFd { fd: c_int, events: i16, revents: i16 }
#[repr(C)]
#[derive(Default)]
struct Timespec { tv_sec: i64, tv_nsec: i64 }
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct WaitVbl { typ: u32, seq: u32, tv_sec: i64, tv_usec: i64 }

extern "C" {
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, n: u64, ms: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn open(path: *const u8, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn fork() -> c_int;
    fn waitpid(pid: c_int, st: *mut c_int, opt: c_int) -> c_int;
    fn _exit(c: c_int) -> !;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn getpid() -> c_int;
    fn signal(sig: c_int, h: usize) -> usize;
    fn clock_gettime(clk: c_int, ts: *mut Timespec) -> c_int;
    fn __errno_location() -> *mut c_int;
}

const WAIT_VBLANK: c_ulong = 0xC018_643A;
const REL: u32 = 1;
const EVENT: u32 = 0x0400_0000;
const NEXTONMISS: u32 = 0x1000_0000;
const SECONDARY: u32 = 0x2000_0000;
const SIGNAL: u32 = 0x4000_0000;
const EINVAL: i32 = 22;
const EBUSY: i32 = 16;
const ENOMEM: i32 = 12;
const EINTR: i32 = 4;

fn out(b: &[u8]) { unsafe { write(1, b.as_ptr() as *const c_void, b.len()); } }
fn num(mut v: u64) {
    let mut b = [0u8; 20];
    let mut i = b.len();
    if v == 0 { out(b"0"); return; }
    while v > 0 { i -= 1; b[i] = b'0' + (v % 10) as u8; v /= 10; }
    out(&b[i..]);
}
fn kv(k: &[u8], v: u64) { out(b" "); out(k); out(b"="); num(v); }

fn report(name: &[u8], ok: bool, fails: &mut u32) {
    let mut l = [0u8; 120];
    let n = name.len().min(100);
    l[..n].copy_from_slice(&name[..n]);
    let s: &[u8] = if ok { b": PASS\n" } else { b": FAIL\n" };
    l[n..n + 7].copy_from_slice(s);
    out(&l[..n + 7]);
    if !ok { *fails += 1; }
}

/// Import a sync file into a fresh syncobj: (handle, errno); handle 0 on failure.
fn syncobj_import(fd: c_int, sync_fd: c_int) -> (u32, c_int) {
    unsafe {
        let mut c = [0u32; 2];
        if ioctl(fd, 0xC008_64BF as c_ulong, c.as_mut_ptr()) != 0 { return (0, *__errno_location()); }
        let mut h = [c[0], 1u32 /* IMPORT_SYNC_FILE */, sync_fd as u32, 0u32];
        if ioctl(fd, 0xC010_64C2 as c_ulong, h.as_mut_ptr()) != 0 { return (0, *__errno_location()); }
        (c[0], 0)
    }
}

/// Syncobj wait with a relative timeout in ms (0 = poll): 0 signalled, else errno (62 = ETIME).
fn syncobj_wait(fd: c_int, handle: u32, ms: u64) -> c_int {
    unsafe {
        let hs = [handle];
        let mut raw = [0u8; 32];
        raw[0..8].copy_from_slice(&(hs.as_ptr() as u64).to_ne_bytes());
        raw[8..16].copy_from_slice(&(if ms == 0 { 0 } else { mono_ns() + ms * 1_000_000 }).to_ne_bytes());
        raw[16..20].copy_from_slice(&1u32.to_ne_bytes());
        if ioctl(fd, 0xC020_64C3 as c_ulong, raw.as_mut_ptr()) == 0 { 0 } else { *__errno_location() }
    }
}

fn mono_ns() -> u64 {
    let mut ts = Timespec::default();
    unsafe { clock_gettime(1, &mut ts); }
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}
fn mono_ms() -> u64 { mono_ns() / 1_000_000 }

fn vbl(fd: c_int, typ: u32, seq: u32, sig: i64) -> Result<WaitVbl, i32> {
    let mut v = WaitVbl { typ, seq, tv_sec: sig, tv_usec: 0 };
    if unsafe { ioctl(fd, WAIT_VBLANK, &mut v as *mut WaitVbl) } == 0 { Ok(v) } else { Err(unsafe { *__errno_location() }) }
}

/// One drm_event_vblank: (type, user_data, ts in us, sequence).
fn read_ev(fd: c_int, ms: i32) -> Option<(u32, u64, u64, u32)> {
    let mut p = PollFd { fd, events: 1, revents: 0 };
    if unsafe { poll(&mut p, 1, ms) } <= 0 { return None; }
    let mut b = [0u8; 32];
    if unsafe { read(fd, b.as_mut_ptr() as *mut c_void, 32) } != 32 { return None; }
    let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let ud = u64::from(u32_at(8)) | u64::from(u32_at(12)) << 32;
    Some((u32_at(0), ud, u32_at(16) as u64 * 1_000_000 + u32_at(20) as u64, u32_at(24)))
}

fn readable_now(fd: c_int, ms: i32) -> bool {
    let mut p = PollFd { fd, events: 1, revents: 0 };
    unsafe { poll(&mut p, 1, ms) > 0 }
}

/// `field` of the `vblank:` line of /proc/drm/fence_stats.
fn stat(field: &[u8]) -> Option<u64> {
    let fd = unsafe { open(b"/proc/drm/fence_stats\0".as_ptr(), 0) };
    if fd < 0 { return None; }
    let mut buf = [0u8; 4096];
    let n = unsafe { read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
    unsafe { close(fd); }
    if n <= 0 { return None; }
    let b = &buf[..n as usize];
    let find = |hay: &[u8], pat: &[u8], from: usize| -> Option<usize> {
        if hay.len() < pat.len() { return None; }
        (from..=hay.len() - pat.len()).find(|&i| &hay[i..i + pat.len()] == pat)
    };
    let l = find(b, b"vblank: refs", 0)?;
    let p = find(b, field, l)? + field.len();
    let mut v = 0u64;
    let mut i = p;
    while i < b.len() && b[i] == b' ' { i += 1; }
    let s = i;
    while i < b.len() && b[i].is_ascii_digit() { v = v * 10 + (b[i] - b'0') as u64; i += 1; }
    if i == s { None } else { Some(v) }
}

extern "C" fn on_usr1(_: c_int) {}

pub unsafe fn run(path: &[u8]) -> u32 {
    let mut f = 0u32;
    out(b"--- vbltest: WAIT_VBLANK / VBLANK events ---\n");
    let fd = open(path.as_ptr(), 2);
    report(b"vbl_open", fd >= 0, &mut f);
    if fd < 0 { return f; }
    let mut dummy = WaitVbl::default();
    let _ = &mut dummy;

    let c0 = vbl(fd, REL, 0, 0);
    report(b"vbl_relative0_now", c0.is_ok(), &mut f);
    let s0 = c0.map_or(0, |v| v.seq);

    let t = mono_ms();
    let r1 = vbl(fd, REL, 1, 0);
    let r2 = vbl(fd, REL, 1, 0);
    let r3 = vbl(fd, REL, 1, 0);
    let dt = mono_ms() - t;
    report(b"vbl_relative_advances", matches!((r1, r2, r3), (Ok(a), Ok(b), Ok(c)) if a.seq > s0 && b.seq > a.seq && c.seq > b.seq), &mut f);
    report(b"vbl_relative_takes_frames", r3.is_ok() && dt >= 20 && dt < 400, &mut f);
    report(b"vbl_timestamp_set", matches!(r3, Ok(v) if v.tv_sec > 0), &mut f);

    let t = mono_ms();
    let past = vbl(fd, 0, s0, 0);
    report(b"vbl_absolute_past_immediate", past.is_ok() && mono_ms() - t < 15, &mut f);

    let c = vbl(fd, REL, 0, 0).map_or(0, |v| v.seq);
    let t = mono_ms();
    let fut = vbl(fd, 0, c.wrapping_add(4), 0);
    let dt = mono_ms() - t;
    report(b"vbl_absolute_future", matches!(fut, Ok(v) if v.seq.wrapping_sub(c.wrapping_add(4)) < 3) && dt >= 40 && dt < 300, &mut f);

    // NEXTONMISS: a request that has passed (or is now) waits for the NEXT vblank.
    let c = vbl(fd, REL, 0, 0).map_or(0, |v| v.seq);
    let t = mono_ms();
    let n0 = vbl(fd, REL | NEXTONMISS, 0, 0);
    report(b"vbl_nextonmiss_relative0", matches!(n0, Ok(v) if v.seq.wrapping_sub(c) >= 1 && v.seq.wrapping_sub(c) <= 2) && mono_ms() - t < 100, &mut f);
    let c = vbl(fd, REL, 0, 0).map_or(0, |v| v.seq);
    let n1 = vbl(fd, NEXTONMISS, c.wrapping_sub(5), 0);
    report(b"vbl_nextonmiss_absolute_past", matches!(n1, Ok(v) if v.seq.wrapping_sub(c) >= 1 && v.seq.wrapping_sub(c) <= 2), &mut f);
    let c = vbl(fd, REL, 0, 0).map_or(0, |v| v.seq);
    let t = mono_ms();
    let n2 = vbl(fd, NEXTONMISS, c.wrapping_add(3), 0);
    report(b"vbl_nextonmiss_future_kept", matches!(n2, Ok(v) if v.seq.wrapping_sub(c.wrapping_add(3)) < 2) && mono_ms() - t >= 25, &mut f);

    report(b"vbl_signal_einval", vbl(fd, REL | SIGNAL, 1, 0) == Err(EINVAL), &mut f);
    report(b"vbl_unknown_bit_einval", vbl(fd, REL | 0x100, 1, 0) == Err(EINVAL), &mut f);
    report(b"vbl_bad_crtc_einval", vbl(fd, SECONDARY, 0, 0) == Err(EINVAL), &mut f);

    // EVENT: returns at once with the target; the event arrives at the vblank. "At once" is: the counter has not reached the
    // target when the call is back, so the call did not wait for it, and then no event may be there yet. A slow host can keep
    // the program off the CPU past the two vblanks: such a try says nothing and is made again.
    while read_ev(fd, 0).is_some() {}
    let (mut at_once, mut early, mut rs) = (false, false, 0u32);
    for attempt in 0..8 {
        let c = vbl(fd, REL, 0, 0).map_or(0, |v| v.seq);
        let e = vbl(fd, REL | EVENT, 2, 0xBEEF);
        let ready = readable_now(fd, 0);
        let after = vbl(fd, REL, 0, 0).map_or(0, |v| v.seq);
        rs = e.map_or(0, |v| v.seq);
        if e.is_err() || rs.wrapping_sub(c) < 2 || rs.wrapping_sub(c) > 3 { break; }
        // Behind `after`: the target has not been reached (the counter wraps).
        if (rs.wrapping_sub(after) as i32) > 0 {
            at_once = true;
            early = ready;
            break;
        }
        // The last try keeps its event for the read below.
        if attempt < 7 { let _ = read_ev(fd, 400); }
    }
    report(b"vbl_event_returns_at_once", at_once, &mut f);
    report(b"vbl_event_not_early", at_once && !early, &mut f);
    let ev = read_ev(fd, 400);
    note_ev(&ev);
    report(b"vbl_event_read", matches!(ev, Some((1, 0xBEEF, ts, s)) if ts > 0 && s.wrapping_sub(rs) < 2), &mut f);
    let e = vbl(fd, EVENT, s0, 0xCAFE);
    report(b"vbl_event_past_immediate", e.is_ok() && matches!(read_ev(fd, 30), Some((1, 0xCAFE, _, _))), &mut f);

    // A chain of 8 events: ordered, strictly increasing sequence and time. The targets are absolute, from one reading of the
    // counter: relative ones move by a frame when a vblank passes between two of the ioctls. In every try each event comes
    // in order and never before its target. A CPU held up over a vblank gets an event late, so a try with a late event is
    // repeated; one try must bring all 8 exactly at their targets.
    let (mut prev_t, mut first_t) = (0u64, 0u64);
    let (mut queued, mut good, mut exact) = (true, true, false);
    let (mut tries, mut late) = (0u64, 0u64);
    while queued && good && !exact && tries < 10 {
        tries += 1;
        let base = match vbl(fd, REL, 0, 0) { Ok(v) => v.seq.wrapping_add(1), Err(_) => { queued = false; break; } };
        for i in 1..=8u32 { queued &= vbl(fd, EVENT, base.wrapping_add(i), 0x100 + i as i64).is_ok(); }
        let mut prev_s = base;
        prev_t = 0;
        exact = true;
        for i in 1..=8u32 {
            match read_ev(fd, 400) {
                Some((1, ud, ts, s)) => {
                    let d = s.wrapping_sub(base.wrapping_add(i)) as i32;
                    if ud != 0x100 + i as u64 || d < 0 { good = false; }
                    let ds = s.wrapping_sub(prev_s) as i32;
                    if ds < 0 || (i > 1 && (ts < prev_t || (ds > 0 && ts == prev_t))) { good = false; }
                    if d != 0 { exact = false; late += 1; }
                    if i == 1 { first_t = ts; }
                    prev_s = s; prev_t = ts;
                }
                _ => { good = false; break; }
            }
        }
    }
    report(b"vbl_event_chain_queued", queued, &mut f);
    kv(b"    chain_tries", tries);
    kv(b"late_events", late);
    out(b"\n");
    report(b"vbl_event_chain_monotonic", queued && good && exact, &mut f);
    let span = prev_t.saturating_sub(first_t);
    kv(b"    chain_span_us", span);
    out(b"\n");
    report(b"vbl_event_chain_spacing", span >= 7 * 13_000 && span < 7 * 30_000, &mut f);

    // The cap: 16 queued events per open, the 17th is ENOMEM; closing the
    // open releases its references.
    let refs0 = stat(b"refs");
    let fd2 = open(path.as_ptr(), 2);
    let far = c.wrapping_add(1_000_000);
    let mut ok = fd2 >= 0;
    if fd2 >= 0 { for i in 0..16 { ok &= vbl(fd2, EVENT, far.wrapping_add(i), 1).is_ok(); } }
    report(b"vbl_event_16_per_open", ok, &mut f);
    report(b"vbl_event_17th_enomem", fd2 >= 0 && vbl(fd2, EVENT, far, 1) == Err(ENOMEM), &mut f);
    let held = stat(b"refs");
    if let (Some(a), Some(b)) = (refs0, held) { report(b"vbl_refs_held_by_events", b == a + 16, &mut f); }
    if fd2 >= 0 { unsafe { close(fd2); } }
    let mut back = false;
    for _ in 0..20 {
        if stat(b"refs") == refs0 { back = true; break; }
        let t = mono_ms();
        while mono_ms() - t < 20 {}
    }
    report(b"vbl_close_releases_refs", refs0.is_none() || back, &mut f);

    // EINTR: a signal wakes a blocked wait.
    signal(10, on_usr1 as *const () as usize);
    let me = getpid();
    let pid = fork();
    if pid == 0 {
        let t = mono_ms();
        while mono_ms() - t < 150 {}
        kill(me, 10);
        _exit(0);
    }
    let t = mono_ms();
    let r = vbl(fd, 0, far, 0);
    let dt = mono_ms() - t;
    let mut st = 0;
    if pid > 0 { waitpid(pid, &mut st, 0); }
    report(b"vbl_wait_eintr", pid > 0 && r == Err(EINTR) && dt >= 100 && dt < 2000, &mut f);

    seqtest(fd, 1, &mut f);

    // The 3 s timeout (EBUSY).
    let t = mono_ms();
    let r = vbl(fd, 0, far, 0);
    let dt = mono_ms() - t;
    kv(b"    timeout_ms", dt);
    out(b"\n");
    report(b"vbl_wait_timeout_ebusy", r == Err(EBUSY) && dt >= 2800 && dt < 5000, &mut f);

    unsafe { close(fd); }
    f
}

#[repr(C)] #[derive(Default, Clone, Copy)]
struct GetSeq { crtc_id: u32, active: u32, sequence: u64, sequence_ns: i64 }
#[repr(C)] #[derive(Default, Clone, Copy)]
struct QueueSeq { crtc_id: u32, flags: u32, sequence: u64, user_data: u64 }
const CRTC_GET_SEQUENCE: c_ulong = 0xC018_643B;
const CRTC_QUEUE_SEQUENCE: c_ulong = 0xC018_643C;
const SEQ_RELATIVE: u32 = 1;
const SEQ_NEXT_ON_MISS: u32 = 2;

fn get_seq(fd: c_int, crtc_id: u32) -> Result<GetSeq, i32> {
    let mut g = GetSeq { crtc_id, ..Default::default() };
    if unsafe { ioctl(fd, CRTC_GET_SEQUENCE, &mut g as *mut GetSeq) } == 0 { Ok(g) } else { Err(unsafe { *__errno_location() }) }
}
fn queue_seq(fd: c_int, crtc_id: u32, flags: u32, seq: u64, ud: u64) -> Result<QueueSeq, i32> {
    let mut q = QueueSeq { crtc_id, flags, sequence: seq, user_data: ud };
    if unsafe { ioctl(fd, CRTC_QUEUE_SEQUENCE, &mut q as *mut QueueSeq) } == 0 { Ok(q) } else { Err(unsafe { *__errno_location() }) }
}
/// One drm_event_crtc_sequence: (type, length, user_data, time_ns, sequence).
fn read_seq_ev(fd: c_int, ms: i32) -> Option<(u32, u32, u64, i64, u64)> {
    let mut p = PollFd { fd, events: 1, revents: 0 };
    if unsafe { poll(&mut p, 1, ms) } <= 0 { return None; }
    let mut b = [0u8; 32];
    if unsafe { read(fd, b.as_mut_ptr() as *mut c_void, 32) } != 32 { return None; }
    let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let u64_at = |o: usize| u64::from(u32_at(o)) | u64::from(u32_at(o + 4)) << 32;
    Some((u32_at(0), u32_at(4), u64_at(8), u64_at(16) as i64, u64_at(24)))
}

/// CRTC_GET_SEQUENCE / CRTC_QUEUE_SEQUENCE (lane i915seq) on CRTC object id `crtc` (1 = A);
/// the reference-count checks read the `vblank:` stats line, CRTC A only.
pub unsafe fn seqtest(fd: c_int, crtc: u32, f: &mut u32) {
    let g0 = get_seq(fd, crtc);
    report(b"seq_get_active", matches!(g0, Ok(g) if g.active == 1 && g.sequence_ns > 0), f);
    let s0 = g0.map_or(0, |g| g.sequence);
    let t = mono_ms();
    while mono_ms() - t < 60 {}
    let g1 = get_seq(fd, crtc);
    report(b"seq_get_advances", matches!(g1, Ok(g) if g.sequence > s0 && g.sequence_ns > g0.map_or(0, |x| x.sequence_ns)), f);
    report(b"seq_get_bad_crtc_einval", matches!(get_seq(fd, 0x7777), Err(EINVAL)), f);
    report(b"seq_refs_released_get", crtc != 1 || stat(b"refs").map_or(true, |r| r == 0), f);

    // Relative queue: the event comes at the target with user_data, time and 64-bit sequence.
    let cur = get_seq(fd, crtc).map_or(0, |g| g.sequence);
    let q = queue_seq(fd, crtc, SEQ_RELATIVE, 2, 0xABCD_1234_5678);
    report(b"seq_queue_relative_reply", matches!(q, Ok(r) if r.sequence >= cur + 2 && r.sequence <= cur + 4), f);
    let tgt = q.map_or(0, |r| r.sequence);
    report(b"seq_queue_event_pending_not_early", !readable_now(fd, 0), f);
    let ev = read_seq_ev(fd, 1000);
    report(b"seq_event_delivered", matches!(ev, Some((3, 32, 0xABCD_1234_5678, ns, sq)) if ns > 0 && sq >= tgt && sq <= tgt + 2), f);
    report(b"seq_refs_released_queue", crtc != 1 || stat(b"refs").map_or(true, |r| r == 0), f);

    // Absolute target in the past with NEXT_ON_MISS: moved to the next vblank.
    let cur = get_seq(fd, crtc).map_or(0, |g| g.sequence);
    let q = queue_seq(fd, crtc, SEQ_NEXT_ON_MISS, cur.wrapping_sub(5), 7);
    report(b"seq_next_on_miss_reply", matches!(q, Ok(r) if r.sequence == cur + 1 || r.sequence == cur + 2), f);
    let ev = read_seq_ev(fd, 1000);
    report(b"seq_next_on_miss_event", matches!(ev, Some((3, 32, 7, _, sq)) if sq >= cur + 1), f);

    // Bad flags / CRTC: EINVAL; two events come in order.
    report(b"seq_queue_bad_flags_einval", queue_seq(fd, crtc, 4, 1, 0).is_err(), f);
    report(b"seq_queue_bad_crtc_einval", queue_seq(fd, 0x7777, SEQ_RELATIVE, 1, 0).is_err(), f);
    let a = queue_seq(fd, crtc, SEQ_RELATIVE, 1, 11);
    let b = queue_seq(fd, crtc, SEQ_RELATIVE, 3, 22);
    let e1 = read_seq_ev(fd, 1000);
    let e2 = read_seq_ev(fd, 1000);
    report(b"seq_two_events_ordered", a.is_ok() && b.is_ok() && matches!((e1, e2), (Some((3, _, 11, _, s1)), Some((3, _, 22, _, s2))) if s2 > s1), f);
    report(b"seq_refs_released_events", crtc != 1 || stat(b"refs").map_or(true, |r| r == 0), f);

    // A queued event of a closing open is dropped with its reference.
    if crtc != 1 { return; }
    let fd2 = open(b"/dev/dri/card0\0".as_ptr(), 2);
    if fd2 >= 0 {
        let r = queue_seq(fd2, 1, SEQ_RELATIVE, 1000, 99);
        let held = stat(b"refs").unwrap_or(0) >= 1;
        close(fd2);
        report(b"seq_close_cleanup", r.is_ok() && held && (crtc != 1 || stat(b"refs").map_or(true, |r| r == 0)), f);
    } else {
        report(b"seq_close_cleanup", false, f);
    }
}

fn note_ev(e: &Option<(u32, u64, u64, u32)>) {
    if let Some((_, _, ts, s)) = e { kv(b"    event_seq", *s as u64); kv(b"ts_us", *ts); out(b"\n"); }
}

static mut GAPS: [u32; 1024] = [0; 1024];

fn isqrt(v: u64) -> u64 {
    if v < 2 { return v; }
    let mut x = v;
    let mut y = (x + 1) / 2;
    while y < x { x = y; y = (x + v / x) / 2; }
    x
}

/// `vblrate`: `n` chained relative-1 events (timestamps and sequences), then
/// 100 blocking waits (wake latency after the vblank time).
pub unsafe fn rate(path: &[u8], n: u32) -> u32 {
    let mut f = 0u32;
    let n = n.min(1024);
    out(b"--- vblrate ---\n");
    let fd = open(path.as_ptr(), 2);
    report(b"vblrate_open", fd >= 0, &mut f);
    if fd < 0 { return f; }
    while read_ev(fd, 0).is_some() {}
    let polled0 = stat(b"polled");
    let (mut prev_t, mut prev_s) = (0u64, 0u32);
    let (mut sum, mut mn, mut mx) = (0u64, u64::MAX, 0u64);
    let (mut nonmono, mut gaps, mut cnt, mut lost) = (0u32, 0u32, 0u32, 0u32);
    let t0 = mono_ns();
    for i in 0..n {
        if vbl(fd, REL | EVENT, 1, i as i64).is_err() { lost += 1; continue; }
        match read_ev(fd, 500) {
            Some((1, _, ts, s)) => {
                if i > 0 {
                    if ts <= prev_t { nonmono += 1; }
                    if s != prev_s.wrapping_add(1) { gaps += 1; }
                    let d = ts.wrapping_sub(prev_t);
                    if ts > prev_t {
                        sum += d; mn = mn.min(d); mx = mx.max(d);
                        if (cnt as usize) < 1024 { GAPS[cnt as usize] = d as u32; }
                        cnt += 1;
                    }
                }
                prev_t = ts; prev_s = s;
            }
            _ => lost += 1,
        }
    }
    let total_ms = (mono_ns() - t0) / 1_000_000;
    let mean = if cnt > 0 { sum / cnt as u64 } else { 0 };
    let mut var = 0u64;
    for i in 0..(cnt as usize).min(1024) {
        let d = GAPS[i] as i64 - mean as i64;
        var += (d * d) as u64;
    }
    let sd = if cnt > 0 { isqrt(var / cnt as u64) } else { 0 };
    out(b"vblrate:");
    kv(b"events", cnt as u64 + 1); kv(b"lost", lost as u64); kv(b"total_ms", total_ms);
    kv(b"mean_us", mean); kv(b"min_us", if mn == u64::MAX { 0 } else { mn }); kv(b"max_us", mx);
    kv(b"stddev_us", sd); kv(b"nonmonotonic", nonmono as u64); kv(b"seq_gaps", gaps as u64);
    out(b"\n");

    // Blocking wake latency: how long after the vblank time the sleeper runs.
    let (mut wsum, mut wmax, mut wn) = (0u64, 0u64, 0u64);
    for _ in 0..100 {
        if let Ok(v) = vbl(fd, REL, 1, 0) {
            let now_us = mono_ns() / 1000;
            let ts = v.tv_sec as u64 * 1_000_000 + v.tv_usec as u64;
            let l = now_us.saturating_sub(ts);
            wsum += l; wmax = wmax.max(l); wn += 1;
        }
    }
    out(b"vblrate_wake:");
    kv(b"waits", wn); kv(b"avg_us", if wn > 0 { wsum / wn } else { 0 }); kv(b"max_us", wmax);
    out(b"\n");
    let polled1 = stat(b"polled");
    if let (Some(a), Some(b)) = (polled0, polled1) { out(b"vblrate_polled:"); kv(b"delta", b - a); out(b"\n"); }

    report(b"vblrate_no_lost_events", lost == 0, &mut f);
    report(b"vblrate_timestamps_monotonic", nonmono == 0, &mut f);
    report(b"vblrate_sequences_consecutive", gaps == 0, &mut f);
    report(b"vblrate_interval_16_7ms", mean >= 16_300 && mean <= 17_000, &mut f);
    report(b"vblrate_wake_latency", wn == 100 && wsum / wn.max(1) < 2_000, &mut f);
    unsafe { close(fd); }
    f
}

// ── OUT_FENCE_PTR (lane outfence) ───────────────────────────────────────────
//
// A plane-only atomic commit on the primary plane plus the CRTC's
// OUT_FENCE_PTR. Linux: the commit writes a sync_file fd to the pointer, it
// signals when the flip completes (the PAGE_FLIP event point); TEST_ONLY
// stores -1 and mints nothing; a bad pointer is EFAULT.

#[repr(C)]
#[derive(Default)]
struct Atomic { flags: u32, count_objs: u32, objs: u64, counts: u64, props: u64, vals: u64, reserved: u64, user_data: u64 }

const PROP_OUT_FENCE_PTR: u32 = 63;
const A_EVENT: u32 = 0x01;
const A_TEST_ONLY: u32 = 0x100;
const EFAULT: i32 = 14;

unsafe fn out_commit(fd: c_int, flags: u32, fb: u32, w: u32, h: u32, ptr: u64, crtc_obj: bool) -> c_int {
    let objs: [u32; 2] = [30, 1];
    let counts: [u32; 2] = [10, if crtc_obj { 1 } else { 0 }];
    let props: [u32; 11] = [41, 42, 43, 44, 45, 46, 47, 48, 49, 50, PROP_OUT_FENCE_PTR];
    let vals: [u64; 11] = [1, fb as u64, 0, 0, (w as u64) << 16, (h as u64) << 16, 0, 0, w as u64, h as u64, ptr];
    let mut a = Atomic::default();
    a.flags = flags;
    a.count_objs = if crtc_obj { 2 } else { 1 };
    a.objs = objs.as_ptr() as u64;
    a.counts = counts.as_ptr() as u64;
    a.props = props.as_ptr() as u64;
    a.vals = vals.as_ptr() as u64;
    ioctl(fd, 0xC038_64BC as c_ulong, &mut a as *mut Atomic)
}

/// Like `out_commit` with OUT_FENCE_PTR on both CRTCs (1 -> p1, 2 -> p2).
unsafe fn out_commit2(fd: c_int, flags: u32, fb: u32, w: u32, h: u32, p1: u64, p2: u64) -> c_int {
    let objs: [u32; 3] = [30, 1, 2];
    let counts: [u32; 3] = [10, 1, 1];
    let props: [u32; 12] = [41, 42, 43, 44, 45, 46, 47, 48, 49, 50, PROP_OUT_FENCE_PTR, PROP_OUT_FENCE_PTR];
    let vals: [u64; 12] = [1, fb as u64, 0, 0, (w as u64) << 16, (h as u64) << 16, 0, 0, w as u64, h as u64, p1, p2];
    let mut a = Atomic::default();
    a.flags = flags;
    a.count_objs = 3;
    a.objs = objs.as_ptr() as u64;
    a.counts = counts.as_ptr() as u64;
    a.props = props.as_ptr() as u64;
    a.vals = vals.as_ptr() as u64;
    ioctl(fd, 0xC038_64BC as c_ulong, &mut a as *mut Atomic)
}

/// `fd` is a master card fd with `fb` (w x h) scannable.
pub unsafe fn outfence(fd: c_int, fb: u32, w: u32, h: u32) -> u32 {
    let mut f = 0u32;
    out(b"--- vbltest: OUT_FENCE_PTR ---\n");
    // Drain stale events.
    while read_ev(fd, 0).is_some() {}

    // TEST_ONLY: succeeds, stores -1, mints no fd.
    let mut ofd: i32 = 12345;
    let rc = out_commit(fd, A_TEST_ONLY, fb, w, h, &mut ofd as *mut i32 as u64, true);
    report(b"outfence_test_only_minus1", rc == 0 && ofd == -1, &mut f);

    // A null pointer is "no fence" (no write, no error).
    let rc = out_commit(fd, 0, fb, w, h, 0, true);
    report(b"outfence_null_ptr_ok", rc == 0, &mut f);
    let _ = readable_now(fd, 100);
    while read_ev(fd, 0).is_some() {}
    // wait out any in-flight flip
    let _ = vbl(fd, REL, 2, 0);

    // A bad pointer is EFAULT, nothing committed.
    let rc = out_commit(fd, 0, fb, w, h, 8, true);
    report(b"outfence_bad_ptr_efault", rc != 0 && *__errno_location() == EFAULT, &mut f);

    // With a PAGE_FLIP_EVENT: fd back, never ready before its event, ready
    // once the event is readable, and stays ready.
    let _ = vbl(fd, REL, 2, 0);
    ofd = -2;
    let rc = out_commit(fd, A_EVENT, fb, w, h, &mut ofd as *mut i32 as u64, true);
    report(b"outfence_fd_returned", rc == 0 && ofd >= 0, &mut f);
    if rc == 0 && ofd >= 0 {
        let fence_early = readable_now(ofd, 0);
        let ev_early = readable_now(fd, 0);
        report(b"outfence_not_before_event", !(fence_early && !ev_early), &mut f);
        // The flip fence imports into a syncobj (IMPORT_SYNC_FILE): pending while
        // the flip is, signalled with the event, as Linux. Needs drm.syncfile=1.
        let (sh, imp_errno) = syncobj_import(fd, ofd);
        let imp_gate_closed = sh == 0 && imp_errno == 38;
        // A slow guest (TCG) can let the flip land between the polls above and the wait:
        // a signalled wait only counts when the fence fd reads signalled afterwards.
        let pend_ok = fence_early || ev_early || sh == 0 || {
            let w = syncobj_wait(fd, sh, 0);
            w == 62 || (w == 0 && readable_now(ofd, 0))
        };
        let ev = read_ev(fd, 1000);
        report(b"outfence_event_arrives", matches!(ev, Some((2, _, _, _))), &mut f);
        let signalled = readable_now(ofd, 1000);
        report(b"outfence_signals_with_event", signalled, &mut f);
        if imp_gate_closed {
            out(b"outfence_syncobj_import: SKIP (drm.syncfile gate closed)\n");
        } else {
            report(b"outfence_syncobj_import_accepted", sh != 0, &mut f);
            report(b"outfence_syncobj_pending_until_flip", pend_ok, &mut f);
            report(b"outfence_syncobj_signals_with_flip", sh != 0 && syncobj_wait(fd, sh, 2000) == 0, &mut f);
        }
        let mut cnt = 0u64;
        // The read of a fence that isn't signalled would never return.
        let n = if signalled { read(ofd, &mut cnt as *mut u64 as *mut c_void, 8) } else { -1 };
        report(b"outfence_read_one", n == 8 && cnt >= 1, &mut f);
        close(ofd);
    }
    // Without an event request: the fence still signals.
    let _ = vbl(fd, REL, 2, 0);
    ofd = -2;
    let rc = out_commit(fd, 0, fb, w, h, &mut ofd as *mut i32 as u64, true);
    report(b"outfence_no_event_fd", rc == 0 && ofd >= 0, &mut f);
    if rc == 0 && ofd >= 0 {
        report(b"outfence_no_event_signals", readable_now(ofd, 1000), &mut f);
        close(ofd);
    }
    // Close the fd before it signals: no crash / leak, next commit works.
    let _ = vbl(fd, REL, 2, 0);
    ofd = -2;
    let rc = out_commit(fd, A_EVENT, fb, w, h, &mut ofd as *mut i32 as u64, true);
    if rc == 0 && ofd >= 0 { close(ofd); }
    let _ = read_ev(fd, 1000);
    let _ = vbl(fd, REL, 2, 0);
    let rc = out_commit(fd, 0, fb, w, h, 0, true);
    report(b"outfence_close_early_ok", rc == 0, &mut f);
    let _ = read_ev(fd, 200);

    // Two CRTCs naming one OUT_FENCE_PTR address: EINVAL, nothing committed,
    // nothing stored (the first fd would leak).
    let mut dup: i32 = -7;
    let rc = out_commit2(fd, 0, fb, w, h, &mut dup as *mut i32 as u64, &mut dup as *mut i32 as u64);
    report(b"outfence_dup_ptr_einval", rc != 0 && *__errno_location() == 22 && dup == -7, &mut f);

    // A failing commit (unknown fb) with OUT_FENCE_PTR leaves the fence table
    // usable: 100 failures, then a good commit still gets an fd (not ENOMEM).
    let mut fails = 0;
    for _ in 0..100 {
        let mut o: i32 = -2;
        let rc = out_commit(fd, 0, 0x7FFF_0000, w, h, &mut o as *mut i32 as u64, true);
        if rc != 0 && o == -1 { fails += 1; }
    }
    report(b"outfence_fail_loop_all_fail", fails == 100, &mut f);
    let _ = vbl(fd, REL, 2, 0);
    ofd = -2;
    let rc = out_commit(fd, A_EVENT, fb, w, h, &mut ofd as *mut i32 as u64, true);
    report(b"outfence_table_usable_after_failures", rc == 0 && ofd >= 0, &mut f);
    if rc == 0 && ofd >= 0 { let _ = read_ev(fd, 1000); close(ofd); }

    f
}
