//! System V IPC system calls: arguments, user copies, the 64-bit Linux structures and the mapping of segments. The objects
//! are in `vfs_server::sysvipc`.

use super::*;
use vfs::sysvipc::{self as ipc, ctl, shm, Caller, NewPerm, Perm, EINVAL, ENOMEM};

const EFAULT: isize = -14;

const IPC_RMID: i32 = 0;
const IPC_SET: i32 = 1;
const IPC_STAT: i32 = 2;
const IPC_INFO: i32 = 3;

fn ret(r: Result<i32, isize>) -> isize { match r { Ok(v) => v as isize, Err(e) => e } }
fn done(r: Result<(), isize>) -> Result<i32, isize> { r.map(|_| 0) }

/// A structure for user space, `N` bytes of zeros at first.
struct Out<const N: usize>([u8; N]);
impl<const N: usize> Out<N> {
    fn new() -> Self { Out([0; N]) }
    fn u32(&mut self, at: usize, v: u32) { self.0[at..at + 4].copy_from_slice(&v.to_ne_bytes()); }
    fn u64(&mut self, at: usize, v: u64) { self.0[at..at + 8].copy_from_slice(&v.to_ne_bytes()); }
    /// `struct ipc64_perm`, the first 48 bytes of every `*_ds`; ids as the caller's user namespace names them.
    fn perm(&mut self, c: &Caller, p: &Perm) {
        let v = sched::ns::view_of_ns(c.userns());
        self.u32(0, p.key as u32);
        for (at, kind, id) in [(4, 0, p.uid), (8, 1, p.gid), (12, 0, p.cuid), (16, 1, p.cgid)] { self.u32(at, v.from_k_munged(kind, id)); }
        self.u32(20, p.mode);
        self.0[24..26].copy_from_slice(&p.seq.to_ne_bytes());
    }
    fn put(self, to: usize) -> Result<(), isize> { if ua::write_user(to, self.0) { Ok(()) } else { Err(EFAULT) } }
}

/// The owner and mode of the `struct ipc64_perm` an IPC_SET gives.
fn new_perm(c: &Caller, p: &[u8; 48]) -> Result<NewPerm, isize> {
    let u = |at: usize| u32::from_ne_bytes([p[at], p[at + 1], p[at + 2], p[at + 3]]);
    let v = sched::ns::view_of_ns(c.userns());
    Ok(NewPerm { uid: v.to_k(0, u(4)).ok_or(EINVAL)?, gid: v.to_k(1, u(8)).ok_or(EINVAL)?, mode: u(20) })
}

/// A pid as the caller's pid namespace names it; 0 for a process of another one, and for one that is gone (whose number
/// there is not known any more).
fn vpid(pid: u32) -> u32 { sched::pidns::to_v_live(sched::pidns::pidns_of(current_pid()), pid) }

// ── Shared memory ────────────────────────────────────────────────────────────

const SHM_RDONLY: u32 = 0o10000;
const SHM_RND: u32 = 0o20000;
const SHM_REMAP: u32 = 0o40000;
const SHM_EXEC: u32 = 0o100000;

const SHM_LOCK: i32 = 11;
const SHM_UNLOCK: i32 = 12;
const SHM_STAT: i32 = 13;
const SHM_INFO: i32 = 14;
const SHM_STAT_ANY: i32 = 15;

pub fn shmget(key: usize, size: usize, flags: usize) -> isize {
    ret(Caller::current().and_then(|c| shm::get(&c, key as i32, size as u64, flags as u32)))
}

pub fn shmat(id: usize, addr: usize, flags: usize) -> isize {
    match do_shmat(id as i32, addr, flags as u32) { Ok(a) => a as isize, Err(e) => e }
}

fn do_shmat(id: i32, addr: usize, flags: u32) -> Result<usize, isize> {
    let page = mm::buddy::PAGE_SIZE; // SHMLBA
    if id < 0 { return Err(EINVAL); }
    let mut at = addr;
    if at & (page - 1) != 0 {
        if flags & SHM_RND == 0 { return Err(EINVAL); }
        at &= !(page - 1);
        // Rounded down to nothing: not a wish for any address.
        if at == 0 && flags & SHM_REMAP != 0 { return Err(EINVAL); }
    } else if at == 0 && flags & SHM_REMAP != 0 { return Err(EINVAL); }
    let (write, exec) = (flags & SHM_RDONLY == 0, flags & SHM_EXEC != 0);
    // W^X, as for mmap.
    if write && exec { return Err(EINVAL); }
    let c = Caller::current()?;
    let (seg, len) = shm::attach(&c, id, write, exec)?;
    // Kept over the holds of the address space below, so that a failure there does not free the segment's memory inside one.
    let _memory = (*seg).clone();
    if len > ANON_MAP_MAX_BYTES || !vm_limits_admit(len, false) { return Err(ENOMEM); }
    if at != 0 {
        let end = at.checked_add(len).ok_or(EINVAL)?;
        if end > USER_SPACE_END { return Err(ENOMEM); }
    }
    let prot = 1 | if write { 2 } else { 0 } | if exec { 4 } else { 0 };
    let remap = flags & SHM_REMAP != 0;
    if remap && len > UNMAP_CHUNK_PAGES * page { unmap_chunked_reserve(at, len); }
    with_current_address_space_mut(|as_| {
        let at = if at == 0 { mmap_place(as_, 0, len, MmapCand::Any).ok_or(ENOMEM)? }
            else if remap { if !as_.unmap_range(at, len) { return Err(ENOMEM); } at }
            else if as_.range_is_free(at, len) { at } else { return Err(EINVAL) };
        if !as_.map_shm(at, len, prot_to_page_flags(prot), prot as u32, seg) { return Err(ENOMEM); }
        // mprotect can never give a read-only attach write access.
        if !write && !as_.mark_nomaywrite(at, len) { as_.unmap_range(at, len); return Err(ENOMEM); }
        Ok(at)
    }).unwrap_or(Err(EINVAL))
}

/// shmdt(2): every piece of the attachment made at `addr` that is still there, in bounded holds.
pub fn shmdt(addr: usize) -> isize {
    let page = mm::buddy::PAGE_SIZE;
    if addr & (page - 1) != 0 { return EINVAL; }
    // The segment's memory goes, if this was the last hold on it, after the address space is released.
    let mut obj = None;
    loop {
        let mut root = 0;
        let r = with_current_address_space_mut(|as_| {
            root = as_.root();
            let (o, at, len) = as_.shm_piece(addr, UNMAP_CHUNK_PAGES * page, obj.as_ref())?;
            Some((o, as_.unmap(at, len)))
        }).flatten();
        mm::vmm::drain_deferred_own(root);
        match r {
            None => return if obj.is_some() { 0 } else { EINVAL },
            Some((_, false)) => return ENOMEM,
            Some((o, true)) => obj = Some(o),
        }
        irq_window();
    }
}

pub fn shmctl(id: usize, cmd: usize, buf: usize) -> isize { ret(do_shmctl(id as i32, cmd as i32, buf)) }

fn do_shmctl(id: i32, cmd: i32, buf: usize) -> Result<i32, isize> {
    if id < 0 || cmd < 0 { return Err(EINVAL); }
    let c = Caller::current()?;
    match cmd {
        IPC_INFO => {
            let l = ctl::limits(c.ns);
            let mut o = Out::<72>::new();
            for (i, v) in [l.shmmax, 1, l.shmmni as u64, l.shmmni as u64, l.shmall].into_iter().enumerate() { o.u64(8 * i, v); }
            o.put(buf)?;
            Ok(shm::max_index(&c))
        }
        SHM_INFO => {
            let (n, pages, rss) = shm::usage(&c)?;
            let mut o = Out::<48>::new();
            o.u32(0, n as u32);
            o.u64(8, pages);
            o.u64(16, rss);
            o.put(buf)?;
            Ok(shm::max_index(&c))
        }
        IPC_STAT | SHM_STAT | SHM_STAT_ANY => {
            let s = shm::stat(&c, id, cmd != IPC_STAT, cmd == SHM_STAT_ANY)?;
            let mut o = Out::<112>::new();
            o.perm(&c, &s.perm);
            for (at, v) in [(48, s.size), (56, s.atime as u64), (64, s.dtime as u64), (72, s.ctime as u64), (88, s.nattch)] { o.u64(at, v); }
            o.u32(80, vpid(s.cpid));
            o.u32(84, vpid(s.lpid));
            o.put(buf)?;
            Ok(if cmd == IPC_STAT { 0 } else { s.id })
        }
        IPC_SET => {
            let p = ua::read_user::<[u8; 48]>(buf).ok_or(EFAULT)?;
            done(shm::set(&c, id, &new_perm(&c, &p)?))
        }
        IPC_RMID => done(shm::remove(&c, id)),
        SHM_LOCK | SHM_UNLOCK => done(shm::set_locked(&c, id, cmd == SHM_LOCK)),
        _ => Err(EINVAL),
    }
}

/// Once, at boot.
pub fn init() { ipc::init(); }
