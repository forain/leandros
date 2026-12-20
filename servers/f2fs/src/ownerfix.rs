//! Owner repair of NAT entries written by the roll-forward bug (lane f2fsowner, 2026-12-20).
//!
//! Until 113ac8964 (2026-12-16) `durable::recover` recorded the dnodes, indirect nodes and xattr nodes of an
//! fsync record with `nat_update`, which gives a node allocated after the last checkpoint the NAT owner
//! `ino = nid`. Block addresses and node footers were right; only the NAT claimed the node was an inode (and the
//! mount-time recount counted it in `valid_inode_count`). This server reads such files correctly, Linux
//! `fsck.f2fs` calls the nodes unreachable, and a repair run there may delete the file data.
//!
//! A NAT entry is repaired only when ALL of these hold: it has a block address inside the main area that the SIT marks
//! valid; its node footer names the nid itself (`footer.nid == nid`) and ANOTHER inode (`footer.ino != nid`,
//! `footer.ofs != 0`); that owner has a NAT entry that names itself, with a node whose footer says it is that inode (node
//! offset 0, a file type in `i_mode`); and the owner's node tree (i_nid, i_xattr_nid, indirect and double-indirect nodes,
//! whose footers must name the owner too) holds `nid` at exactly the position the footer's offset denotes (the Linux
//! `get_node_path` numbering). One entry that looks like the damage but fails a condition, or any inode entry whose
//! footer does not name its own nid, leaves the WHOLE volume alone: it is reported, nothing is written. The repair itself
//! is a NAT owner change per entry plus the recounted `valid_inode_count`, committed by ONE normal checkpoint
//! (`write_checkpoint`: redo journal, atomic commit block), so a power cut leaves the old or the new state. Idempotent: a
//! sound volume writes nothing. No block is allocated, freed or moved: SIT, SSA and the block and node counts stay.
//!
//! Two phases. The scan (one NAT lookup per nid, one node-block read per inode entry) lets go of the filesystem lock every
//! `SLICE_NS` and ends early on a signal (EINTR, nothing written). The repair then takes the lock once: it classifies
//! every found entry AGAIN (files may have changed since), changes them and commits. Memory: 12 bytes per damaged entry,
//! allocated fallibly (ENOMEM, nothing written).
//!
//! Never on by default: `f2fs.ownerfix=1` (check) / `=2` (repair) on the kernel command line scan every mount of that
//! boot, `/` included; `mount -o remount,rw,f2fs_owner=check|repair <dir>` scans one mounted volume (CAP_SYS_ADMIN on the
//! host, initial mount namespace). Report lines: `[F2FS] ownerfix: ...`. A read-only or I/O-error mount is only checked.

use super::*;

#[derive(Default)]
struct Report {
    /// NAT entries that name themselves and have an address (the inodes the NAT claims).
    inodes: u32,
    /// Of those: footer names another inode and every condition holds (repairable).
    verified: u32,
    /// Footer names another inode but a condition fails, or the footer does not name its own nid: other damage.
    other: u32,
    repaired: u32,
    us: u64,
}

fn nat_entry(ms: &mut MountState, nid: u32) -> (u32, u32) {
    let max_nid = (ms.sb.seg_cnt_nat / 2) as u64 * ms.sb.blocks_per_seg as u64 * NAT_ENTRY_PER_BLK as u64;
    if nid as u64 >= max_nid { return (0, 0); }
    let blk = ms.cache.read(ms.dev, ms.sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as u64);
    let off = (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE;
    (r32(blk, off + 1), r32(blk, off + 5))
}

fn addr_ok(ms: &MountState, a: u32) -> bool { a >= ms.sb.main_blkaddr && (a as u64) < ms.sb.block_count }

/// (footer nid, footer ino, footer offset) of the node at `addr`.
fn footer_of(ms: &mut MountState, addr: u32) -> (u32, u32, u32) {
    let b = ms.cache.read(ms.dev, addr as u64);
    (footer_nid(b), footer_ino(b), r32(b, NODE_FOOTER + 8) >> 3)
}

/// Entry `idx` of the indirect node `parent` (a node of `owner`), 0 when anything is not as it must be.
fn child_of(ms: &mut MountState, owner: u32, parent: u32, idx: u32) -> u32 {
    if parent == 0 || idx >= LX_N { return 0; }
    // The parent's own NAT owner is not asked: it may be damaged the same way. Its footer must be right.
    let (_, paddr) = nat_entry(ms, parent);
    if !addr_ok(ms, paddr) { return 0; }
    let b = ms.cache.read(ms.dev, paddr as u64);
    if footer_nid(b) != parent || footer_ino(b) != owner { return 0; }
    r32(b, idx as usize * 4)
}

/// The nid the inode `owner` (at `oaddr`) holds at node offset `ofs`, 0 when none.
fn ref_at(ms: &mut MountState, owner: u32, oaddr: u32, ofs: u32) -> u32 {
    let ib = read_block_copy(ms, oaddr);
    if footer_nid(&ib) != owner || footer_ino(&ib) != owner || r32(&ib, NODE_FOOTER + 8) >> 3 != 0
        || r16(&ib, INO_MODE) & S_IFMT == 0 { return 0; }
    let nid_slot = |k: usize| inode_get_nid(&ib, k);
    if ofs == 1 || ofs == 2 { return nid_slot(ofs as usize - 1); }
    if ofs == NODE_OFS_XATTR { return r32(&ib, I_XATTR_NID); }
    if ofs == NODE_OFS_IND1 { return nid_slot(2); }
    if ofs == NODE_OFS_IND2 { return nid_slot(3); }
    if ofs == NODE_OFS_DIND { return nid_slot(4); }
    if ofs > NODE_OFS_IND1 && ofs < NODE_OFS_IND2 { return child_of(ms, owner, nid_slot(2), ofs - NODE_OFS_IND1 - 1); }
    if ofs > NODE_OFS_IND2 && ofs < NODE_OFS_DIND { return child_of(ms, owner, nid_slot(3), ofs - NODE_OFS_IND2 - 1); }
    if ofs > NODE_OFS_DIND && ofs < NODE_OFS_XATTR {
        let r = ofs - NODE_OFS_DIND - 1;
        let (j, k) = (r / (LX_N + 1), r % (LX_N + 1));
        if j >= LX_N { return 0; }
        let ind = child_of(ms, owner, nid_slot(4), j);
        return if k == 0 { ind } else { child_of(ms, owner, ind, k - 1) };
    }
    0
}

/// Does the SIT mark main-area block `addr` valid?
fn sit_valid(ms: &mut MountState, addr: u32) -> bool {
    let rel = addr - ms.sb.main_blkaddr;
    let (seg, b) = (rel / ms.sb.blocks_per_seg, (rel % ms.sb.blocks_per_seg) as usize);
    if seg >= ms.sb.seg_cnt_main { return false; }
    let (blkno, off) = sit_entry_loc(ms, seg);
    ms.cache.read(ms.dev, blkno)[off + SIT_VMAP_OFF + b / 8] & sit_vbit(b) != 0
}

enum Entry {
    /// Free, or a node whose entry names its owner.
    NotInode,
    /// An inode: the footer says so too.
    Sound,
    /// The damage, every condition met: the owner to record and the (unchanged) address.
    Fix(u32, u32),
    /// Anything else: (footer nid, footer ino, footer ofs).
    Other(u32, u32, u32),
}

fn classify(ms: &mut MountState, nid: u32) -> Entry {
    let (ino, addr) = nat_entry(ms, nid);
    if addr == 0 || ino != nid { return Entry::NotInode; }
    if !addr_ok(ms, addr) { return Entry::Other(0, 0, 0); }
    let (fnid, fino, fofs) = footer_of(ms, addr);
    if fnid == nid && fino == nid { return Entry::Sound; }
    if fnid == nid && fino != 0 && fofs != 0 && sit_valid(ms, addr) {
        let (oino, oaddr) = nat_entry(ms, fino);
        if oino == fino && addr_ok(ms, oaddr) && ref_at(ms, fino, oaddr, fofs) == nid { return Entry::Fix(fino, addr); }
    }
    Entry::Other(fnid, fino, fofs)
}

/// Longest time the scan keeps the filesystem lock (one block read may go over it).
const SLICE_NS: u64 = 2_000_000;

fn show(tag: &str, nid: u32, fnid: u32, fino: u32, fofs: u32) {
    dbg_str(tag); dbg_dec(nid as usize);
    dbg_str(" footer nid "); dbg_dec(fnid as usize);
    dbg_str(" owner "); dbg_dec(fino as usize);
    dbg_str(" ofs "); dbg_dec(fofs as usize); dbg_str("\n");
}

/// Phase 1: classify every entry below the next free nid. Err: why it ended early (verdict, errno).
fn scan(port: u32, repair: bool, rep: &mut Report, fixes: &mut alloc::vec::Vec<(u32, u32, u32)>) -> Result<(), (&'static str, i32)> {
    let (mut nid, mut last) = (0u32, 0u32);
    let (mut shown, mut shown_other) = (0, 0);
    loop {
        if sched::signal::has_deliverable_signal() { return Err(("interrupted (nothing written)", -4)); }
        {
            let mut mounts = lock_mounts();
            let Some(ms) = mounts.iter_mut().flatten().find(|m| m.port == port) else { return Err(("the volume is gone", -22)) };
            if last == 0 {
                if repair && io_err(ms.dev) { return Err(("repair refused (I/O error mount)", -5)); }
                if repair && ms.read_only { return Err(("repair refused (read-only mount)", -30)); }
                nid = ms.sb.root_ino;
                last = ms.cp.next_free_nid.min(ms.sb.seg_cnt_nat / 2 * ms.sb.blocks_per_seg * NAT_ENTRY_PER_BLK as u32);
            }
            let t0 = sched::monotonic_ns();
            while nid < last {
                let n = nid;
                nid += 1;
                match classify(ms, n) {
                    Entry::NotInode => continue,
                    Entry::Sound => {}
                    Entry::Fix(owner, addr) => {
                        rep.verified += 1;
                        if shown < 8 { shown += 1; show("[F2FS] ownerfix:   nid ", n, n, owner, footer_of(ms, addr).2); }
                        if repair {
                            if fixes.try_reserve(1).is_err() { return Err(("repair refused (out of memory, nothing written)", -12)); }
                            fixes.push((n, owner, addr));
                        }
                    }
                    Entry::Other(fnid, fino, fofs) => {
                        rep.other += 1;
                        if shown_other < 8 { shown_other += 1; show("[F2FS] ownerfix:   UNVERIFIED nid ", n, fnid, fino, fofs); }
                    }
                }
                rep.inodes += 1;
                if io_err(ms.dev) { return Err(("stopped by a read error (nothing written)", -5)); }
                if sched::monotonic_ns().saturating_sub(t0) > SLICE_NS { break; }
            }
        }
        if nid >= last { return Ok(()); }
        sched::kthread::cond_resched();
    }
}

/// Phase 2, the filesystem lock held throughout: classify the found entries again, correct them, commit once.
fn fix(port: u32, rep: &mut Report, fixes: &mut alloc::vec::Vec<(u32, u32, u32)>) -> (&'static str, i32) {
    if rep.other != 0 { return ("repair refused (other damage, nothing written)", -117); }
    if fixes.is_empty() { return ("nothing to repair", 0); }
    let mut mounts = lock_mounts();
    let Some(ms) = mounts.iter_mut().flatten().find(|m| m.port == port) else { return ("the volume is gone", -22) };
    if ms.read_only { return ("repair refused (read-only mount)", -30); }
    let mut other = 0;
    fixes.retain_mut(|e| match classify(ms, e.0) {
        Entry::Fix(owner, addr) => { *e = (e.0, owner, addr); true }
        Entry::Other(..) => { other += 1; false }
        _ => false,   // freed, or a new inode, since the scan
    });
    if io_err(ms.dev) { return ("repair refused (I/O error, nothing written)", -5); }
    if other != 0 { rep.other += other; return ("repair refused (other damage, nothing written)", -117); }
    if fixes.is_empty() { return ("nothing to repair", 0); }
    for &(n, owner, addr) in fixes.iter() { nat_update_owned(ms, n, Some(owner), addr); }
    // An update the cache could not take is lost: do not call that repaired (what did land is right by itself).
    let landed = fixes.iter().all(|&(n, owner, addr)| nat_entry(ms, n) == (owner, addr));
    ms.cp.valid_inodes = nat_count_inodes(ms);
    if !landed || !write_checkpoint(ms, false) {
        return ("repair checkpoint FAILED (the disk keeps the old state until a later checkpoint commits)", -5);
    }
    rep.repaired = fixes.len() as u32;
    ("repaired", 0)
}

/// Check (`repair` false) or repair the volume behind `port` and print the summary line. 0, or a negative errno: -22 no
/// such volume, -30 read-only, -5 I/O error or failed checkpoint, -117 (EUCLEAN) other damage, -12 memory, -4 signal.
pub fn scan_by_port(port: u32, repair: bool) -> i32 {
    let t0 = sched::monotonic_ns();
    let mut rep = Report::default();
    let mut fixes = alloc::vec::Vec::new();
    let (verdict, rc) = match scan(port, repair, &mut rep, &mut fixes) {
        Err(e) => e,
        Ok(()) if !repair => ("check only", 0),
        Ok(()) => fix(port, &mut rep, &mut fixes),
    };
    rep.us = sched::monotonic_ns().saturating_sub(t0) / 1000;
    dbg_str("[F2FS] ownerfix: "); dbg_str(verdict);
    dbg_str(": inode entries "); dbg_dec(rep.inodes as usize);
    dbg_str(" foreign-owner nodes "); dbg_dec(rep.verified as usize);
    dbg_str(" other-damage "); dbg_dec(rep.other as usize);
    dbg_str(" repaired "); dbg_dec(rep.repaired as usize);
    dbg_str(" scan_us "); dbg_dec(rep.us as usize); dbg_str("\n");
    rc
}

/// The knob, at the end of a mount (`f2fs.ownerfix=1|2`): recovery is committed and the volume is registered.
pub(crate) fn at_mount(port: u32) {
    match drivers::nvidia_probe::cmdline_opt("f2fs.ownerfix") {
        Some(1) => { scan_by_port(port, false); }
        Some(2) => { scan_by_port(port, true); }
        _ => {}
    }
}
