//! The limits of an IPC namespace: `/proc/sys/kernel/{shmmax,shmall,shmmni,sem,msgmax,msgmnb,msgmni}`. A new namespace starts with the defaults, not
//! with its creator's values.

use super::*;

const SHMMAX: u64 = u64::MAX - (1 << 24);
const SHMMNI: u32 = 4096;
const SEM: [u32; 4] = [32000, 1_024_000_000, 500, 32000];
/// The largest values that can be written. The first and the third are no more than memory on Linux; here both bound the work
/// under the lock of all semaphores (and an operation has 16 bits for the number of its semaphore).
const SEM_MAX: [u32; 4] = [65536, i32::MAX as u32, 32000, IPCMNI as u32];

#[derive(Clone, Copy)]
pub struct Limits {
    /// Largest segment in bytes, all segments of the namespace in pages, number of segments.
    pub shmmax: u64, pub shmall: u64, pub shmmni: u32,
    /// Semaphores in a set and in the namespace, operations of one call, sets (SEMMSL, SEMMNS, SEMOPM, SEMMNI).
    pub sem: [u32; 4],
    /// Largest message, largest queue at first (both in bytes), number of queues.
    pub msgmax: u32, pub msgmnb: u32, pub msgmni: u32,
}

impl Limits {
    fn new() -> Limits {
        // Linux has no real default for `shmall` and leaves the bound to memory cgroups and swap. There is neither here, and a
        // segment outlives its creator, so half of the memory is the default, as for a tmpfs.
        Limits { shmmax: SHMMAX, shmall: (mm::buddy::total_pages() / 2) as u64, shmmni: SHMMNI, sem: SEM, msgmax: 8192, msgmnb: 16384, msgmni: 32000 }
    }
}

static LIMITS: Mutex<PerNs<Limits>> = Mutex::new(PerNs::new());

pub fn limits(ns: NsId) -> Limits { LIMITS.lock().find(ns).copied().unwrap_or_else(Limits::new) }
pub(super) fn take_ns(ns: NsId) -> Option<Limits> { LIMITS.lock().remove(ns) }

pub const FILES: &[&str] = &["shmmax", "shmall", "shmmni", "sem", "msgmax", "msgmnb", "msgmni"];

/// Index in [`FILES`] of `/proc/sys/kernel/<name>`.
pub fn find(name: &[u8]) -> Option<usize> { FILES.iter().position(|f| f.as_bytes() == name) }

/// The text of `file` in namespace `ns`, which the caller holds (as for [`store`]).
pub fn show(ns: NsId, file: usize, out: &mut Vec<u8>) {
    settle(ns);
    let l = limits(ns);
    let v = match FILES[file] {
        "shmmax" => l.shmmax,
        "shmall" => l.shmall,
        "shmmni" => l.shmmni as u64,
        "msgmax" => l.msgmax as u64,
        "msgmnb" => l.msgmnb as u64,
        "msgmni" => l.msgmni as u64,
        _ => {
            for (i, &v) in l.sem.iter().enumerate() { if i != 0 { out.push(b'\t'); } put(out, v as u64); }
            out.push(b'\n');
            return;
        }
    };
    put(out, v);
    out.push(b'\n');
}

fn put(out: &mut Vec<u8>, mut v: u64) {
    let (mut d, mut i) = ([0u8; 20], 20);
    loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
    out.extend_from_slice(&d[i..]);
}

pub fn may_write(pid: u32, ns: NsId) -> bool {
    sched::caps::pid_capable_in(pid, sched::ns::owner_userns(3, ns), CAP_SYS_ADMIN)
}

fn number(t: &[u8], max: u64) -> Result<u64, i32> {
    if t.is_empty() { return Err(-22); }
    let mut v = 0u64;
    for &c in t {
        if !c.is_ascii_digit() { return Err(-22); }
        v = v.checked_mul(10).and_then(|v| v.checked_add((c - b'0') as u64)).ok_or(-22)?;
    }
    if v > max { Err(-22) } else { Ok(v) }
}

pub fn store(ns: NsId, file: usize, data: &[u8]) -> Result<(), i32> {
    settle(ns);
    let mut it = data.split(|c| c.is_ascii_whitespace()).filter(|t| !t.is_empty());
    let mut l = limits(ns);
    let first = it.next().ok_or(-22)?;
    match FILES[file] {
        "shmmax" => l.shmmax = number(first, u64::MAX)?,
        "shmall" => l.shmall = number(first, u64::MAX)?,
        "shmmni" => l.shmmni = number(first, IPCMNI as u64)? as u32,
        "msgmax" => l.msgmax = number(first, i32::MAX as u64)? as u32,
        "msgmnb" => l.msgmnb = number(first, i32::MAX as u64)? as u32,
        "msgmni" => l.msgmni = number(first, IPCMNI as u64)? as u32,
        _ => {
            // As many of the four as are given.
            l.sem[0] = number(first, SEM_MAX[0] as u64)? as u32;
            for i in 1..4 { if let Some(t) = it.next() { l.sem[i] = number(t, SEM_MAX[i] as u64)? as u32; } }
        }
    }
    if it.next().is_some() { return Err(-22); }
    let mut g = LIMITS.lock();
    let now = g.make(ns, Limits::new).map_err(|e| e as i32)?;
    // Only the file's own value: another one may have been written meanwhile.
    match FILES[file] {
        "shmmax" => now.shmmax = l.shmmax,
        "shmall" => now.shmall = l.shmall,
        "shmmni" => now.shmmni = l.shmmni,
        "msgmax" => now.msgmax = l.msgmax,
        "msgmnb" => now.msgmnb = l.msgmnb,
        "msgmni" => now.msgmni = l.msgmni,
        _ => now.sem = l.sem,
    }
    Ok(())
}
