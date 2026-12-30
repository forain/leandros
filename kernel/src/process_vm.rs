//! process_vm_readv(2) and process_vm_writev(2): bytes between the caller's memory and another process's.
//!
//! The right to it is the one of ptrace(PTRACE_ATTACH), decided for each call, and as on Linux neither side gets past the
//! protection of its pages. Without ptrace(2) (`yama.ptrace_scope` not set) the two calls do not exist either.
use crate::syscall::{MAX_RW_COUNT, UIO_MAXIOV, USER_SPACE_END};
use alloc::vec::Vec;
use mm::buddy::PAGE_SIZE;

const ESRCH: isize = -3;
const ENOMEM: isize = -12;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOSYS: isize = -38;

type Iov = (usize, usize);

/// The caller's table of `n` pairs (address, length), read once: nothing looks at the user's copy again.
fn table(at: usize, n: usize) -> Result<Vec<Iov>, isize> {
    if n > UIO_MAXIOV { return Err(EINVAL); }
    let mut v: Vec<Iov> = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    for i in 0..n {
        let mut e = [0usize; 2];
        let from = at.checked_add(i * 16).ok_or(EFAULT)?;
        // SAFETY: `e` has the 16 bytes; the copy checks the user's address.
        if unsafe { sched::uaccess::copy_from_user(e.as_mut_ptr() as *mut u8, from, 16) } != 0 { return Err(EFAULT); }
        v.push((e[0], e[1]));
    }
    if v.iter().any(|e| e.1 > isize::MAX as usize) { return Err(EINVAL); }
    Ok(v)
}

/// A position in the caller's own buffers.
struct Cursor<'a> { iov: &'a [Iov], off: usize }

impl Cursor<'_> {
    /// `f(address, position in the piece, length)` for the next `len` bytes, piece by piece, until one moves less than it
    /// should; `f` says how much it moved. Returns the sum.
    fn step(&mut self, len: usize, mut f: impl FnMut(usize, usize, usize) -> usize) -> usize {
        let mut done = 0;
        while done < len {
            let Some(&(base, n)) = self.iov.first() else { break };
            if self.off == n { self.iov = &self.iov[1..]; self.off = 0; continue; }
            let want = (len - done).min(n - self.off);
            let got = f(base + self.off, done, want);
            self.off += got;
            done += got;
            if got < want { break; }
        }
        done
    }
}

pub fn sys_process_vm(pid: usize, liov: usize, lcnt: usize, riov: usize, rcnt: usize, flags: usize, write: bool) -> isize {
    if !sched::ptrace::enabled() { return ENOSYS; }
    match run(pid, (liov, lcnt), (riov, rcnt), flags, write) { Ok(n) => n as isize, Err(e) => e }
}

fn run(pid: usize, l: (usize, usize), r: (usize, usize), flags: usize, write: bool) -> Result<usize, isize> {
    if flags != 0 { return Err(EINVAL); }
    let local = table(l.0, l.1)?;
    // No sum below overflows: every buffer ends inside the user's half of the address space.
    if local.iter().any(|&(b, n)| b.checked_add(n).map_or(true, |e| e > USER_SPACE_END)) { return Err(EFAULT); }
    let room = local.iter().fold(0usize, |s, e| s.saturating_add(e.1)).min(MAX_RW_COUNT);
    if room == 0 { return Ok(0); }
    let remote = table(r.0, r.1)?;
    if remote.iter().all(|e| e.1 == 0) { return Ok(0); }
    let tid = u32::try_from(pid as i32).ok().filter(|&p| p != 0).ok_or(ESRCH)?;
    let tid = sched::pidns::from_cur(tid).map_err(|_| ESRCH)?;
    let mem = sched::ProcMem::open(sched::current_pid(), tid, sched::cred::PtraceMode::AttachReal)?.ok_or(ESRCH)?;
    let mut page: Vec<u8> = Vec::new();
    page.try_reserve_exact(PAGE_SIZE).map_err(|_| ENOMEM)?;
    page.resize(PAGE_SIZE, 0);
    let mut cur = Cursor { iov: &local, off: 0 };
    let mut done = 0;
    let mut error = EFAULT;
    'all: for &(base, len) in &remote {
        let mut at = 0;
        while at < len && done < room {
            // Killed: the result reaches nobody.
            if sched::signal::fatal_signal_pending_fast() { break 'all; }
            let Some(va) = base.checked_add(at) else { break 'all };
            let n = (PAGE_SIZE - va % PAGE_SIZE).min(len - at).min(room - done);
            let b = &mut page[..n];
            let moved = if write {
                // SAFETY: `f` stays inside `b`; the copy checks the user's address.
                let got = cur.step(n, |a, i, k| k - unsafe { sched::uaccess::copy_from_user(b[i..i + k].as_mut_ptr(), a, k) });
                if got != 0 && !mem.write(va, &b[..got], false) {
                    if mem.gone() { error = ESRCH; }
                    break 'all;
                }
                got
            } else {
                if !mem.read(va, b, false) {
                    if mem.gone() { error = ESRCH; }
                    break 'all;
                }
                // SAFETY: as above.
                cur.step(n, |a, i, k| k - unsafe { sched::uaccess::copy_to_user(a, b[i..i + k].as_ptr(), k) })
            };
            done += moved;
            at += moved;
            if moved < n { break 'all; }
        }
    }
    if done == 0 { Err(error) } else { Ok(done) }
}
