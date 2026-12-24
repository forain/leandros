//! Core dumps: the ELF file of a process that a signal ends (core(5)). When one is made and how the process stands still
//! meanwhile: `sched::coredump`. The thread that ends writes it with its own rights, through a descriptor of its own.
//!
//! The file has the notes gdb reads (registers of every thread, process, signal, auxiliary vector, mapped files) and one
//! program header for each mapping. As with Linux's default coredump_filter, the contents of anonymous memory, of private file
//! mappings that were written to and the first page of mapped ELF files are in it; the rest is named only. Pages that were
//! never touched are holes in the file.

use super::*;
use sched::coredump::{ThreadState, FPREGS, NREGS};
use mm::vmm::VmaStat;

const PAGE: usize = mm::buddy::PAGE_SIZE;
const EHDR: usize = 64;
const PHDR: usize = 56;
/// More program headers than that need an extension of the format.
const MAX_LOADS: usize = 0xfff0;
/// Memory goes through a buffer of this size.
const CHUNK: usize = 8 * PAGE;
/// The names of mapped files: Linux stops at 4 MiB.
const MAX_NAMES: usize = 1 << 20;

/// `sched::coredump::Hook`.
pub(super) fn write(signo: u32, info: sched::SigInfo, limit: u64) -> bool {
    let Some(head) = header(signo, info) else { return false };
    if head.bytes.len() as u64 > limit { return false; }
    let Some(mut o) = Out::create(signo, limit) else { return false };
    let done = o.emit(&head.bytes) && o.memory(&head);
    let _ = done; // Cut short by a full disk, the limit or a SIGKILL: what is there is there, as on Linux.
    let begun = o.at != 0;
    close_opened(o.fd);
    if !begun { unlink(&o.path, o.pid); } // no empty file
    begun
}

// ── The file ─────────────────────────────────────────────────────────────────

fn unlink(path: &KPath, pid: u32) { let _ = vfs::handle(&make_vfs_msg(vfs::VFS_UNLINK, &[path.ptr() as u64]), pid); }

struct Out { path: KPath, pid: u32, fd: usize, file: vfs::FileRef, at: u64, end: u64, limit: u64 }

impl Out {
    /// A new file with the name that core_pattern gives, of mode 0600, in place of one that has the name: as on Linux an old
    /// one is unlinked, not overwritten, so that nobody who has it open or linked reads the new contents.
    fn create(signo: u32, limit: u64) -> Option<Out> {
        const O_RDWR: usize = 2;
        const O_EXCL: usize = 0o200;
        const O_CLOEXEC: usize = 0o2000000;
        let pid = current_pid();
        let name = file_name(signo)?;
        let path = resolve_at_path_once(AT_FDCWD, &name, PathMode::Last)?.ok()?;
        if path.other_root { return None; }
        unlink(&path, pid);
        // Never through a link, never a file that somebody else has put there meanwhile.
        let fd = vfs_open_resolved(path.ptr(), OPEN_O_CREAT | O_EXCL | O_RDWR | OPEN_O_NOFOLLOW | O_CLOEXEC, 0o600);
        if fd < 0 { return None; }
        let fd = fd as usize;
        let mut st = [0u64; STAT_SIZE.div_ceil(8)];
        let r = vfs_reply_val(&vfs::handle(&make_vfs_msg(vfs::VFS_FSTAT, &[fd as u64, st.as_mut_ptr() as u64]), pid));
        // A file system without owners or modes would show the memory to everybody.
        if r < 0 || vfs::read_stat_mode(st.as_ptr() as usize) & 0o170677 != 0o100600
            || vfs::read_stat_owner(st.as_ptr() as usize).0 != sched::fsuid_of(pid) {
            close_opened(fd);
            unlink(&path, pid);
            return None;
        }
        Some(Out { path, pid, fd, file: vfs::fd_ref(pid, fd), at: 0, end: 0, limit })
    }

    fn put(&mut self, b: &[u8], at: u64) -> bool {
        if at.checked_add(b.len() as u64).map_or(true, |e| e > self.limit) { return false; }
        let mut done = 0;
        while done < b.len() {
            if sched::signal::fatal_signal_pending() { return false; }
            let n = pwrite_at(self.pid, self.fd, &self.file, b[done..].as_ptr() as usize, b.len() - done, at as usize + done, 1, false, false);
            if n <= 0 { return false; }
            done += (n as usize).min(b.len() - done);
        }
        self.end = self.end.max(at + b.len() as u64);
        true
    }
    fn emit(&mut self, b: &[u8]) -> bool { if !self.put(b, self.at) { return false; } self.at += b.len() as u64; true }

    fn memory(&mut self, h: &Header) -> bool {
        let Some(mut buf) = try_zeroed(CHUNK) else { return false };
        self.at = h.data as u64;
        for l in &h.loads {
            let (mut va, end) = (l.start, l.start + l.dump);
            while va < end {
                let Some(Some((run, n))) = with_current_address_space_mut(|a| a.next_resident(va, end, CHUNK)) else { break };
                // What the program itself may not read stays a hole.
                if unsafe { sched::uaccess::copy_from_user(buf.as_mut_ptr(), run, n) } == 0
                    && !self.put(&buf[..n], self.at + (run - l.start) as u64) { return false; }
                va = run + n;
            }
            if sched::signal::fatal_signal_pending() { return false; }
            self.at += l.dump as u64;
        }
        // A file that ends in a hole still has its whole length.
        self.at <= self.end || self.put(&[0], self.at - 1)
    }
}

/// core_pattern with its `%` items filled in (core(5)).
fn file_name(signo: u32) -> Option<Vec<u8>> {
    let (p, n) = sched::coredump::pattern();
    let p = &p[..n];
    let mut o = Text { v: Vec::new(), oom: false };
    let tgid = sched::current_tgid();
    let mut i = 0;
    while i < p.len() {
        let c = p[i];
        i += 1;
        if c != b'%' { o.b(&[c]); continue; }
        let Some(&c) = p.get(i) else { break };
        i += 1;
        match c {
            b'%' => o.b(b"%"),
            b'p' => o.num(sched::pidns::self_v(tgid) as u64),
            b'P' => o.num(tgid as u64),
            b'i' => o.num(sched::pidns::self_v(current_pid()) as u64),
            b'I' => o.num(current_pid() as u64),
            b'u' => o.num(sched::current_uid() as u64),
            b'g' => o.num(sched::rgid_of(current_pid()) as u64),
            b'd' => o.num(1),
            b's' => o.num(signo as u64),
            b'c' => o.num(sched::rlimit_of(tgid, sched::task::RLIMIT_CORE)),
            b't' => o.num(sched::realtime_ns() / 1_000_000_000),
            b'h' => { let ((h, l), _) = sched::ns::uts_names(sched::ns::utsns_of(current_pid())); o.name(&h[..l]); }
            b'e' => { let mut c = [0u8; 15]; let l = sched::comm_of(current_pid(), &mut c); o.name(&c[..l]); }
            b'f' | b'E' => {
                let mut e = try_zeroed(KPATH_MAX)?;
                let l = sched::exe_path(tgid, &mut e).unwrap_or(0).min(e.len());
                let e = &e[..l];
                o.name(if c == b'E' { e } else { e.rsplit(|&b| b == b'/').next().unwrap_or(e) });
            }
            // Anything else is left out, as on Linux.
            _ => {}
        }
    }
    if o.v.is_empty() { o.b(b"core"); }
    (!o.oom && o.v.len() < KPATH_MAX).then_some(o.v)
}

struct Text { v: Vec<u8>, oom: bool }
impl Text {
    fn b(&mut self, b: &[u8]) {
        if self.oom || self.v.try_reserve(b.len()).is_err() { self.oom = true; return; }
        self.v.extend_from_slice(b);
    }
    fn num(&mut self, mut n: u64) {
        let (mut d, mut i) = ([0u8; 20], 20);
        loop { i -= 1; d[i] = b'0' + (n % 10) as u8; n /= 10; if n == 0 { break; } }
        self.b(&d[i..]);
    }
    /// A string that others chose: it can name no other directory (Linux `cn_esc_printf`).
    fn name(&mut self, s: &[u8]) {
        if s == b"." || s == b".." { self.b(if s.len() == 1 { b"!" } else { b"!." }); return; }
        for &c in s { self.b(&[if c == b'/' { b'!' } else { c }]); }
    }
    fn u32(&mut self, v: u32) { self.b(&v.to_ne_bytes()); }
    fn u64(&mut self, v: u64) { self.b(&v.to_ne_bytes()); }
    fn pad(&mut self, to: usize) { while self.v.len() % to != 0 && !self.oom { self.b(&[0]); } }

    /// One note: its body, and padding.
    fn note(&mut self, owner: &[u8], kind: u32, body: impl FnOnce(&mut Text)) {
        self.u32(owner.len() as u32);
        let at = self.v.len();
        self.u32(0);
        self.u32(kind);
        self.b(owner);
        self.pad(4);
        let from = self.v.len();
        body(self);
        let n = (self.v.len() - from) as u32;
        if let Some(d) = self.v.get_mut(at..at + 4) { d.copy_from_slice(&n.to_ne_bytes()); }
        self.pad(4);
    }
}

// ── What comes before the memory ─────────────────────────────────────────────

struct Load { start: usize, len: usize, dump: usize, prot: u32 }
struct Header { bytes: Vec<u8>, loads: Vec<Load>, data: usize }

/// How much of the mapping goes into the file.
fn dump_size(v: &VmaStat) -> usize {
    let len = v.end - v.start;
    // The vDSO, for the unwinder; no other device.
    if v.device { return if v.start == mm::vmm::VDSO_VA { len } else { 0 }; }
    if v.nodump { return 0; }
    let file = v.file_backed || v.vmo != 0;
    if !file { return if v.rss != 0 { len } else { 0 }; }
    // An eager copy of a file does not know which pages were written.
    let copy = v.file_cap == 0 && v.vmo == 0;
    if !v.shared && (v.anon != 0 || copy && v.prot & 2 != 0) { return len; }
    let mut magic = [0u8; 4];
    if v.file_off == 0 && v.prot & 1 != 0
        && unsafe { sched::uaccess::copy_from_user(magic.as_mut_ptr(), v.start, 4) } == 0 && magic == *b"\x7fELF" { return PAGE.min(len); }
    0
}

/// The mappings, a piece at a time: nothing is allocated with the address space held.
fn mappings() -> Option<Vec<VmaStat>> {
    let pid = current_pid();
    let mut all: Vec<VmaStat> = Vec::new();
    let mut ahead = mm::vmm::VmaAhead::new(0)?;
    let mut cur = mm::vmm::CensusCursor::default();
    loop {
        all.try_reserve(64).ok()?;
        let room = all.capacity();
        let end = sched::proc_vma_census(pid, true, &mut cur, &mut ahead, &mut |v| { all.push(*v); all.len() < room }).ok()?;
        if end || all.len() >= MAX_LOADS { all.truncate(MAX_LOADS); return Some(all); }
    }
}

fn header(signo: u32, info: sched::SigInfo) -> Option<Header> {
    let maps = mappings()?;
    let mut loads: Vec<Load> = Vec::new();
    loads.try_reserve_exact(maps.len()).ok()?;
    for v in &maps { loads.push(Load { start: v.start, len: v.end - v.start, dump: dump_size(v), prot: v.prot }); }

    let mut n = Text { v: Vec::new(), oom: false };
    let ids = Ids::current();
    let mut first = true;
    let end = sched::coredump::state_deadline();
    for pid in sched::coredump::threads()? {
        let Some(t) = sched::coredump::thread_state(pid, end) else { continue };
        n.note(b"CORE\0", 1, |o| prstatus(o, &t, &ids, signo));
        if first {
            n.note(b"CORE\0", 3, |o| prpsinfo(o, &ids));
            let mut si = [0u8; 128];
            sched::signal::write_siginfo(&mut si, 0, signo, info);
            n.note(b"CORE\0", 0x5349_4749, |o| o.b(&si));
            if let Some((a, l)) = auxv() { n.note(b"CORE\0", 6, |o| o.b(&a[..l])); }
            files(&mut n, &maps)?;
        }
        n.note(b"CORE\0", 2, |o| o.b(&t.fp));
        #[cfg(target_arch = "aarch64")]
        n.note(b"LINUX\0", 0x401, |o| o.u64(t.tls));
        first = false;
    }

    let notes_at = EHDR + PHDR * (loads.len() + 1);
    let data = (notes_at + n.v.len() + PAGE - 1) & !(PAGE - 1);
    let mut o = Text { v: Vec::new(), oom: n.oom };
    if o.v.try_reserve_exact(data).is_err() { return None; }
    // Elf64_Ehdr: 64 bits, this byte order, ET_CORE.
    o.b(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    let machine: u16 = if cfg!(target_arch = "x86_64") { 62 } else { 183 };
    o.b(&4u16.to_ne_bytes()); o.b(&machine.to_ne_bytes()); o.u32(1);
    o.u64(0); o.u64(EHDR as u64); o.u64(0); o.u32(0);
    for h in [EHDR as u16, PHDR as u16, loads.len() as u16 + 1, 0, 0, 0] { o.b(&h.to_ne_bytes()); }
    let phdr = |o: &mut Text, kind: u32, flags: u32, x: [u64; 6]| { o.u32(kind); o.u32(flags); for v in x { o.u64(v); } };
    phdr(&mut o, 4, 0, [notes_at as u64, 0, 0, n.v.len() as u64, 0, 4]);
    let mut at = data as u64;
    for l in &loads {
        // PF_R and PF_X are the other way round than PROT_READ and PROT_EXEC.
        let flags = (l.prot & 1) << 2 | l.prot & 2 | l.prot >> 2 & 1;
        phdr(&mut o, 1, flags, [at, l.start as u64, 0, l.dump as u64, l.len as u64, PAGE as u64]);
        at += l.dump as u64;
    }
    o.b(&n.v);
    o.pad(PAGE);
    (!o.oom && o.v.len() == data).then_some(Header { bytes: o.v, loads, data })
}

/// The numbers of the process, as it sees them itself.
struct Ids { ppid: u32, pgid: u32, sid: u32 }
impl Ids {
    fn current() -> Ids {
        let (pid, seen) = (current_pid(), |k: u32| sched::pidns::to_v(sched::pidns::cur(), k));
        Ids { ppid: sys_getppid().max(0) as u32, pgid: seen(sched::pgid_of(pid).unwrap_or(0)), sid: seen(sched::current_sid()) }
    }
}

/// `struct elf_prstatus`.
fn prstatus(o: &mut Text, t: &ThreadState, ids: &Ids, signo: u32) {
    let from = o.v.len();
    o.u32(signo); o.u32(0); o.u32(0);
    o.b(&(signo as u16).to_ne_bytes()); o.b(&[0; 2]);
    o.u64(t.sigpend); o.u64(t.sighold);
    for v in [sched::pidns::self_v(t.pid), ids.ppid, ids.pgid, ids.sid] { o.u32(v); }
    for ns in [t.user_ns, t.sys_ns, 0, 0] { o.u64(ns / 1_000_000_000); o.u64(ns % 1_000_000_000 / 1000); }
    for r in t.regs { o.u64(r); }
    o.u32(1); o.u32(0);
    debug_assert!(o.oom || o.v.len() - from == 120 + NREGS * 8);
}

/// `struct elf_prpsinfo`.
fn prpsinfo(o: &mut Text, ids: &Ids) {
    o.b(&[0, b'R', 0, 0, 0, 0, 0, 0]);
    o.u64(0);
    o.u32(sched::current_uid()); o.u32(sched::rgid_of(current_pid()));
    for v in [sched::pidns::self_v(sched::current_tgid()), ids.ppid, ids.pgid, ids.sid] { o.u32(v); }
    let (mut c, mut name, mut args) = ([0u8; 15], [0u8; 16], [0u8; 80]);
    let l = sched::comm_of(current_pid(), &mut c);
    name[..l].copy_from_slice(&c[..l]);
    if sched::exe_path(sched::current_tgid(), &mut args[..79]).is_none() { args[..l].copy_from_slice(&c[..l]); }
    o.b(&name); o.b(&args);
}

/// The auxiliary vector from the stack, where `execve` put it: its bytes up to the end mark.
fn auxv() -> Option<([u8; 512], usize)> {
    let at = with_current_address_space_mut(|a| a.auxv).filter(|&a| a != 0)?;
    let mut b = [0u8; 512];
    if unsafe { sched::uaccess::copy_from_user(b.as_mut_ptr(), at, b.len()) } != 0 { return None; }
    let end = b.chunks_exact(16).position(|e| e[..8] == [0; 8])?;
    Some((b, (end + 1) * 16))
}

/// NT_FILE: which file each mapping is of.
fn files(o: &mut Text, maps: &[VmaStat]) -> Option<()> {
    let mut names = Text { v: Vec::new(), oom: false };
    let mut rows = Text { v: Vec::new(), oom: false };
    let mut count = 0u64;
    let mut name = try_zeroed(KPATH_MAX)?;
    for v in maps {
        if v.file_cap == 0 && v.vmo == 0 || names.v.len() > MAX_NAMES { continue; }
        let l = if v.file_cap != 0 { mm::vmm::file_name(v.file_cap, &mut name) } else { vfs::vmo_name(v.vmo, &mut name) };
        if l == 0 { continue; }
        for x in [v.start as u64, v.end as u64, v.file_off / PAGE as u64] { rows.u64(x); }
        names.b(&name[..l.min(name.len())]);
        names.b(&[0]);
        count += 1;
    }
    if names.oom || rows.oom { return None; }
    if count != 0 {
        o.note(b"CORE\0", 0x4649_4c45, |o| { o.u64(count); o.u64(PAGE as u64); o.b(&rows.v); o.b(&names.v); });
    }
    Some(())
}
const _: () = assert!(FPREGS >= 512);
