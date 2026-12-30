//! Text of the `/proc/<pid>` files made from a process's address space: `maps`, `smaps`, `smaps_rollup`, `cmdline`, `environ`.
//!
//! They grow with the process, so they are made about one page at a time ([`fscore::synth::Kind::Seq`]). `maps` and `smaps`
//! continue at the next address, `cmdline` and `environ` at the next byte. Nothing here asks for more than two pages in a row,
//! and nothing panics: no memory is ENOMEM for the reader.
use alloc::vec::Vec;
use fscore::synth::{try_box, SeqCur};
use fscore::text::Text;
use mm::vmm::{CensusCursor, VmaAhead, VmaStat};

use crate::{try_zeroed, HOST_PATH_MAX, PATH_MAX};

const ENOMEM: i32 = -12;
const PIECE: usize = 4096;

/// Which memory map file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MapsKind { Maps, Smaps, Rollup }

/// Text appended to `out` within its capacity; the first record of a piece may enlarge it.
struct W<'a> { out: &'a mut Vec<u8>, grow: bool, full: bool, oom: bool }
impl W<'_> {
    fn s(&mut self, t: &[u8]) {
        if self.full || self.oom { return; }
        if self.out.capacity() - self.out.len() < t.len() {
            if !self.grow { self.full = true; return; }
            if self.out.try_reserve(t.len()).is_err() { self.oom = true; return; }
        }
        self.out.extend_from_slice(t);
    }
    fn hex(&mut self, mut v: usize, width: usize) {
        let mut d = [b'0'; 16]; let mut n = 0;
        while v > 0 || n < width { d[15 - n] = b"0123456789abcdef"[v & 15]; v >>= 4; n += 1; if n == 16 { break; } }
        self.s(&d[16 - n..]);
    }
    fn kb(&mut self, key: &[u8], bytes: usize) {
        self.s(key);
        let mut d = [b' '; 20]; let mut n = d.len(); let mut v = bytes / 1024;
        loop { n -= 1; d[n] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
        self.s(&d[n.min(12)..]); // right-aligned in 8 columns
        self.s(b" kB\n");
    }
}

/// What a `maps` / `smaps` pass keeps between its pieces: the order of the next mappings (checked against the table before use)
/// and room for their figures. Never the figures themselves: those are of the moment the piece is made.
struct Walk { ahead: VmaAhead, wide: bool, stats: Vec<VmaStat> }

/// Next piece of `maps` or `smaps` of `pid`, or the whole of `smaps_rollup`. Mappings are named as on Linux: the file's path,
/// a memfd as `/memfd:<name> (deleted)`, `[heap]`, `[stack]`, `[vvar]` and `[vdso]`. An address space that is gone ends the text.
///
/// The census runs under the target's address-space `busy` flag and only copies the per-VMA figures out; formatting and
/// naming happen after it is released (naming takes registry and tmpfs locks, which are never taken under `busy`).
pub(crate) fn maps_next(pid: u32, kind: MapsKind, c: &mut SeqCur, out: &mut Vec<u8>) -> Result<bool, i32> {
    if kind == MapsKind::Rollup { return rollup(pid, out).map(|_| false); }
    let smaps = kind == MapsKind::Smaps;
    let mut aux = c.aux.take();
    let w = match aux.as_mut().and_then(|a| a.downcast_mut::<Walk>()) {
        Some(w) => {
            // A process with many mappings: look further ahead per scan of its table, if there is memory for that.
            if !w.wide && w.ahead.more() { w.wide = true; w.ahead = VmaAhead::new(2048).ok_or(ENOMEM)?; }
            w
        }
        None => {
            let mut stats = Vec::new();
            let want = if smaps { 10 } else { 2 * PIECE / core::mem::size_of::<VmaStat>() };
            stats.try_reserve_exact(want).map_err(|_| ENOMEM)?;
            aux = Some(try_box(Walk { ahead: VmaAhead::new(0).ok_or(ENOMEM)?, wide: false, stats }).ok_or(ENOMEM)?);
            aux.as_mut().and_then(|a| a.downcast_mut::<Walk>()).ok_or(ENOMEM)?
        }
    };
    let mut cur = CensusCursor { next_start: c.pos as usize, ..Default::default() };
    let mut name = Vec::new();
    let more = 'piece: loop {
        w.stats.clear();
        // About what the piece can still take (a line has 50 characters or more, a smaps record 430): what does not fit is counted for nothing.
        let room = ((out.capacity() - out.len()) / if smaps { 430 } else { 50 } + 1).min(w.stats.capacity());
        let stats = &mut w.stats;
        let end = sched::proc_vma_census(pid, smaps, &mut cur, &mut w.ahead, &mut |v| { stats.push(*v); stats.len() < room }).unwrap_or(true);
        for v in &w.stats {
            let mark = out.len();
            let mut t = W { grow: mark == 0, out: &mut *out, full: false, oom: false };
            maps_line(&mut t, v, &mut name)?;
            if smaps { smaps_rows(&mut t, v, if v.locked { v.pss_bytes } else { 0 }); }
            if t.oom { return Err(ENOMEM); }
            if t.full { out.truncate(mark); break 'piece true; }
            c.pos = v.end as u64;
        }
        if end { break false; }
    };
    c.aux = aux;
    Ok(more)
}

/// The path of a mapped file or the name of a memfd into `name`, which gets its memory here: most mappings have neither.
fn vma_name(v: &VmaStat, name: &mut Vec<u8>) -> Result<usize, i32> {
    if v.file_cap == 0 && v.vmo == 0 { return Ok(0); }
    // A name can be two pages long; a shorter buffer does while it does not come back full.
    if name.is_empty() { *name = match try_zeroed(HOST_PATH_MAX) { Some(n) => n, None => try_zeroed(PATH_MAX).ok_or(ENOMEM)? }; }
    let n = if v.file_cap != 0 { mm::vmm::file_name(v.file_cap, name) } else { crate::vmo_name(v.vmo, name) };
    if n == name.len() && n < HOST_PATH_MAX { return Err(ENOMEM); } // perhaps cut: no memory for the longer buffer
    Ok(n)
}

fn maps_line(w: &mut W, v: &VmaStat, name: &mut Vec<u8>) -> Result<(), i32> {
    let n = vma_name(v, name)?;
    // The fixed part is made in one go: three numbers of at most 16 digits, one of 10 and 14 characters between them.
    let (mut l, mut k) = ([b' '; 80], 0usize);
    let hex = |l: &mut [u8; 80], k: &mut usize, x: usize| {
        let d = (16 - x.leading_zeros() as usize / 4).max(8);
        for i in 0..d { l[*k + i] = b"0123456789abcdef"[x >> (4 * (d - 1 - i)) & 15]; }
        *k += d;
    };
    hex(&mut l, &mut k, v.start);
    l[k] = b'-'; k += 1;
    hex(&mut l, &mut k, v.end);
    // The vDSO and its data page are device mappings here; they read as Linux's private ones.
    let (vd, prot) = match v.start {
        mm::vmm::VVAR_VA if v.device => (&b"[vvar]"[..], 1),
        mm::vmm::VDSO_VA if v.device => (&b"[vdso]"[..], 5),
        _ => (&b""[..], v.prot),
    };
    l[k + 1] = if prot & 1 != 0 { b'r' } else { b'-' };
    l[k + 2] = if prot & 2 != 0 { b'w' } else { b'-' };
    l[k + 3] = if prot & 4 != 0 { b'x' } else { b'-' };
    l[k + 4] = if v.shared && vd.is_empty() { b's' } else { b'p' };
    k += 6;
    hex(&mut l, &mut k, if v.file_backed || v.vmo != 0 { v.file_off as usize } else { 0 });
    l[k..k + 7].copy_from_slice(b" 00:00 ");
    k += 7;
    // A System V segment: its identifier as the inode, its key as the name.
    let mut seg = *b"/SYSV00000000 (deleted)";
    let mut ino = v.sysv.map_or(0, |(_, id)| id.max(0) as u32);
    let mut div = 1;
    while ino / div >= 10 { div *= 10; }
    while div != 0 { l[k] = b'0' + (ino / div) as u8; k += 1; ino %= div; div /= 10; }
    if let Some((key, _)) = v.sysv { for i in 0..8 { seg[5 + i] = b"0123456789abcdef"[(key as u32 >> (28 - 4 * i) & 15) as usize]; } }
    let label: &[u8] = if n > 0 { &name[..n] } else if !vd.is_empty() { vd } else if v.is_stack { b"[stack]" } else if v.is_heap { b"[heap]" }
        else if v.sysv.is_some() { &seg } else { b"" };
    if label.is_empty() {
        l[k] = b'\n';
        w.s(&l[..k + 1]);
    } else {
        // Linux pads the fixed part to 72 columns, then one space.
        w.s(&l[..73]);
        w.s(label);
        w.s(b"\n");
    }
    Ok(())
}

/// `locked`: how much of the memory is locked, in bytes.
fn smaps_rows(w: &mut W, v: &VmaStat, locked: usize) {
    let pg = 4096usize;
    w.kb(b"Size:           ", v.end - v.start);
    w.kb(b"KernelPageSize: ", pg);
    w.kb(b"MMUPageSize:    ", pg);
    w.kb(b"Rss:            ", v.rss * pg);
    w.kb(b"Pss:            ", v.pss_bytes);
    w.kb(b"Shared_Clean:   ", 0);
    w.kb(b"Shared_Dirty:   ", v.shared_pages * pg);
    w.kb(b"Private_Clean:  ", 0);
    w.kb(b"Private_Dirty:  ", (v.rss - v.shared_pages.min(v.rss)) * pg);
    w.kb(b"Referenced:     ", v.rss * pg);
    w.kb(b"Anonymous:      ", v.anon * pg);
    w.kb(b"Swap:           ", 0);
    w.kb(b"SwapPss:        ", 0);
    w.kb(b"Locked:         ", locked);
}

/// The totals over all mappings; empty when the process has no address space.
fn rollup(pid: u32, out: &mut Vec<u8>) -> Result<(), i32> {
    let (mut tot, mut locked) = (VmaStat::default(), 0);
    let (mut lo, mut hi) = (usize::MAX, 0usize);
    let (mut cur, mut ahead) = (CensusCursor::default(), VmaAhead::new(2048).ok_or(ENOMEM)?);
    let r = sched::proc_vma_census(pid, true, &mut cur, &mut ahead, &mut |v| {
        lo = lo.min(v.start); hi = hi.max(v.end);
        tot.rss += v.rss; tot.anon += v.anon; tot.shared_pages += v.shared_pages;
        tot.pss_bytes += v.pss_bytes;
        if v.locked { locked += v.pss_bytes; }
        tot.end += v.end - v.start;
        true
    });
    if r.is_err() && hi == 0 { return Ok(()); }
    if lo == usize::MAX { lo = 0; }
    let mut w = W { out, grow: true, full: false, oom: false };
    w.hex(lo, 8); w.s(b"-"); w.hex(hi, 8);
    w.s(b" ---p 00000000 00:00 0                          [rollup]\n");
    smaps_rows(&mut w, &tot, locked);
    if w.oom { Err(ENOMEM) } else { Ok(()) }
}

/// Next piece of `cmdline` / `environ` of `pid`: the strings the process was exec'd with, read back from its stack
/// (`sched::read_proc_args`), NUL-separated. Kernel tasks have an empty cmdline (ps then shows `[comm]`); a process that never
/// exec'd shows its executable path; a zombie has no address space left and reads empty (Linux mm == NULL).
pub(crate) fn args_next(pid: u32, environ: bool, c: &mut SeqCur, out: &mut Vec<u8>) -> Result<bool, i32> {
    if matches!(sched::proc_stat_of(pid), Some((_, _, _, b'Z'))) { return Ok(false); }
    match sched::read_proc_args(pid, environ, c.pos as usize, out) {
        Some(Some(more)) => { c.pos += out.len() as u64; Ok(more) }
        Some(None) if !environ => {
            let mut exe = try_zeroed(PATH_MAX).ok_or(ENOMEM)?;
            let n = sched::exe_path(sched::tgid_of(pid), &mut exe).unwrap_or(0);
            let p: &[u8] = if n > 0 { &exe[..n] } else { b"/bin/init" };
            out.try_reserve(p.len() + 1).map_err(|_| ENOMEM)?;
            out.extend_from_slice(p);
            out.push(0);
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// All pieces of a producer as one [`Text`] (`cmdline`, whose snapshot is kept in a tmpfs slot).
pub(crate) fn whole(next: impl Fn(&mut SeqCur, &mut Vec<u8>) -> Result<bool, i32>) -> Text {
    let (mut t, mut c, mut b) = (Text::new(), SeqCur::default(), Vec::new());
    loop {
        b.clear();
        if b.try_reserve_exact(PIECE).is_err() { t.set_oom(); return t; }
        match next(&mut c, &mut b) {
            Ok(more) => { t.extend_from_slice(&b); if !more || t.oom() { return t; } }
            Err(_) => { t.set_oom(); return t; }
        }
    }
}
