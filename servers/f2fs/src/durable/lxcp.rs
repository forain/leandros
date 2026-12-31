//! Checkpoints in Linux's own form (`f2fs.lxcp=1`, mount option `lxcp`): nothing that the newest checkpoint on the disk reaches
//! is written over, so a power cut leaves either that one or the next, whole, for Linux and for us, without a journal of ours.
//!
//! - A changed node or directory block that the last checkpoint reaches moves to a free block ([`move_blocks`]). File data stays in
//!   place, as Linux may do it, too. Summaries stay in place: they change only for blocks that are free in the last checkpoint.
//! - A changed NAT or SIT block goes to the copy that the last checkpoint does not use; the version bitmaps say which one counts.
//! - The pack is as long as it must be: commit block, `cp_payload`, orphan blocks, summaries (their journals are empty) and the copy
//!   of the commit block, which is written last. The fsync records of `fsync_rf` go behind it.
//!
//! A mark that Linux does not know tells such a checkpoint from one of Linux: its commit block has the bytes that Linux loaded, but not
//! the CRC in the mark.

use super::*;
use crate::vermap::{self, Bits, Geo};

/// In the commit block, behind the longest bitmaps: a magic number and the CRC of everything in front of that CRC.
const MARK: usize = 4084;
const MAGIC: u32 = 0x3043_584C; // "LXC0" to "LXC3": the digit is [`Known`]

/// What is known to be right in a checkpoint: the count of reserved blocks (`MountState::resv_bad`), bit 0 of the digit, and the
/// owner entries (`MountState::ssa_ok`), bit 1.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Known { pub resv: bool, pub ssa: bool }
impl Known {
    fn magic(self) -> u32 { MAGIC + ((self.resv as u32 | (self.ssa as u32) << 1) << 24) }
    fn of(m: u32) -> Option<Known> { (m & !(3 << 24) == MAGIC).then_some(Known { resv: m & 1 << 24 != 0, ssa: m & 2 << 24 != 0 }) }
}
/// Entries of an orphan block.
const ORPHANS: usize = 1020;
/// The journal in a summary block.
const SUM_JOURNAL: core::ops::Range<usize> = 3584..4091;

/// The writer's side of the version bitmaps.
pub(crate) struct LxCp {
    geo: Geo,
    /// Where the tables are read (the map of the device in `vermap` is the same).
    live: Bits,
    /// The copies that the newest checkpoint on the disk uses: never written. They differ from `live` only after the import of a
    /// checkpoint of Linux, which put everything into copy 0.
    base: Bits,
    /// Those of the checkpoint that is being written.
    next: Bits,
    /// Where the last checkpoint that was tried has its last block.
    end: u64,
}

/// Host tests: read such a checkpoint as Linux does, by its bitmaps and its fsync chain.
#[cfg(test)]
pub(crate) static AS_LINUX: atomic::AtomicBool = atomic::AtomicBool::new(false);
/// And: there is no room for moved blocks.
#[cfg(test)]
pub(crate) static NO_ROOM: atomic::AtomicBool = atomic::AtomicBool::new(false);

pub(crate) fn geo(sb: &SbInfo) -> Geo {
    let bps = sb.blocks_per_seg as u64;
    Geo { sit: sb.sit_blkaddr as u64, sit_half: (sb.seg_cnt_sit / 2) as u64 * bps, nat: sb.nat_blkaddr as u64, nat_half: (sb.seg_cnt_nat / 2) as u64 * bps, bps }
}

/// Can the volume have such checkpoints? Else why not.
pub(crate) fn fits(sb: &SbInfo) -> Result<(), &'static str> {
    let g = geo(sb);
    let (sit, nat, pay) = ((g.sit_half / 8) as usize, (g.nat_half / 8) as usize, sb.cp_payload as usize * BLOCK_SIZE);
    if sb.seg_cnt_sit < 2 || sb.seg_cnt_nat < 2 { return Err("its tables have only one copy"); }
    if g.sit_half * (crate::SIT_PER_BLK as u64) < sb.seg_cnt_main as u64 { return Err("its SIT is too small"); }
    if crate::CP_VER_BITMAP + nat + if pay == 0 { sit } else { 0 } > MARK || (pay != 0 && sit > pay) { return Err("its version bitmaps are too large"); }
    if sb.seg_cnt_ssa as u64 * g.bps < sb.seg_cnt_main as u64 { return Err("it has no summaries for all segments"); }
    if sb.cp_payload + 16 > sb.blocks_per_seg { return Err("its checkpoint pack is too small"); }
    Ok(())
}

impl LxCp {
    /// `live`: the bitmaps the tables are read with now; `base`: those of the newest checkpoint on the disk.
    pub fn new(geo: Geo, live: Bits, base: Bits) -> Option<LxCp> { Some(LxCp { geo, next: Bits::new(&geo)?, live, base, end: 0 }) }
    /// Where the next checkpoint puts what is cached as `blk`.
    fn place(&mut self, blk: u64) -> u64 {
        let Some(t) = self.geo.tab(blk) else { return blk };
        let one = self.base.get(t) == broken(Break::Copy);
        self.next.set(t, one);
        self.geo.copy(blk, one)
    }
    /// The checkpoint is on the disk.
    pub fn committed(&mut self, dev: usize) {
        self.live.copy_from(&self.next);
        self.base.copy_from(&self.next);
        vermap::update(dev, &self.live);
    }
    /// The cache's name for the block at `at`.
    pub fn home(&self, at: u64) -> u64 { self.geo.home(at) }
}

fn set_mark(b: &mut [u8; BLOCK_SIZE], magic: u32) {
    w32(b, CP_CHKSUM_FIELD, CP_CRC_OFF as u32);
    w32(b, MARK, magic);
    // Bytes swapped: a CRC over data and the CRC of that data is the same for all data, and so the block's own, which follows, would be.
    // Linux puts that one into the stamp of its fsync chain, to know the nodes of this checkpoint from older ones.
    let c = linux_crc(&b[..MARK + 4]).swap_bytes();
    w32(b, MARK + 4, c);
}

/// Does commit block `b` have the mark? Then what in it can be trusted.
pub(crate) fn mark(b: &[u8; BLOCK_SIZE]) -> Option<Known> {
    let m = Known::of(r32(b, MARK))?;
    if cp_is_legacy(b) || (linux_crc(&b[..MARK + 4]).swap_bytes() != r32(b, MARK + 4) && !broken(Break::Mark)) { return None; }
    Some(m)
}

/// [`mark`] of the finished checkpoint at `base`, unless its summaries have journals: a tool changed it since.
pub(crate) fn ours(dev: usize, base: u64, b: &[u8; BLOCK_SIZE]) -> Option<Known> {
    #[cfg(test)]
    if AS_LINUX.load(atomic::Ordering::Relaxed) { return None; }
    let m = mark(b)?;
    let sums = (base + r32(b, crate::CP_PACK_TOTAL) as u64).checked_sub(if r32(b, crate::CP_CKPT_FLAGS) & crate::CP_UMOUNT_FLAG != 0 { 7 } else { 4 })?;
    let mut s = [0u8; BLOCK_SIZE];
    // (one that cannot be read is not needed: the summary area has it, too)
    for at in [sums, sums + 2] { if crate::mount_read(dev, at, &mut s) && r16(&s, SUM_JOURNAL.start) != 0 { return None; } }
    Some(m)
}

/// The version bitmaps of a checkpoint in Linux's form at `base`. `Io`: the SIT's could not be read, or `NoMem`.
pub(crate) fn bits_of(dev: usize, sb: &SbInfo, base: u64, b: &[u8; BLOCK_SIZE]) -> Result<Bits, JErr> {
    let mut m = Bits::new(&geo(sb)).ok_or(JErr::NoMem)?;
    let mut at = crate::CP_VER_BITMAP;
    let n = m.sit.len();
    if sb.cp_payload == 0 {
        m.sit.copy_from_slice(&b[at..at + n]);
        at += n;
    } else {
        let mut p = [0u8; BLOCK_SIZE];
        for (k, d) in m.sit.chunks_mut(BLOCK_SIZE).enumerate() {
            if !crate::mount_read(dev, base + 1 + k as u64, &mut p) { return Err(JErr::Io); }
            d.copy_from_slice(&p[..d.len()]);
        }
    }
    let n = m.nat.len();
    m.nat.copy_from_slice(&b[at..at + n]);
    Ok(m)
}

/// Where the fsync records behind the pack with commit block `b` begin, from the pack's base for records on (`pack_base`).
pub(crate) fn records_at(sb: &SbInfo, b: &[u8; BLOCK_SIZE]) -> u32 { r32(b, crate::CP_PACK_TOTAL) - sb.cp_payload }
/// And where they end.
pub(super) fn records_end(ms: &MountState) -> u32 { pack_blocks(ms) - ms.sb.cp_payload }

// ── Moving what the last checkpoint reaches ──────────────────────────────────

/// Give every changed node and directory block that the last checkpoint reaches a new place. Directory blocks first: that changes
/// the nodes that point to them. False: no free block, or a block could not be read. What has moved by then is only
/// in memory, and as good as before.
fn move_blocks(ms: &mut MountState, with_wb: bool) -> bool {
    // A run that can be taken back would take back half of this.
    if ms.cache.poisoned() { return false; }
    ms.cache.probe_abandon();
    let main = ms.sb.main_blkaddr as u64;
    for nodes in [false, true] {
        let mut i = 0;
        // (the cache may grow meanwhile, by clean blocks)
        while i < ms.cache.meta.len() {
            let m = ms.cache.meta[i];
            i += 1;
            if !(m.dirty || (with_wb && m.wb)) || m.blk_no < main || m.blk_no == crate::NULL_BLK || is_fresh(ms, m.blk_no) { continue; }
            let Some((seg, _)) = blkaddr_to_seg(ms, m.blk_no as u32) else { continue };
            let (sit, off) = sit_entry_loc(ms, seg);
            if crate::sit_is_node(r16(ms.cache.read(ms.dev, sit), off)) != nodes || !sit_valid(ms, m.blk_no) { continue; }
            let moved = if nodes { move_node(ms, i - 1) } else { m.udata || move_dir(ms, i - 1) };
            if !moved || crate::io_err(ms.dev) { return false; }
        }
    }
    !crate::io_err(ms.dev)
}

/// One rule that a host test switches off, to see that the tests notice (`lxcptest::controls`).
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(u32)]
pub(crate) enum Break {
    #[cfg_attr(not(test), allow(dead_code))]
    None,
    /// Changed nodes stay where they are.
    Node,
    /// Changed directory blocks stay where they are.
    Dir,
    /// A table block goes to the copy that the last checkpoint uses.
    Copy,
    /// File data goes in place over blocks of the last fsync record, without a seal.
    Seal,
    /// A commit that may have failed is not cleared.
    Unknown,
    /// Nor is it before the old form begins.
    Fallback,
    /// The commit block does not say that there are orphans.
    Orphans,
    /// No flush before the last block of the pack.
    Commit,
    /// Requests take every free block.
    Room,
    /// An fsync asks for no room in the limit that Linux has.
    Limit,
    /// A log head goes into a segment that the last checkpoint uses for the other class.
    Kind,
    /// The mark counts without its checksum.
    Mark,
    /// `fallocate` marks nodes and tables as file data.
    #[cfg_attr(not(test), allow(dead_code))]
    Fallocate,
}
#[cfg(test)]
pub(crate) static BREAK: atomic::AtomicU32 = atomic::AtomicU32::new(0);
#[cfg(test)]
pub(crate) fn broken(b: Break) -> bool { BREAK.load(atomic::Ordering::Relaxed) == b as u32 }
#[cfg(not(test))]
#[inline(always)]
pub(crate) const fn broken(_: Break) -> bool { false }

/// Every changed block has a place for the next checkpoint. False: this mount writes the old form (now). `Err`: a block could not be read.
pub(super) fn ready(ms: &mut MountState, with_wb: bool) -> Result<bool, ()> {
    if ms.dur.lx.is_none() { return Ok(false); }
    #[cfg(test)]
    let moved = !NO_ROOM.load(atomic::Ordering::Relaxed) && move_blocks(ms, with_wb);
    #[cfg(not(test))]
    let moved = move_blocks(ms, with_wb);
    if moved { return Ok(true); }
    if ms.cache.poisoned() || crate::io_err(ms.dev) { return Err(()); }
    // Linux may fill a volume further than this server does. A volume that can never commit again could not even be emptied, so this
    // mount goes on with the old form, which needs no room. The last checkpoint does not use what is written here, and what has
    // moved by now is as good as before.
    // One that was tried since may be on the disk, and does use it: that one goes first.
    let tried = (ms.sb.cp_blkaddr + (1 - ms.dur.durable_pack) as u32 * pack_blocks(ms)) as u64;
    if ms.dur.commit_unknown && !broken(Break::Fallback) && !ms.dur.lx.as_ref().is_some_and(|x| clear_pack(ms.dev, tried, x.end)) { return Err(()); }
    if !crate::tables_to_copy0(ms.dev) { return Err(()); }
    dbg_str("[F2FS] "); dbg_str(virtio_blk::dev_path(ms.dev));
    dbg_str(": no room left for checkpoints in Linux's form; until the next mount they have the old one (lxcp off)\n");
    ms.dur.lx = None;
    ms.cache.lxcp = false;
    ms.dur.ext_free = count_ext_free(ms);
    // (/proc/mounts says so from now on)
    crate::show_opts(ms.port, Some(false), ms.ssa_want);
    Ok(false)
}

/// A block that nothing leads to where it is: there is nothing to change, so it stays. Not a state that this server makes.
fn stays(blk: u32) -> bool {
    static N: atomic::AtomicU32 = atomic::AtomicU32::new(0);
    if N.fetch_add(1, atomic::Ordering::Relaxed) < 8 {
        dbg_str("[F2FS] checkpoint: block "); dbg_dec(blk as usize); dbg_str(" has no owner; written in place, run fsck\n");
    }
    true
}

fn move_node(ms: &mut MountState, i: usize) -> bool {
    if broken(Break::Node) { return true; }
    let old = ms.cache.meta[i].blk_no as u32;
    let nid = footer_nid(ms.cache.data(i));
    if nid == 0 || nat_lookup(ms, nid) != old { return stays(old); }
    let Some(new) = crate::log_alloc_for(ms, true, crate::Want::Moved) else { return false };
    crate::nat_update(ms, nid, new);
    crate::ssa_set(ms, new, nid, 0, None);
    crate::free_block(ms, old);
    ms.cache.rekey(i, new as u64);
    true
}

fn move_dir(ms: &mut MountState, i: usize) -> bool {
    if broken(Break::Dir) { return true; }
    let old = ms.cache.meta[i].blk_no as u32;
    let Some((nid, ofs)) = crate::ssa_get(ms, old) else { return stays(old) };
    let na = nat_lookup(ms, nid) as u64;
    if nid == 0 || na == 0 { return stays(old); }
    let (ino, at) = {
        let b = ms.cache.read(ms.dev, na);
        let (ino, k) = (footer_ino(b), ofs as usize);
        (ino, if ino == nid { if k < inode_max_direct(b) { inode_get_blkaddr(b, k) } else { 0 } } else if k < ADDRS_PER_BLOCK { dnode_get_blkaddr(b, k) } else { 0 })
    };
    let ia = nat_lookup(ms, ino) as u64;
    if at != old || ia == 0 { return stays(old); }
    // A file's data stays, also when it was changed without the mark (a new block is filled with zeros first).
    if !crate::inode_is_dir(ms.cache.read(ms.dev, ia)) { return true; }
    let Some(new) = crate::log_alloc_for(ms, false, crate::Want::Moved) else { return false };
    let b = ms.cache.get_mut(ms.dev, na);
    if ino == nid { crate::inode_set_blkaddr(b, ofs as usize, new); } else { crate::dnode_set_blkaddr(b, ofs as usize, new); }
    crate::ssa_set(ms, new, nid, ofs, None);
    crate::free_block(ms, old);
    ms.cache.rekey(i, new as u64);
    true
}

// ── Room to move ─────────────────────────────────────────────────────────────
//
// A checkpoint that finds no place for a changed block cannot be made, and on a full volume that would be for good: what is deleted
// is free only after a checkpoint. The reserve (`LX_RESERVE_SEGS` empty segments) is for these blocks, but a segment that nodes take
// from it stays theirs. So while segments are few, each class (data, nodes) also keeps `KEEP` free blocks that nothing but a checkpoint
// takes, and a checkpoint starts before more than `KEEP / 2` blocks changed. What a checkpoint moves away from is free after it, so
// the room comes back each time.

/// Free blocks of a class that only a checkpoint may take, while fewer than `FEW` segments are empty.
const KEEP: u32 = 512;
pub(crate) const FEW: u32 = 4;

/// Would reservations of fallocate lose blocks if nodes took another segment?
fn promised(ms: &mut MountState) -> bool { ms.reserved_blocks != 0 && !ms.resv_replay && crate::data_room(ms) < ms.sb.blocks_per_seg as u64 }

/// How many changed blocks may wait for a checkpoint. Both classes may need a new segment for less than 512 blocks.
pub(super) fn room(ms: &MountState) -> usize {
    let n = ms.dur.ext_free;
    if n < FEW { return (KEEP / 2) as usize; }
    512 * (n - 2).min((n / 2).max(4)) as usize
}

/// [`count_ext_free`], and the free blocks between others that data (0) and nodes (1) can take now, for `Durable::room`. Where
/// segments are many nobody asks for those.
pub(super) fn count_room(ms: &mut MountState) -> u32 {
    let all = promised(ms);
    let (mut cnt, mut free) = (0u32, [0u32; 2]);
    for seg in (0..ms.sb.seg_cnt_main).rev() {
        if cnt as usize >= CPJ_EXT_MAX && !all { free = [u32::MAX; 2]; break; }
        let own = seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno;
        let (blkno, off) = sit_entry_loc(ms, seg);
        let v = r16(ms.cache.read(ms.dev, blkno), off);
        if !own && v & SIT_VBLOCKS_MASK == 0 {
            if !prot_any(ms, seg) && !crate::lx_reserved(ms, seg) { cnt += 1; }
            continue;
        }
        // (as `ssr_pick`)
        if !own && (crate::lx_reserved(ms, seg) || ms.cp.logs.iter().any(|l| l.0 == seg)) { continue; }
        let node = if own { seg == ms.cp.cur_node_segno } else { crate::sit_is_node(v) };
        let busy: u32 = crate::seg_busy_map(ms, seg).iter().map(|w| w.count_ones()).sum();
        free[node as usize] += ms.sb.blocks_per_seg.saturating_sub(busy);
    }
    ms.dur.room = free;
    cnt.min(CPJ_EXT_MAX as u32)
}

/// May a request take a block for `node` or for data? (`want`: for a checkpoint always.)
pub(crate) fn may_take(ms: &mut MountState, node: bool, want: crate::Want) -> bool {
    if ms.dur.lx.is_none() || want == crate::Want::Moved || broken(Break::Room) || ms.dur.room[node as usize] > KEEP { return true; }
    ms.dur.ext_free >= FEW && !(node && promised(ms))
}

/// A block was taken; `empty`: the first one of an empty segment.
pub(crate) fn taken(ms: &mut MountState, node: bool, empty: bool) {
    let r = &mut ms.dur.room[node as usize];
    if *r == u32::MAX { return; }
    *r = if empty { *r + ms.sb.blocks_per_seg - 1 } else { r.saturating_sub(1) };
    if empty { ms.dur.ext_free = ms.dur.ext_free.saturating_sub(1); }
}

// ── The pack ─────────────────────────────────────────────────────────────────

struct Layout { umount: bool, orphans: usize, oblks: u32, sums: u32, total: u32 }

/// The `i`-th inode of the orphan lists, if there is still one: Linux does not mount a volume with an entry for nothing.
fn orphan(ms: &mut MountState, i: usize) -> Option<u32> {
    let n = ms.orphans.len();
    let ino = if i < n { ms.orphans[i] } else { ms.stuck[i - n] };
    (nat_lookup(ms, ino) != 0).then_some(ino)
}

fn layout(ms: &mut MountState, umount: bool) -> Layout {
    let sums = if umount { 6 } else { 3 };
    let room = ms.sb.blocks_per_seg - 2 - ms.sb.cp_payload - sums;
    let orphans = (0..ms.orphans.len() + ms.stuck.len()).filter(|&i| orphan(ms, i).is_some()).count().min(room as usize * ORPHANS);
    let oblks = orphans.div_ceil(ORPHANS) as u32;
    Layout { umount, orphans, oblks, sums, total: 2 + ms.sb.cp_payload + oblks + sums }
}

/// The commit block. The bitmaps of `next` are complete.
fn head(ms: &mut MountState, l: &Layout, pack: u8, logs: &crate::LinuxLogs) -> (u64, [u8; BLOCK_SIZE]) {
    let (at, mut b) = build_cp_block(ms, l.umount, pack, logs);
    b[crate::CP_OWN_VER..].fill(0);
    if l.orphans > 0 && !broken(Break::Orphans) { ms.cp.flags |= crate::CP_ORPHAN_PRESENT; }
    w32(&mut b, crate::CP_CKPT_FLAGS, ms.cp.flags);
    w32(&mut b, crate::CP_PACK_TOTAL, l.total);
    w32(&mut b, crate::CP_START_SUM, 1 + ms.sb.cp_payload + l.oblks);
    // An older kernel takes the block count at its word when the private area is empty (`resv::linux_keeps_it`).
    if ms.resv_bad && !ms.sb.big_cp() { w32(&mut b, crate::resv::CP_RESV_SIG, 1); }
    // (Not where the version bitmaps may reach. The mark covers it, and Linux's next checkpoint ends both.)
    if !ms.ssa_ok && !ms.sb.big_cp() { crate::ssafix::set_place(&mut b, ms.ssa_at); }
    if let Some(x) = ms.dur.lx.as_ref() {
        let mut o = crate::CP_VER_BITMAP;
        if ms.sb.cp_payload == 0 { b[o..o + x.next.sit.len()].copy_from_slice(&x.next.sit); o += x.next.sit.len(); }
        b[o..o + x.next.nat.len()].copy_from_slice(&x.next.nat);
    }
    set_mark(&mut b, Known { resv: !ms.resv_bad, ssa: ms.ssa_ok }.magic());
    cp_seal(&mut b);
    (at, b)
}

/// Block `k` of the pack, 0 < k < total - 1, into `d`.
fn pack_block(ms: &mut MountState, l: &Layout, logs: &crate::LinuxLogs, k: u32, d: &mut [u8]) {
    d.fill(0);
    let mut k = k as usize - 1;
    let pay = ms.sb.cp_payload as usize;
    if k < pay {
        if let Some(s) = ms.dur.lx.as_ref().and_then(|x| x.next.sit.chunks(BLOCK_SIZE).nth(k)) { d[..s.len()].copy_from_slice(s); }
        return;
    }
    k -= pay;
    if k < l.oblks as usize {
        let (mut seen, mut n) = (0, 0);
        for i in 0..ms.orphans.len() + ms.stuck.len() {
            if n == ORPHANS || seen == l.orphans { break; }
            let Some(ino) = orphan(ms, i) else { continue };
            seen += 1;
            if seen <= k * ORPHANS { continue; }
            w32(d, 4 * n, ino);
            n += 1;
        }
        w16(d, 4084, k as u16 + 1);
        w16(d, 4086, l.oblks as u16);
        w32(d, 4088, n as u32);
        return;
    }
    k -= l.oblks as usize;
    let Some(at) = crate::ssa_blk(ms, logs[k].0) else { return };
    d.copy_from_slice(ms.cache.read(ms.dev, at));
    d[SUM_JOURNAL].fill(0);
    d[crate::SSA_FOOTER] = (k >= 3) as u8;
}

/// Everything [`pack_block`] reads is in memory after this.
fn pack_read(ms: &mut MountState, l: &Layout, logs: &crate::LinuxLogs) {
    for t in 0..l.sums as usize { if let Some(at) = crate::ssa_blk(ms, logs[t].0) { let _ = ms.cache.read(ms.dev, at); } }
}

/// The checkpoint has everything up to now: note that for `settle`.
fn snapshot(ms: &mut MountState, l: &Layout, pack: u8, logs: crate::LinuxLogs) {
    crate::prot_snapshot(ms);
    ms.dur.fresh_inflight = core::mem::take(&mut ms.dur.fresh_pending);
    let pend = core::mem::take(&mut ms.dur.nid_pending);
    for n in pend { if nat_lookup(ms, n) == 0 { ms.dur.nid_inflight.push(n); } }
    ms.dur.inflight_ver = ms.cp.ver;
    ms.dur.inflight_pack = pack;
    ms.dur.inflight_rf_start = l.total - ms.sb.cp_payload;
    ms.dur.inflight_logs = logs;
    ms.dur.inflight_umount = l.umount;
    let fr = core::mem::take(&mut ms.dur.lx_freed_pending);
    ms.dur.lx_freed_inflight.extend(fr);
}

/// A block that the last fsync record has a CRC of goes in place now. Before that a seal must be on the disk, which says that its
/// data was: else a cut in between would take that fsync back. The seal is in `eseal` then, and has its place.
fn seal_place(ms: &mut MountState) -> bool {
    p1_settle_used(ms);
    if ms.dur.rf_end != 0 { eseal_arm(ms); }
    ms.cache.eseal.armed = false; // (nobody else may use that place)
    if ms.cache.eseal.at == 0 || ms.cache.eseal.ver != ms.dur.durable_ver {
        // Only with `f2fs.eseal=0`, a test.
        rf_audit_hit("checkpoint without a seal", ms.dur.durable_ver);
        return false;
    }
    if ms.dur.rf_end != 0 { ms.dur.rf_next += 2; ms.dur.rf_seq += 1; }
    true
}

/// The seal is written (`ok`), or something of it may be.
pub(super) fn sealed(ms: &mut MountState, ok: bool) {
    if ok { ms.cache.unsealed.clear(); ms.cache.eseal.at = 0; } else { ms.dur.rf_end = 0; }
}

pub(crate) struct Pack {
    /// All blocks of the pack but the last; the first is `CpJob::cp_buf`.
    blocks: Vec<u8>,
    /// The checkpoint that was tried before this one may be on the disk after all: where its last block is.
    clear: Option<u64>,
    seal: Option<(u64, Vec<u8>)>,
}
impl Pack {
    pub(super) fn has_seal(&self) -> bool { self.seal.is_some() }
    pub(super) fn total(&self) -> u64 { (self.blocks.len() / BLOCK_SIZE) as u64 + 1 }
}

/// [`cp_prepare`] for this kind, after [`ready`].
pub(super) fn prepare(ms: &mut MountState, umount: bool, with_wb: bool, mut laps: Laps) -> Result<CpJob, ()> {
    laps.lap(Part::Rest);
    crate::lx_cp_prep(ms);
    if cpfail_hit(ms) { return Err(()); }
    laps.lap(Part::Scan);
    let logs = ms.cp.logs;
    let main = ms.sb.main_blkaddr as u64;
    let cp = ms.sb.cp_blkaddr as u64..ms.sb.cp_blkaddr as u64 + 2 * pack_blocks(ms) as u64;
    let mut dead: Vec<u32> = Vec::new();
    let mut put: Vec<(u64, u32)> = Vec::new();
    dead.try_reserve_exact(ms.cache.npinned).map_err(|_| ())?;
    put.try_reserve_exact(ms.cache.npinned).map_err(|_| ())?;
    if let Some(x) = ms.dur.lx.as_mut() { x.next.copy_from(&x.live); }
    let mut unsealed = false;
    for i in 0..ms.cache.meta.len() {
        let m = ms.cache.meta[i];
        if !(m.dirty || (with_wb && m.wb)) || cp.contains(&m.blk_no) { continue; }
        if m.blk_no >= main && !sit_valid(ms, m.blk_no) { dead.push(i as u32); continue; }
        unsealed |= is_unsealed(ms, m.blk_no) && !broken(Break::Seal);
        put.push((ms.dur.lx.as_mut().map_or(m.blk_no, |x| x.place(m.blk_no)), i as u32));
    }
    put.sort_unstable();
    let l = layout(ms, umount);
    laps.lap(Part::List);
    pack_read(ms, &l, &logs);
    if crate::io_err(ms.dev) || mm::failinj::fail(mm::failinj::F2FS_TAIL) { return Err(()); }
    laps.lap(Part::Scan);
    // All the memory before anything changes.
    let mut blocks: Vec<u8> = Vec::new();
    blocks.try_reserve_exact((l.total as usize - 1) * BLOCK_SIZE).map_err(|_| ())?;
    let mut seal_mem: Vec<u8> = Vec::new();
    if unsealed { seal_mem.try_reserve_exact(2 * BLOCK_SIZE).map_err(|_| ())?; }
    let max = data_run_max(ms.dev);
    let runs = || put.chunk_by(|a, b| a.0 + 1 == b.0).flat_map(|r| r.chunks(max));
    let n = runs().count();
    let mut direct: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut direct_reg: Vec<u8> = Vec::new();
    direct.try_reserve_exact(n).map_err(|_| ())?;
    direct_reg.try_reserve_exact(n).map_err(|_| ())?;
    for r in runs() {
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve_exact(r.len() * BLOCK_SIZE).map_err(|_| ())?;
        direct.push((r[0].0, v));
    }
    laps.lap(Part::Alloc);
    for &i in &dead { ms.cache.set_flags(i as usize, false, false); }
    let mut reg_blocks = [0u32; REGS];
    for (r, (_, v)) in runs().zip(direct.iter_mut()) {
        for (q, &(_, i)) in r.iter().enumerate() {
            let i = i as usize;
            let reg = block_region(ms, ms.cache.meta[i].blk_no, ms.cache.data(i));
            reg_blocks[reg] += 1;
            if q == 0 { direct_reg.push(reg as u8); }
            v.extend_from_slice(ms.cache.data(i));
            ms.cache.set_flags(i, false, true);
        }
    }
    let seal = if unsealed && seal_place(ms) {
        eseal_fill(&mut ms.cache.eseal);
        seal_mem.extend_from_slice(&ms.cache.eseal.buf);
        Some((ms.cache.eseal.at, seal_mem))
    } else { None };
    laps.lap(Part::Copy);
    let pack = 1 - ms.dur.durable_pack;
    let (cp_blkno, cp_buf) = head(ms, &l, pack, &logs);
    blocks.extend_from_slice(&cp_buf);
    for k in 1..l.total - 1 {
        let o = blocks.len();
        blocks.resize(o + BLOCK_SIZE, 0);
        pack_block(ms, &l, &logs, k, &mut blocks[o..]);
    }
    snapshot(ms, &l, pack, logs);
    let clear = tried_end(ms);
    laps.done(reg_blocks.iter().sum());
    Ok(CpJob {
        dev: ms.dev, ver: ms.cp.ver, direct, direct_reg, jhome: Vec::new(), jimg: Vec::new(), pack_base: 0, pack_cap: 0, ext: Vec::new(),
        cp_blkno, cp_buf, big: false, payload: 0, umount, zero_tail: false, tail: None, ixs: Vec::new(), reg_blocks,
        evicted: ms.cache.evicted.take(), clear: false, lx: Some(Pack { blocks, clear, seal }),
    })
}

/// Take back the checkpoint with the commit block at `at` and its last block at `end`, which may be on the disk. The last block goes
/// first, alone: were it still there after a power cut, it would vouch for the next checkpoint with the same version.
fn clear_pack(dev: usize, at: u64, end: u64) -> bool {
    static ZERO: [u8; BLOCK_SIZE] = [0; BLOCK_SIZE];
    dw(dev, end, &ZERO) && dflush(dev) && dw(dev, at, &ZERO) && dflush(dev)
}

/// The last block of the try before this one, if that may have been committed.
fn tried_end(ms: &MountState) -> Option<u64> { ms.dur.lx.as_ref().filter(|_| ms.dur.commit_unknown && !broken(Break::Unknown)).map(|x| x.end) }

/// The commit of the pack with the last block `end` was sent, and what became of it is not known.
pub(super) fn unknown(ms: &mut MountState, end: u64) { if let Some(x) = ms.dur.lx.as_mut() { x.end = end; } }

/// [`cp_write`] for this kind: all blocks and the pack in any order, then, after a flush, its last block (`dw_commit` has both).
pub(super) fn write(job: &CpJob, p: &Pack, port: u32) -> CpIo {
    let dev = job.dev;
    let mut io = CpIo { ok: true, home_ok: true, commit_sent: false, sealed: false, reg_ns: [0; REGS], reg_cmds: [0; REGS], flush_ns: 0 };
    let bad = |mut io: CpIo| { io.ok = false; io.home_ok = false; io };
    if p.clear.is_some_and(|end| !clear_pack(dev, job.cp_blkno, end)) { return bad(io); }
    if let Some((at, b)) = &p.seal {
        if !dws(dev, *at, b, &mut io.reg_cmds[REG_CP]) || !dflush(dev) { return bad(io); }
        RF_SEAL.fetch_add(1, atomic::Ordering::Relaxed);
        io.sealed = true;
    }
    let t = sched::monotonic_ns();
    let mut wb = WB::new(dev);
    for (r, (at, data)) in job.direct.iter().enumerate() {
        let c = wb.cmds;
        wb.add(*at, data);
        io.reg_cmds[job.direct_reg.get(r).map_or(REG_DATA, |&g| g as usize)] += wb.cmds - c;
    }
    let c = wb.cmds;
    wb.add(job.cp_blkno, &p.blocks);
    io.reg_cmds[REG_CP] += wb.cmds - c + 1;
    let (ok, _) = wb.done();
    let tf = sched::monotonic_ns();
    // (one batch: its time goes to the regions by their blocks)
    let all = (job.reg_blocks.iter().sum::<u32>() + (p.blocks.len() / BLOCK_SIZE) as u32).max(1) as u64;
    let own = |r: usize| job.reg_blocks[r] as u64 + if r == REG_CP { (p.blocks.len() / BLOCK_SIZE) as u64 } else { 0 };
    for r in 0..REGS { io.reg_ns[r] += tf.saturating_sub(t) * own(r) / all; }
    if !ok { return bad(io); }
    io.commit_sent = true;
    // Durable by itself: nothing follows that another flush would have to cover.
    let end = job.cp_blkno + (p.blocks.len() / BLOCK_SIZE) as u64;
    let ok = if broken(Break::Commit) { dw(dev, end, &job.cp_buf) } else { dw_commit(dev, end, &job.cp_buf) };
    io.flush_ns = sched::monotonic_ns().saturating_sub(tf);
    if !ok || cpunk_hit(dev) { return bad(io); }
    committed_lx_set(port, job.ver, &job.cp_buf, false);
    if let Some(c) = committed_slot(port) { c.fetch_max(job.ver, atomic::Ordering::SeqCst); }
    io
}

/// [`cp_emergency`] for this kind, after [`ready`]: the same, block by block straight from the cache.
pub(super) fn emergency(ms: &mut MountState, umount: bool) -> bool {
    if crate::io_err(ms.dev) { return false; }
    crate::lx_cp_prep(ms);
    let logs = ms.cp.logs;
    let dev = ms.dev;
    let main = ms.sb.main_blkaddr as u64;
    let cp = ms.sb.cp_blkaddr as u64..ms.sb.cp_blkaddr as u64 + 2 * pack_blocks(ms) as u64;
    let l = layout(ms, umount);
    pack_read(ms, &l, &logs);
    if let Some(x) = ms.dur.lx.as_mut() { x.next.copy_from(&x.live); }
    let mut unsealed = false;
    // What the checkpoint marks free is not written; every other place gets its bit.
    for i in 0..ms.cache.meta.len() {
        let m = ms.cache.meta[i];
        if !(m.dirty || m.wb) || cp.contains(&m.blk_no) { continue; }
        if m.blk_no >= main && !sit_valid(ms, m.blk_no) {
            if !crate::io_err(dev) { ms.cache.set_flags(i, false, false); }
            continue;
        }
        unsealed |= is_unsealed(ms, m.blk_no) && !broken(Break::Seal);
        if let Some(x) = ms.dur.lx.as_mut() { x.place(m.blk_no); }
    }
    if crate::io_err(dev) { return false; }
    let pack = 1 - ms.dur.durable_pack;
    let (at, cp_buf) = head(ms, &l, pack, &logs);
    snapshot(ms, &l, pack, logs);
    let mut ok = tried_end(ms).is_none_or(|end| clear_pack(dev, at, end));
    if ok && unsealed && seal_place(ms) {
        ok = eseal_write(dev, &mut ms.cache.eseal);
        sealed(ms, ok);
    }
    let listed = |m: &crate::SlotMeta| (m.dirty || m.wb) && !cp.contains(&m.blk_no);
    for i in 0..ms.cache.meta.len() {
        let m = ms.cache.meta[i];
        if !ok { break; }
        if !listed(&m) { continue; }
        let to = ms.dur.lx.as_mut().map_or(m.blk_no, |x| x.place(m.blk_no));
        ok = dw(dev, to, ms.cache.data(i));
    }
    let mut b = [0u8; BLOCK_SIZE];
    if ok { ok = dw(dev, at, &cp_buf); }
    for k in 1..l.total - 1 {
        if !ok { break; }
        pack_block(ms, &l, &logs, k, &mut b);
        ok = !mm::failinj::fail(mm::failinj::F2FS_TAIL_IO) && dw(dev, at + k as u64, &b);
    }
    ok = ok && !crate::io_err(dev);
    if ok {
        ok = dw_commit(dev, at + l.total as u64 - 1, &cp_buf) && !cpunk_hit(dev);
        if ok {
            committed_lx_set(ms.port, ms.cp.ver, &cp_buf, false);
            if let Some(c) = committed_slot(ms.port) { c.fetch_max(ms.cp.ver, atomic::Ordering::SeqCst); }
            for i in 0..ms.cache.meta.len() { if listed(&ms.cache.meta[i]) { ms.cache.set_flags(i, false, false); } }
        } else {
            ms.dur.commit_unknown = true;
            unknown(ms, at + l.total as u64 - 1);
            ms.dur.rf_end = 0;
            ms.cache.eseal.armed = false;
        }
    }
    settle(ms);
    if !ok { ms.dur.lx_open = false; }
    ok
}
