//! Wrong owner entries in the segment summaries (SSA), put right on request: mount option `ssafix`, boot option `f2fs.ssafix=1`.
//!
//! The import of a Linux checkpoint took over too few owner entries of logs that Linux had filled in old segments (until
//! 739376f01). A valid block whose entry is empty, or names what was there before, is nothing to this server, which does not
//! clean by the SSA. Linux's cleaner does: such an entry makes it ask for fsck.f2fs (CP_FSCK_FLAG), and its segment never
//! gets free. `fsck.f2fs -f` in Linux repairs them; this walk is for a volume that does not get there. Off, which is the
//! default, it reads and writes nothing, and no checkpoint has the mark below.
//!
//! The rule: with the walk a volume is never worse off than without it.
//! - It reads with buffers of its own and without the volume's lock, where the cache does not have a block. A block that cannot be read,
//!   or a node with a wrong checksum, is passed over. It says nothing about the volume: only this walk wanted it.
//! - What it finds that way is a candidate, no more. An entry is changed under the lock, with every block looked at again, and only
//!   when the owner that it names does not have the block at that place any more. Two nodes that name one block, a
//!   block that the SIT has as free, a node among data or data among nodes: that is damage, and stays as it is.
//! - A commit block says that the entries are right only when nothing was passed over and nothing left. The mark is tied to the version and
//!   Linux carries it on. It saves the next walk, nothing else.
//! - A walk that does not get to the end leaves its place in the commit block: all nodes in front of that block of the file table were
//!   looked at, and nothing was passed over or left. The corrections up to there are in the same checkpoint or an older one. The next
//!   walk begins there. The first block with something passed over or left holds the place back, so it is looked at again.
//!
//! A block that no file has is not looked at.

use super::*;
use alloc::vec::Vec;

/// u32: CRC over the checkpoint version and a tag. In the private area, after `resv::CP_RESV_SIG`.
pub(crate) const CP_SSA_SIG: usize = 2076;
const _: () = assert!(CP_SSA_SIG == resv::CP_RESV_SIG + 4);

/// u32: how many blocks of the file table a walk that is not done has behind it (none: 0), and after it a u32: CRC over the checkpoint
/// version, that number and a tag. An older kernel ignores both and writes zeros.
pub(crate) const CP_SSA_AT: usize = CP_SSA_SIG + 4;

fn at_sig(ver: &[u8], at: &[u8]) -> [u8; 4] {
    let mut f = *b"\0\0\0\0\0\0\0\0\0\0\0\0SSA-PART";
    f[..8].copy_from_slice(&ver[..8]);
    f[8..12].copy_from_slice(&at[..4]);
    lxchain::linux_crc(&f).to_le_bytes()
}

/// Write the place `at` into commit block `b` (its version is in place).
pub(crate) fn set_place(b: &mut [u8; BLOCK_SIZE], at: u32) {
    if at == 0 { return; }
    w32(b, CP_SSA_AT, at);
    let s = at_sig(&b[CP_VER..], &b[CP_SSA_AT..]);
    b[CP_SSA_AT + 4..CP_SSA_AT + 8].copy_from_slice(&s);
}

/// The place in commit block `b`; 0: none. `foreign` and `big_cp` as for [`known_good`].
pub(crate) fn place_in(b: &[u8; BLOCK_SIZE], foreign: bool, big_cp: bool) -> u32 {
    if foreign && big_cp { return 0; }
    let ver = &b[if foreign { CP_OWN_VER } else { CP_VER }..];
    if b[CP_SSA_AT + 4..CP_SSA_AT + 8] == at_sig(ver, &b[CP_SSA_AT..]) { r32(b, CP_SSA_AT) } else { 0 }
}

fn sig(ver: &[u8]) -> [u8; 4] {
    let mut f = *b"\0\0\0\0\0\0\0\0SSA-GOOD";
    f[..8].copy_from_slice(&ver[..8]);
    lxchain::linux_crc(&f).to_le_bytes()
}

/// Mark commit block `b` (its version is in place): a walk found every owner entry right, or made it so.
pub(crate) fn set_mark(b: &mut [u8; BLOCK_SIZE]) {
    let s = sig(&b[CP_VER..]);
    b[CP_SSA_SIG..CP_SSA_SIG + 4].copy_from_slice(&s);
}

/// Does commit block `b` say so? `foreign`: Linux or its tools wrote it. They keep the entries right and the private area as it
/// was, so the mark of the last checkpoint of ours counts. Not when their version bitmaps are in its place (`big_cp`).
pub(crate) fn known_good(b: &[u8; BLOCK_SIZE], foreign: bool, big_cp: bool) -> bool {
    if foreign && big_cp { return false; }
    b[CP_SSA_SIG..CP_SSA_SIG + 4] == sig(&b[if foreign { CP_OWN_VER } else { CP_VER }..])
}

/// What a walk did.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub(crate) struct Report {
    /// Entries put right.
    pub fixed: u32,
    /// Blocks that could not be read, or whose checksum is wrong.
    pub unread: u32,
    /// Places that do not fit together, left as they are.
    pub left: u32,
}

/// The volume is gone, may not be written any more, or its disk has too many bad blocks: the walk ends.
struct Stop;
/// More unreadable blocks than this: such a disk is not to be read from end to end now.
const UNREAD_MAX: usize = 64;
/// A node that moved this often while the walk looked for it counts as left.
const MOVES_MAX: usize = 8;

struct Walk {
    port: u32,
    rep: Report,
    /// The block of the file table it began with.
    from: u32,
    /// Blocks that could not be read. Never asked for again: a bad sector may take seconds each time.
    bad: Vec<u64>,
    /// Blocks of the SIT and the SSA seen last, and the next place to use.
    tables: [(u64, Vec<u8>); 16],
    turn: usize,
}

/// A main-area block as `(segment, place in it)`.
fn place(sb: &SbInfo, a: u32) -> Option<(u32, usize)> {
    let rel = a.checked_sub(sb.main_blkaddr)?;
    let (seg, k) = (rel / sb.blocks_per_seg, (rel % sb.blocks_per_seg) as usize);
    (seg < sb.seg_cnt_main).then_some((seg, k))
}
fn sit_at(sb: &SbInfo, seg: u32, k: usize) -> (u64, usize) {
    (sb.sit_addr(seg / SIT_PER_BLK as u32) as u64, seg as usize % SIT_PER_BLK * SIT_ENTRY_SIZE + SIT_VMAP_OFF + k / 8)
}
fn nat_at(sb: &SbInfo, nid: u32) -> (u64, usize) {
    (sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as u64, nid as usize % NAT_ENTRY_PER_BLK * NAT_ENTRY_SIZE)
}
fn nids(sb: &SbInfo) -> u64 { sb.seg_cnt_nat as u64 / 2 * sb.blocks_per_seg as u64 * NAT_ENTRY_PER_BLK as u64 }

/// How many block addresses node block `b` has; None: it is not node `nid`.
fn slots(b: &[u8], nid: u32) -> Option<usize> {
    let (ino, ofs) = (footer_ino(b), r32(b, NODE_FOOTER + 8) >> 3);
    if footer_nid(b) != nid || ino == 0 || (ino == nid) != (ofs == 0) { return None; }
    Some(if ino == nid { inode_max_direct(b) } else if ofs == NODE_OFS_XATTR || lxchain::lx_ofs_indirect(ofs) { 0 } else { ADDRS_PER_BLOCK })
}
fn slot(b: &[u8], nid: u32, i: usize) -> u32 { if footer_ino(b) == nid { inode_get_blkaddr(b, i) } else { dnode_get_blkaddr(b, i) } }

/// Does the volume want the walk, and may it be written?
fn wanted(ms: &MountState) -> bool { ms.ssa_want && !ms.ssa_ok && !ms.read_only && !ms.unmounting && !io_err(ms.dev) }

/// What `judge` found out about a candidate. All blocks it goes by must be in the cache: `Need` names one that is not.
enum Verdict { Need(u64), Fine, Left, Fixed }

/// Block `a` is that of node `nid`, or in its slot `i`: put its entry right if everything says so. The volume's lock is held.
fn judge(ms: &mut MountState, nid: u32, i: Option<usize>, a: u32) -> Verdict {
    macro_rules! blk { ($at:expr) => {{ let at = $at; match ms.cache.find(at) { Some(k) => &ms.cache.data(k)[..], None => return Verdict::Need(at) } }} }
    let sb = ms.sb;
    let (nb, no) = nat_at(&sb, nid);
    let (ver, at) = { let b = blk!(nb); (b[no], r32(b, no + 5)) };
    // Changed since it was read: who did that wrote the entry, too.
    if place(&sb, at).is_none() { return Verdict::Fine; }
    {
        let b = blk!(at as u64);
        let Some(n) = slots(b, nid) else { return Verdict::Left };
        if match i { None => at != a, Some(i) => i >= n || slot(b, nid, i) != a } { return Verdict::Fine; }
    }
    let Some((seg, k)) = place(&sb, a) else { return Verdict::Left };
    let (tb, to) = sit_at(&sb, seg, k);
    if blk!(tb)[to] & sit_vbit(k) == 0 { return Verdict::Left; }
    let Some(sum) = ssa_blk(ms, seg) else { return Verdict::Left };
    let (on, over, oo, kind) = { let b = blk!(sum); let e = k * SSA_ENTRY; (r32(b, e), b[e + 4], r16(b, e + 5) as usize, b[SSA_FOOTER] != 0) };
    if kind != i.is_none() { return Verdict::Left; }
    if on == nid && oo == i.unwrap_or(0) && (i.is_none() || over == ver) { return Verdict::Fine; }
    // The owner that is there now: does it still have the block?
    if on != 0 && (on as u64) < nids(&sb) {
        let (nb, no) = nat_at(&sb, on);
        let oat = r32(blk!(nb), no + 5);
        if place(&sb, oat).is_some() {
            let b = blk!(oat as u64);
            let Some(n) = slots(b, on) else { return Verdict::Left };
            if (oat == a && oo == 0) || (oo < n && slot(b, on, oo) == a) { return Verdict::Left; }
        }
    }
    // (every block is there, so this reads nothing)
    tracked(ms, &mut |ms: &mut MountState| ssa_set(ms, a, nid, i.unwrap_or(0) as u16, Some(ver)));
    Verdict::Fixed
}

impl Walk {
    fn unread(&mut self, at: u64) -> Result<(), Stop> {
        self.rep.unread += 1;
        if self.bad.len() >= UNREAD_MAX || self.bad.try_reserve(1).is_err() { return Err(Stop); }
        self.bad.push(at);
        Ok(())
    }

    /// Block `at` as it is now. None: it cannot be read, or (`node`) it is an inode with a wrong checksum.
    fn look(&mut self, at: u64, node: bool) -> Result<Option<Vec<u8>>, Stop> {
        let (dev, seed) = {
            let g = lock_vol(self.port).ok_or(Stop)?;
            if !wanted(&g) { return Err(Stop); }
            if let Some(k) = g.cache.find(at) {
                let mut v = Vec::new();
                if v.try_reserve_exact(BLOCK_SIZE).is_err() { return Err(Stop); }
                v.extend_from_slice(&g.cache.data(k)[..]);
                return Ok(Some(v));
            }
            (g.dev, g.cache.icsum)
        };
        if self.bad.contains(&at) { return Ok(None); }
        let (b, ok) = fetch_read(dev, FetchRange { blk: at, n: 1 }).ok_or(Stop)?;
        if ok && seed.filter(|_| node).is_none_or(|(seed, _)| icsum_fits(seed, (&b[..]).try_into().unwrap())) { return Ok(Some(b)); }
        self.unread(at)?;
        Ok(None)
    }

    /// The same for a block of the SIT or the SSA. It may be older than now: enough to find candidates.
    fn table(&mut self, at: u64) -> Result<Option<usize>, Stop> {
        if let Some(k) = self.tables.iter().position(|t| t.0 == at && !t.1.is_empty()) { return Ok(Some(k)); }
        let Some(b) = self.look(at, false)? else { return Ok(None) };
        let k = self.turn;
        self.turn = (k + 1) % self.tables.len();
        self.tables[k] = (at, b);
        Ok(Some(k))
    }

    /// Does the entry of block `a`, or the block itself, not fit node `nid` that has it (in slot `i`)? Not when nothing can be said.
    fn suspect(&mut self, sb: &SbInfo, ssa0: u64, nid: u32, ver: u8, i: Option<usize>, a: u32) -> Result<bool, Stop> {
        let Some((seg, k)) = place(sb, a) else { return Ok(true) };
        let (tb, to) = sit_at(sb, seg, k);
        let Some(t) = self.table(tb)? else { return Ok(false) };
        if self.tables[t].1[to] & sit_vbit(k) == 0 { return Ok(true); }
        let Some(t) = self.table(ssa0 + seg as u64)? else { return Ok(false) };
        let (b, e) = (&self.tables[t].1, k * SSA_ENTRY);
        // The version of a node's entry is not used (Linux writes 0, this server the NAT's): another one is not wrong.
        Ok(!(r32(b, e) == nid && r16(b, e + 5) as usize == i.unwrap_or(0) && (i.is_none() || b[e + 4] == ver)) || (b[SSA_FOOTER] != 0) != i.is_none())
    }

    /// [`judge`], with the blocks that it needs. They are read without the lock, and a failure says nothing about the volume.
    fn settle(&mut self, nid: u32, i: Option<usize>, a: u32) -> Result<(), Stop> {
        let (mut last, mut again) = (NULL_BLK, 0);
        let mut g = lock_vol(self.port).ok_or(Stop)?;
        for _ in 0..64 {
            if !wanted(&g) { return Err(Stop); }
            let at = match judge(&mut g, nid, i, a) {
                Verdict::Need(at) => at,
                Verdict::Fine => return Ok(()),
                Verdict::Fixed => { self.rep.fixed += 1; return Ok(()); }
                Verdict::Left => { self.rep.left += 1; return Ok(()); }
            };
            again = if at == last { again + 1 } else { 0 };
            last = at;
            if self.bad.contains(&at) { self.rep.left += 1; return Ok(()); }
            let dev = g.dev;
            let (now, ok) = fetch_install(self.port, g, dev, &[FetchRange { blk: at, n: 1 }]);
            g = now.ok_or(Stop)?;
            if !ok || (again > 0 && g.cache.bad_sum == at) { drop(g); self.rep.left += 1; return self.unread(at); }
            if again > 0 && g.cache.find(at).is_none() {
                // No free place in the cache: the corrections so far may fill it.
                drop(g);
                let _ = checkpoint_unlocked(self.port, None, CpWhy::Pressure);
                g = lock_vol(self.port).ok_or(Stop)?;
            }
        }
        self.rep.left += 1;
        Ok(())
    }

    fn all(&mut self) -> Result<(), Stop> {
        let (sb, ssa0, from) = {
            let mut g = lock_vol(self.port).ok_or(Stop)?;
            if !wanted(&g) { return Err(Stop); }
            // (a place behind the end is none; at the end only the mark was missing)
            if g.ssa_at as u64 > nids(&g.sb) / NAT_ENTRY_PER_BLK as u64 { g.ssa_at = 0; }
            (g.sb, ssa_blk(&g, 0).ok_or(Stop)?, g.ssa_at)
        };
        self.from = from;
        // (1 and 2 in front of the root are not files: Linux's names for its own tables)
        for block in from..(nids(&sb) / NAT_ENTRY_PER_BLK as u64) as u32 {
            let first = block * NAT_ENTRY_PER_BLK as u32;
            let Some(nat) = self.look(sb.nat_addr(block) as u64, false)? else { continue };
            for (nid, e) in (first..).zip(nat.chunks_exact(NAT_ENTRY_SIZE)).skip(if block == 0 { sb.root_ino.min(3) as usize } else { 0 }) {
                let Some((ver, at, b, n)) = self.node(&sb, nid, e[0], r32(e, 5))? else { continue };
                if self.suspect(&sb, ssa0, nid, ver, None, at)? { self.settle(nid, None, at)?; }
                for i in 0..n {
                    let a = slot(&b, nid, i);
                    if a == 0 || a == NEW_ADDR { continue; }
                    if self.suspect(&sb, ssa0, nid, ver, Some(i), a)? { self.settle(nid, Some(i), a)?; }
                }
                sched::kthread::cond_resched();
            }
            // Under the lock, as the corrections were made: no checkpoint has the place without them.
            if self.rep.unread + self.rep.left == 0 {
                let mut g = lock_vol(self.port).ok_or(Stop)?;
                if !wanted(&g) { return Err(Stop); }
                g.ssa_at = g.ssa_at.max(block + 1);
            }
        }
        Ok(())
    }

    /// Node `nid`, which the file table had at `at` with version `ver`: both as they are now, its block, and how many addresses it has.
    /// A write or a checkpoint may move it at any time, and its old block may have another owner then. None: there is nothing to look
    /// at, or it counts as unread or left.
    fn node(&mut self, sb: &SbInfo, nid: u32, mut ver: u8, mut at: u32) -> Result<Option<(u8, u32, Vec<u8>, usize)>, Stop> {
        for _ in 0..MOVES_MAX {
            if at == 0 || at == NEW_ADDR { return Ok(None); }
            if place(sb, at).is_some() {
                let Some(b) = self.look(at as u64, true)? else { return Ok(None) };
                if let Some(n) = slots(&b, nid) { return Ok(Some((ver, at, b, n))); }
            }
            let (nb, no) = nat_at(sb, nid);
            let Some(t) = self.look(nb, false)? else { return Ok(None) };
            let now = r32(&t, no + 5);
            // Not moved: damage.
            if now == at { break; }
            (ver, at) = (t[no], now);
        }
        self.rep.left += 1;
        Ok(None)
    }
}

/// Is `b` no inode with a checksum, or does it fit? (As `icsum_verify`, for a node that the file table led to.)
fn icsum_fits(seed: u32, b: &[u8; BLOCK_SIZE]) -> bool {
    let nid = footer_nid(b);
    let inode = nid != 0 && nid == footer_ino(b) && r32(b, NODE_FOOTER + 8) >> 3 == 0 && b[INO_INLINE] & F2FS_EXTRA_ATTR != 0 && r16(b, 360) >= 12;
    !inode || icsum_calc(seed, b) == r32(b, ICSUM_OFF)
}

/// Walk the volume on `port`. None: not wanted, or it ended early.
pub(crate) fn run(port: u32) -> Option<Report> {
    let t0 = sched::monotonic_ns();
    let mut w = Walk { port, rep: Report::default(), from: 0, bad: Vec::new(), tables: [const { (0, Vec::new()) }; 16], turn: 0 };
    if !wanted(&*lock_vol(port)?) { return None; }
    let done = w.all().is_ok();
    let r = w.rep;
    if done && r.unread == 0 && r.left == 0 { if let Some(mut g) = lock_vol(port) { if wanted(&g) { (g.ssa_ok, g.ssa_at) = (true, 0); } } }
    dbg_str(if done { "[F2FS] ssafix: " } else { "[F2FS] ssafix: ended early; " }); dbg_dec(r.fixed as usize);
    dbg_str(" owner(s) corrected, not readable "); dbg_dec(r.unread as usize);
    dbg_str(", damaged and left alone "); dbg_dec(r.left as usize);
    dbg_str(", ms "); dbg_dec((sched::monotonic_ns().saturating_sub(t0) / 1_000_000) as usize);
    if w.from > 0 { dbg_str(", went on at block "); dbg_dec(w.from as usize); dbg_str(" of the file table"); }
    dbg_str("\n");
    done.then_some(r)
}

kenv::thread_fn! { extern "C" fn thread(port: usize) { let _ = run(port as u32); } }

#[cfg(test)]
pub(crate) static STARTS: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// At the end of a mount or of a remount rw: start the walk if the option asks for it and the volume has no mark.
pub(crate) fn start(port: u32) {
    if !lock_vol(port).is_some_and(|g| wanted(&g)) { return; }
    #[cfg(test)]
    STARTS.fetch_add(1, atomic::Ordering::Relaxed);
    if sched::spawn_with_arg_named(thread, port as usize, b"f2fs-ssafix").is_none() {
        dbg_str("[F2FS] ssafix: no memory for its thread; the next mount tries again\n");
    }
}
