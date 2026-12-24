//! The kernel log for programs: `/dev/kmsg` (char 1:11), `/proc/kmsg` and `syslog(2)`, with Linux's record formats.
//!
//! The log is the byte ring of [`crate::klog`]. A record is a line of it, at most [`LINE_MAX`] bytes of which are shown; a line
//! that is still being written is no record yet. A line has no level of its own: it is `kern.info` unless it starts with `<N>`,
//! which is how a write to `/dev/kmsg` is stored. Its time is the one `klog` noted when it was pushed.
//!
//! Sequence numbers count lines. Nobody counts while the log is written; [`seq_at`] counts from the last place somebody asked for.
//!
//! Who may read: `vfs_server::klog_may_read` (`kernel.dmesg_restrict`); `/proc/kmsg` and the calls that change something need
//! CAP_SYSLOG in the initial user namespace.
//!
//! Locks: `OPENS`, `SCAN` and `SYSLOG_POS` are leaves, held for a few loads and stores, never while the ring is read or user memory
//! is touched.

use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use ipc::Message;
use spin::Mutex;

use crate::klog;
use vfs_server as vfs;

/// Bytes of a line that a record shows (Linux: a record of 1024 bytes without its prefix).
const LINE_MAX: usize = 976;
/// Longest text one write to `/dev/kmsg` may have (Linux `PRINTKRB_RECORD_MAX`).
pub const WRITE_MAX: usize = 1024;
/// `kern.info`, what a line without a level is.
const PRIO_KERNEL: u32 = 6;
/// `user.warning`: what a program writes without a level (Linux `default_message_loglevel`).
const PRIO_USER: u32 = 1 << 3 | 4;
/// Room between a reader and the place that is overwritten next, so that a line is not lost while it is copied.
const MARGIN: usize = 16 << 10;
/// Writes to one open `/dev/kmsg` that are kept in [`BURST_NS`] (Linux `printk_devkmsg=ratelimit`); the rest is dropped.
const BURST: u32 = 10;
const BURST_NS: u64 = 5_000_000_000;

const DEV_KMSG: u64 = 0;
const O_PATH: u64 = 0o10000000;
const EAGAIN: i32 = 11;

struct Open { id: u32, pos: usize, seq: u64, win_ns: u64, win_n: u32, proc: bool }
static OPENS: Mutex<Vec<Open>> = Mutex::new(Vec::new());
/// A line start and its sequence number.
static SCAN: Mutex<(usize, u64)> = Mutex::new((0, 0));
/// Where `/proc/kmsg` and SYSLOG_ACTION_READ are, and how much of that record was handed out.
static SYSLOG_POS: Mutex<(usize, usize)> = Mutex::new((0, 0));
/// SYSLOG_ACTION_CLEAR: READ_ALL and SEEK_DATA start here.
static CLEARED: AtomicUsize = AtomicUsize::new(0);
/// Somebody looked and may wait: the next finished line asks for one wakeup. Whoever is woken looks again and sets it again, so a
/// task that is killed while it waits leaves nothing behind.
static WANTED: AtomicBool = AtomicBool::new(false);
static PORT: AtomicU32 = AtomicU32::new(u32::MAX);

fn wake_tag() -> u64 { sched::poll_tag(sched::poll_class::KMSG, 0) }

/// A line was finished, or an end that a reader could not see yet. Any context: at most an atomic OR; the next tick wakes.
#[inline]
pub fn line_pushed() {
    if WANTED.load(Ordering::SeqCst) && WANTED.swap(false, Ordering::SeqCst) { sched::request_poll_wake_tagged(wake_tag()); }
}

/// The oldest place a reader may start at.
fn floor(head: usize) -> usize { head.saturating_sub(klog::RING - MARGIN) }
/// Start of the first line at or after `pos`; `head` when no line ends after it.
fn line_start(pos: usize, head: usize) -> usize {
    if pos == 0 || klog::byte_at(pos - 1) == b'\n' { return pos; }
    find_nl(pos, head).map_or(head, |i| i + 1)
}
fn oldest(head: usize) -> usize { line_start(floor(head), head) }

fn find_nl(from: usize, to: usize) -> Option<usize> {
    let mut b = [0u8; 256];
    let mut pos = from;
    while pos < to {
        let n = (to - pos).min(b.len());
        klog::copy_at(pos, &mut b[..n]);
        if let Some(i) = b[..n].iter().position(|&c| c == b'\n') { return Some(pos + i); }
        pos += n;
        if (pos - from) % (64 << 10) == 0 { sched::irq_window(); }
    }
    None
}
fn count_nl(from: usize, to: usize) -> u64 {
    let mut b = [0u8; 1024];
    let (mut pos, mut c) = (from, 0u64);
    while pos < to {
        let n = (to - pos).min(b.len());
        klog::copy_at(pos, &mut b[..n]);
        c += b[..n].iter().filter(|&&x| x == b'\n').count() as u64;
        pos += n;
        if (pos - from) % (64 << 10) == 0 { sched::irq_window(); }
    }
    c
}

/// Sequence number of the line that starts at `pos`. `pos` is at or after [`floor`].
fn seq_at(pos: usize) -> u64 {
    loop {
        let (p, s) = *SCAN.lock();
        if pos < p { return s.saturating_sub(count_nl(pos, p)); }
        // Lines that were overwritten before anybody looked are counted as 64 bytes each: numbers grow, as for lost messages.
        let low = floor(klog::head());
        let (from, base) = if p < low.min(pos) { let l = low.min(pos); (l, s + ((l - p) / 64) as u64 + 1) } else { (p, s) };
        let v = base + count_nl(from, pos);
        let mut g = SCAN.lock();
        if *g != (p, s) { continue; }
        *g = (pos, v);
        return v;
    }
}

struct Line { prio: u32, ns: u64, end: usize, n: usize, text: [u8; LINE_MAX] }

/// The record that starts at `pos`. EAGAIN: not finished yet; EPIPE: overwritten.
fn line_at(pos: usize) -> Result<Line, i32> {
    let head = klog::stable_head();
    if pos < floor(head) { return Err(32); }
    let nl = find_nl(pos, head).ok_or(EAGAIN)?;
    let mut l = Line { prio: PRIO_KERNEL, ns: klog::time_of(nl), end: nl + 1, n: 0, text: [0; LINE_MAX] };
    let mut from = pos;
    let mut h = [0u8; 8];
    let k = (nl - pos).min(h.len());
    klog::copy_at(pos, &mut h[..k]);
    if let Some((p, n)) = parse_prio(&h[..k]) { l.prio = p; from += n; }
    l.n = (nl - from).min(LINE_MAX);
    klog::copy_at(from, &mut l.text[..l.n]);
    if l.n > 0 && l.text[l.n - 1] == b'\r' { l.n -= 1; }
    // Overwritten while it was copied?
    if pos + klog::RING < klog::head() { return Err(32); }
    Ok(l)
}

/// `<N>` at the start of a line: (N, length). N has a facility of at most 7 bits.
fn parse_prio(s: &[u8]) -> Option<(u32, usize)> {
    let r = s.strip_prefix(b"<")?;
    let e = r.iter().position(|&c| c == b'>')?;
    if e == 0 || e > 4 || !r[..e].iter().all(u8::is_ascii_digit) { return None; }
    let v = r[..e].iter().fold(0u32, |v, &d| v * 10 + (d - b'0') as u32);
    if v < 1024 { Some((v, e + 2)) } else { None }
}

struct Out(Vec<u8>);
impl Write for Out { fn write_str(&mut self, s: &str) -> core::fmt::Result { self.put(s.as_bytes()) } }
impl Out {
    fn new(cap: usize) -> Result<Out, i32> { let mut v = Vec::new(); v.try_reserve_exact(cap).map_err(|_| 12)?; Ok(Out(v)) }
    fn put(&mut self, b: &[u8]) -> core::fmt::Result { self.0.try_reserve(b.len()).map_err(|_| core::fmt::Error)?; self.0.extend_from_slice(b); Ok(()) }
}

/// The record as `/dev/kmsg` gives it: `<prio>,<sequence>,<microseconds>,-;<text>`, bytes that are no plain text as `\xNN`.
fn dev_text(l: &Line, seq: u64) -> Result<Vec<u8>, i32> {
    let mut o = Out::new(l.n + 64)?;
    write!(o, "{},{},{},-;", l.prio, seq, l.ns / 1000).map_err(|_| 12)?;
    for &c in &l.text[..l.n] {
        if (b' '..127).contains(&c) && c != b'\\' { o.put(&[c]) } else { write!(o, "\\x{:02x}", c) }.map_err(|_| 12)?;
    }
    o.put(b"\n").map_err(|_| 12)?;
    Ok(o.0)
}
/// The record as syslog(2) gives it: `<prio>[seconds.microseconds] text`.
fn syslog_text(l: &Line, o: &mut Out) -> Result<(), i32> {
    let us = l.ns / 1000;
    write!(o, "<{}>[{:5}.{:06}] ", l.prio, us / 1_000_000, us % 1_000_000).map_err(|_| 12)?;
    o.put(&l.text[..l.n]).and_then(|()| o.put(b"\n")).map_err(|_| 12)
}

fn to_user(buf: usize, b: &[u8]) -> Result<(), i32> {
    if buf == 0 { return Err(14); }
    // SAFETY: `b` is a kernel buffer; `buf` was checked by the system call (a user range) or is a buffer of the kernel's own
    // (splice, writev), and a fault on it is reported.
    if unsafe { sched::uaccess::copy_raw(buf as *mut u8, b.as_ptr(), b.len()) } != 0 { Err(14) } else { Ok(()) }
}

/// read(2) of `/dev/kmsg`: one record. EPIPE when the next ones were overwritten; the read after that goes on with the oldest.
fn dev_read(id: u32, buf: usize, count: usize) -> Result<usize, i32> {
    loop {
        WANTED.store(true, Ordering::SeqCst); // before the look
        let (pos, seq) = OPENS.lock().iter().find(|o| o.id == id).map(|o| (o.pos, o.seq)).ok_or(22)?;
        let r = line_at(pos);
        let (np, ns) = match &r {
            Ok(l) => (l.end, seq + 1),
            Err(32) => { let p = oldest(klog::stable_head()); (p, seq_at(p)) }
            Err(e) => return Err(*e),
        };
        {
            let mut g = OPENS.lock();
            let o = g.iter_mut().find(|o| o.id == id).ok_or(22)?;
            if o.pos != pos { continue; } // another thread took this record
            (o.pos, o.seq) = (np, ns);
        }
        let t = dev_text(&r?, seq)?;
        if t.len() > count { return Err(22); }
        to_user(buf, &t)?;
        return Ok(t.len());
    }
}

/// SYSLOG_ACTION_READ and read(2) of `/proc/kmsg`: what nobody has read yet, once for the whole system.
fn take_unread(buf: usize, count: usize) -> Result<usize, i32> {
    loop {
        WANTED.store(true, Ordering::SeqCst); // before the look
        let old = *SYSLOG_POS.lock();
        let (mut pos, mut skip) = old;
        let low = floor(klog::stable_head());
        if pos < low { pos = oldest(klog::stable_head()); skip = 0; }
        let mut o = Out::new(count.min(4096))?;
        while o.0.len() < count {
            let l = match line_at(pos) {
                Ok(l) => l,
                Err(EAGAIN) => break,
                Err(_) if o.0.is_empty() => { pos = oldest(klog::stable_head()); skip = 0; continue; }
                Err(_) => break,
            };
            let mark = o.0.len();
            syslog_text(&l, &mut o)?;
            let k = skip.min(o.0.len() - mark);
            o.0.drain(mark..mark + k);
            if o.0.len() > count {
                // Only the first record of a call is handed out in pieces.
                if mark != 0 { o.0.truncate(mark); break; }
                o.0.truncate(count);
                skip = k + count;
                break;
            }
            (pos, skip) = (l.end, 0);
            if o.0.len() >= 64 << 10 { break; }
        }
        {
            let mut g = SYSLOG_POS.lock();
            if *g != old { continue; }
            *g = (pos, skip);
        }
        if o.0.is_empty() { return Err(EAGAIN); }
        to_user(buf, &o.0)?;
        return Ok(o.0.len());
    }
}
fn unread() -> bool {
    let (pos, _) = *SYSLOG_POS.lock();
    let head = klog::stable_head();
    pos < floor(head) || find_nl(pos, head).is_some()
}

/// SYSLOG_ACTION_READ_ALL: the last records since the last CLEAR that fit in `count` bytes.
fn read_all(buf: usize, count: usize, clear: bool) -> Result<usize, i32> {
    let head = klog::stable_head();
    // A record is longer as text than in the ring but for a cut line, so the last `count` bytes of the ring are enough.
    let first = line_start(floor(head).max(CLEARED.load(Ordering::Relaxed)).max(head.saturating_sub(count)), head);
    let mut end = first;
    let mut total = 0usize;
    let each = |from: usize, to: usize, f: &mut dyn FnMut(&Line, &mut Out) -> Result<(), i32>| -> Result<usize, i32> {
        let mut o = Out::new(LINE_MAX + 64)?;
        let mut pos = from;
        let mut k = 0u32;
        while pos < to {
            let l = match line_at(pos) { Ok(l) => l, Err(EAGAIN) => break, Err(_) => { pos = oldest(klog::stable_head()); continue; } };
            o.0.clear();
            syslog_text(&l, &mut o)?;
            f(&l, &mut o)?;
            pos = l.end;
            k += 1;
            if k % 64 == 0 { sched::irq_window(); if sched::signal::fatal_signal_pending() { return Err(4); } }
        }
        Ok(pos)
    };
    end = end.max(each(first, head, &mut |_, o| { total += o.0.len(); Ok(()) })?);
    let mut drop = total.saturating_sub(count);
    let mut done = 0usize;
    each(first, end, &mut |_, o| {
        if drop > 0 { drop = drop.saturating_sub(o.0.len()); return Ok(()); }
        if done + o.0.len() > count { return Ok(()); }
        to_user(buf + done, &o.0)?;
        done += o.0.len();
        Ok(())
    })?;
    if clear { CLEARED.fetch_max(end, Ordering::Relaxed); }
    Ok(done)
}

/// Is there a record for `o`, or a loss to report?
fn ready(pos: usize) -> bool {
    let head = klog::stable_head();
    pos < floor(head) || find_nl(pos, head).is_some()
}

/// write(2) to `/dev/kmsg`: the lines go to the log, each with its level in front, and nowhere else (not to the console).
fn dev_write(id: u32, buf: usize, count: usize) -> Result<usize, i32> {
    if count > WRITE_MAX { return Err(22); }
    let mut b = [0u8; WRITE_MAX];
    // SAFETY: `b` holds `count` bytes; for `buf` see `to_user`.
    if unsafe { sched::uaccess::copy_raw(b.as_mut_ptr(), buf as *const u8, count) } != 0 { return Err(14); }
    {
        let now = sched::monotonic_ns();
        let mut g = OPENS.lock();
        let o = g.iter_mut().find(|o| o.id == id).ok_or(22)?;
        if o.proc { return Err(5); } // /proc/kmsg takes nothing
        if now.saturating_sub(o.win_ns) >= BURST_NS { (o.win_ns, o.win_n) = (now, 0); }
        o.win_n = o.win_n.saturating_add(1);
        if o.win_n > BURST { return Ok(count); }
    }
    let mut t = &b[..count];
    let mut prio = PRIO_USER;
    if let Some((p, n)) = parse_prio(t) {
        // Only the kernel is facility 0.
        prio = if p >> 3 == 0 { 1 << 3 | p } else { p };
        t = &t[n..];
    }
    let t = t.strip_suffix(b"\n").unwrap_or(t);
    let mut o = Out::new(count + 16)?;
    // A line somebody left open (a prompt) ends here, or the level would stand in the middle of it.
    let h = klog::head();
    if h != 0 && klog::byte_at(h - 1) != b'\n' { o.put(b"\n").map_err(|_| 12)?; }
    for l in t.split(|&c| c == b'\n') {
        write!(o, "<{}>", prio).map_err(|_| 12)?;
        o.put(l).and_then(|()| o.put(b"\n")).map_err(|_| 12)?;
    }
    klog::push_bytes(&o.0);
    Ok(count)
}

/// lseek(2) of `/dev/kmsg`: offset 0 only; SEEK_SET the oldest record, SEEK_DATA the first after the last CLEAR, SEEK_END the next.
fn dev_seek(id: u32, off: i64, whence: u64) -> Result<usize, i32> {
    if off != 0 { return Err(29); }
    let head = klog::stable_head();
    let p = match whence {
        0 => oldest(head),
        3 => line_start(floor(head).max(CLEARED.load(Ordering::Relaxed)), head),
        2 => end_of(head),
        _ => return Err(22),
    };
    let s = seq_at(p);
    let mut g = OPENS.lock();
    let o = g.iter_mut().find(|o| o.id == id).ok_or(22)?;
    if o.proc { return Err(29); }
    (o.pos, o.seq) = (p, s);
    Ok(0)
}
/// Start of the line that is written next (or is being written).
fn end_of(head: usize) -> usize {
    let mut p = head;
    let low = floor(head);
    while p > low && klog::byte_at(p - 1) != b'\n' && head - p < 4096 { p -= 1; }
    if p > low && klog::byte_at(p - 1) != b'\n' { head } else { p }
}

fn arg(m: &Message, n: usize) -> u64 { u64::from_le_bytes(m.data[n * 8..n * 8 + 8].try_into().unwrap_or([0; 8])) }
fn reply(v: Result<usize, i32>) -> Message {
    let mut m = Message::empty();
    m.tag = 0x8000_0000_0000_0000;
    m.data[0..8].copy_from_slice(&v.map_or_else(|e| -(e as i64), |v| v as i64).to_le_bytes());
    m
}

fn open(m: &Message) -> Result<usize, i32> {
    let (dev, flags, pid, id) = (arg(m, 0), arg(m, 1), arg(m, 3) as u32, arg(m, 4) as u32);
    let proc = dev != DEV_KMSG;
    if flags & O_PATH == 0 {
        if proc { if !vfs_server::klog_capable(pid) { return Err(1); } }
        else if flags & 3 != 1 && !vfs_server::klog_may_read(pid) { return Err(1); }
    }
    let p = oldest(klog::stable_head());
    let seq = if proc { 0 } else { seq_at(p) };
    let mut g = OPENS.lock();
    g.try_reserve(1).map_err(|_| 12)?;
    g.push(Open { id, pos: p, seq, win_ns: 0, win_n: 0, proc });
    Ok(0)
}

fn handle(m: &Message, _caller: u32, _port: u32) -> Message {
    let id = arg(m, 4) as u32;
    let of = |id: u32| OPENS.lock().iter().find(|o| o.id == id).map(|o| (o.proc, o.pos));
    reply(match m.tag {
        vfs::VFS_OPEN => open(m),
        vfs::VFS_CLOSE => {
            let id = arg(m, 1) as u32;
            let mut g = OPENS.lock();
            if let Some(i) = g.iter().position(|o| o.id == id) { g.swap_remove(i); }
            Ok(0)
        }
        vfs::VFS_READ => match of(id) {
            Some((true, _)) => if arg(m, 2) == 0 { Ok(0) } else { take_unread(arg(m, 1) as usize, arg(m, 2) as usize) },
            _ => dev_read(id, arg(m, 1) as usize, arg(m, 2) as usize),
        },
        vfs::VFS_WRITE => dev_write(id, arg(m, 1) as usize, arg(m, 2) as usize),
        vfs::VFS_LSEEK => dev_seek(id, arg(m, 1) as i64, arg(m, 2)),
        vfs::VFS_POLL => {
            WANTED.store(true, Ordering::SeqCst); // before the look
            // The end of what is written, not `klog::head()`: that one counts a line before its text is there, and the line would
            // be no edge any more when it is finished. Before the look too.
            let seq = klog::stable_head() as u64;
            let rdy = match of(id) { Some((true, _)) => unread(), Some((false, p)) => ready(p), None => false };
            let mut r = Message::empty();
            r.data[0..8].copy_from_slice(&(if rdy { 1u64 } else { 0 }).to_le_bytes());
            r.data[8..16].copy_from_slice(&seq.to_le_bytes());
            r.data[24..32].copy_from_slice(&wake_tag().to_le_bytes());
            r.data[32] = 1;
            return r;
        }
        _ => Err(25),
    })
}

pub fn init() {
    let Some(p) = ipc::port::create(0) else { return };
    if !ipc::port::register_kernel_handler(p, handle) { return; }
    PORT.store(p, Ordering::Release);
    vfs_server::set_kmsg_port(p);
    vfs_server::register_device_notify_open("/dev/kmsg", p, DEV_KMSG as u32, 1, 11);
}

/// Is `port` the one of `/dev/kmsg`? A writev to it is one record.
pub fn is_port(port: u32) -> bool { PORT.load(Ordering::Acquire) == port }

/// One pass of syslog(2) by task `pid`; -EAGAIN (READ only): nothing there yet, wait on [`read_tag`].
pub fn syslog(pid: u32, action: i32, buf: usize, len: i32) -> isize {
    // Linux `check_syslog_permissions`: READ_ALL and SIZE_BUFFER as `dmesg_restrict` says, everything else needs the capability.
    let ok = if matches!(action, 3 | 10) { vfs_server::klog_may_read(pid) } else { vfs_server::klog_capable(pid) };
    if !ok { return -1; }
    let r = match action {
        0 | 1 => Ok(0),
        2..=4 => {
            if buf == 0 || len < 0 { Err(22) } else if len == 0 { Ok(0) }
            else if !sched::uaccess::user_range_ok(buf, len as usize) { Err(14) }
            else if action == 2 { take_unread(buf, len as usize) }
            else { read_all(buf, len as usize, action == 4) }
        }
        5 => { let h = klog::stable_head(); CLEARED.fetch_max(end_of(h), Ordering::Relaxed); Ok(0) }
        // Every message goes to the console here; a level that would hold some back is refused rather than ignored.
        7 => Ok(0),
        8 if (7..=8).contains(&len) => Ok(0),
        9 => {
            let (mut pos, skip) = *SYSLOG_POS.lock();
            let head = klog::stable_head();
            if pos < floor(head) { pos = oldest(head); }
            let mut n = 0usize;
            let mut o = match Out::new(LINE_MAX + 64) { Ok(o) => o, Err(e) => return -(e as isize) };
            let mut k = 0u32;
            while pos < head {
                let Ok(l) = line_at(pos) else { break };
                o.0.clear();
                if let Err(e) = syslog_text(&l, &mut o) { return -(e as isize); }
                n += o.0.len();
                pos = l.end;
                k += 1;
                if k % 64 == 0 { sched::irq_window(); }
            }
            Ok(n.saturating_sub(skip))
        }
        10 => Ok(klog::RING),
        _ => Err(22),
    };
    r.map_or_else(|e| -(e as isize), |v| v as isize)
}

/// What a task that got -EAGAIN from SYSLOG_ACTION_READ parks on.
pub fn read_tag() -> u64 { wake_tag() }
