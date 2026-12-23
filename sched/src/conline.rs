//! Console lines that are written in pieces (`[F2FS] ` + a number + ` blocks\n`) reach the console whole.
//!
//! The kernel collects console bytes per CPU until a line ends. A task that is preempted or moves to another CPU between
//! two pieces therefore left half a line behind, and the next writer there continued it. Here the pieces are collected
//! per task, and only the finished line is handed over, in one call. UART and kernel log only, like `arch_serial_putc`.
//! Interrupt handlers do not collect: their pieces go out at once.

use crate::ksync::KSpinLock;

/// Longest line that stays whole; a longer one goes out in pieces of this size.
const CAP: usize = 400;
/// Tasks with an unfinished line at the same time. One more takes the oldest slot, whose text goes out as it is.
const SLOTS: usize = 8;

struct Slot { key: u64, since: u64, n: usize, buf: [u8; CAP] }
static OPEN: KSpinLock<[Slot; SLOTS]> = KSpinLock::new([const { Slot { key: 0, since: 0, n: 0, buf: [0; CAP] } }; SLOTS]);

/// Write `b` in one go: no other console output lands inside a line of it.
pub fn write(b: &[u8]) {
    extern "C" { fn arch_serial_write(s: *const u8, len: usize); }
    unsafe { arch_serial_write(b.as_ptr(), b.len()) }
}

/// A piece of a line of the calling task. It is written once the line has its `\n`.
pub fn piece(mut b: &[u8]) {
    if crate::irqctx::in_irq() { return write(b); }
    let key = crate::current_pid() as u64 + 1;
    while !b.is_empty() {
        let mut out = [0u8; CAP];
        let n;
        {
            let mut t = OPEN.lock();
            let mine = t.iter().position(|s| s.key == key);
            if mine.is_none() && b.ends_with(b"\n") {
                drop(t);
                return write(b);
            }
            let i = mine.or_else(|| t.iter().position(|s| s.key == 0))
                .unwrap_or_else(|| (0..SLOTS).min_by_key(|&i| t[i].since).unwrap_or(0));
            let s = &mut t[i];
            if s.key != key && s.key != 0 {
                // The oldest line of another task: out with it, then look again.
                n = s.n;
                out[..n].copy_from_slice(&s.buf[..n]);
                s.key = 0;
                s.n = 0;
            } else {
                if s.key == 0 { s.key = key; s.n = 0; s.since = crate::monotonic_ns(); }
                // Up to the end of the line, or what fits.
                let line = b.iter().position(|&c| c == b'\n').map_or(b.len(), |p| p + 1);
                let m = line.min(CAP - s.n);
                s.buf[s.n..s.n + m].copy_from_slice(&b[..m]);
                s.n += m;
                b = &b[m..];
                if s.n < CAP && s.buf[s.n - 1] != b'\n' { continue; }
                n = s.n;
                out[..n].copy_from_slice(&s.buf[..n]);
                s.key = 0;
                s.n = 0;
            }
        }
        write(&out[..n]);
    }
}

pub fn puts(s: &str) { piece(s.as_bytes()) }

/// A decimal number as a piece.
pub fn dec(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop { i -= 1; buf[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    piece(&buf[i..]);
}
