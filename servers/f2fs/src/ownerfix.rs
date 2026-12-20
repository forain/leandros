//! Owner repair of NAT entries written by the roll-forward bug (lane f2fsowner, 2026-12-20).
//!
//! Until 113ac8964 (2026-12-16) `durable::recover` recorded the dnodes, indirect nodes and xattr nodes of an
//! fsync record with `nat_update`, which gives a node allocated after the last checkpoint the NAT owner
//! `ino = nid`. Block addresses and node footers were right; only the NAT claimed the node was an inode (and the
//! mount-time recount counted it in `valid_inode_count`). This server reads such files correctly, Linux
//! `fsck.f2fs` calls the nodes unreachable, and a repair run there may delete the file data.
//!
//! A NAT entry is repaired only when ALL of these hold: it has a block address inside the main area; its node
//! footer names the nid itself (`footer.nid == nid`) and ANOTHER inode (`footer.ino != nid`, `footer.ofs != 0`);
//! that owner has a NAT entry that names itself, with a node whose footer says it is that inode; and the owner's
//! node tree (i_nid, indirect and double-indirect nodes, whose footers must name the owner too) holds `nid` at
//! exactly the position the footer's offset denotes (the Linux `get_node_path` numbering). One entry that
//! looks like the damage but fails a condition, or any entry whose footer does not name its own nid, leaves the
//! WHOLE volume alone: it is reported, nothing is written. The repair itself is a NAT owner change per entry plus the
//! recounted `valid_inode_count`, committed by ONE normal checkpoint (`write_checkpoint`: redo journal, atomic
//! commit block), so a power cut leaves the old or the new state. Idempotent: a clean volume writes nothing.
//!
//! Cost: one NAT pass (the mount's inode recount already makes it) plus one node-block read per inode entry
//! (`ino == nid`), nothing else. It is never on by default: `f2fs.ownerfix=1` (check) / `=2` (repair) on the kernel
//! command line scan every mount; `mount -o remount,ro|rw,f2fs_owner=check|repair` scans one volume that is
//! mounted. Report lines: `[F2FS] ownerfix: ...`. Never on a read-only or I/O-error mount (a check still runs).

use super::*;

#[derive(Default)]
pub(crate) struct Report {
    /// NAT entries that name themselves and have an address (the inodes the NAT claims).
    pub inodes: u32,
    /// Of those: footer names another inode and every condition holds (repairable).
    pub verified: u32,
    /// Footer names another inode but a condition fails, or the footer does not name its own nid: other damage.
    pub other: u32,
    pub repaired: u32,
    /// Repair asked, conditions met, and the checkpoint failed (nothing is durable).
    pub failed: bool,
    pub us: u64,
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
    let (pino, paddr) = nat_entry(ms, parent);
    let _ = pino;
    if !addr_ok(ms, paddr) { return 0; }
    let b = ms.cache.read(ms.dev, paddr as u64);
    if footer_nid(b) != parent || footer_ino(b) != owner { return 0; }
    r32(b, idx as usize * 4)
}

/// The nid the inode `owner` (at `oaddr`) holds at node offset `ofs`, 0 when none.
fn ref_at(ms: &mut MountState, owner: u32, oaddr: u32, ofs: u32) -> u32 {
    let ib = read_block_copy(ms, oaddr);
    if footer_nid(&ib) != owner || footer_ino(&ib) != owner { return 0; }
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

/// Scan the volume; with `repair` (and a clean, read-write mount, and nothing but verified entries) correct the
/// NAT owners and commit once. Prints one summary line and up to 8 entries.
pub(crate) fn scan(ms: &mut MountState, repair: bool) -> Report {
    let t0 = sched::monotonic_ns();
    let mut rep = Report::default();
    let last = ms.cp.next_free_nid.min(ms.sb.seg_cnt_nat / 2 * ms.sb.blocks_per_seg * NAT_ENTRY_PER_BLK as u32);
    let mut fixes: alloc::vec::Vec<(u32, u32, u32)> = alloc::vec::Vec::new();
    let mut shown = 0;
    let mut nid = ms.sb.root_ino;
    while nid < last {
        // The inode-claiming entries of this NAT block first (the cache entry is borrowed).
        let mut cand: alloc::vec::Vec<(u32, u32)> = alloc::vec::Vec::new();
        let first = (nid % NAT_ENTRY_PER_BLK as u32) as usize;
        let end = ((last - nid) as usize + first).min(NAT_ENTRY_PER_BLK);
        {
            let blk = ms.cache.read(ms.dev, ms.sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as u64);
            for i in first..end {
                let off = i * NAT_ENTRY_SIZE;
                let n = nid + (i - first) as u32;
                let addr = r32(blk, off + 5);
                if addr != 0 && r32(blk, off + 1) == n { cand.push((n, addr)); }
            }
        }
        nid += (end - first) as u32;
        for (n, addr) in cand {
            rep.inodes += 1;
            if !addr_ok(ms, addr) { rep.other += 1; continue; }
            let (fnid, fino, fofs) = footer_of(ms, addr);
            if fnid == n && fino == n { continue; }
            let mut owner_ok = false;
            if fnid == n && fino != 0 && fino != n && fofs != 0 {
                let (oino, oaddr) = nat_entry(ms, fino);
                if oino == fino && addr_ok(ms, oaddr) && ref_at(ms, fino, oaddr, fofs) == n { owner_ok = true; }
            }
            if owner_ok { rep.verified += 1; fixes.push((n, fino, addr)); } else { rep.other += 1; }
            if shown < 8 {
                shown += 1;
                dbg_str(if owner_ok { "[F2FS] ownerfix:   nid " } else { "[F2FS] ownerfix:   UNVERIFIED nid " });
                dbg_dec(n as usize); dbg_str(" footer nid "); dbg_dec(fnid as usize);
                dbg_str(" owner "); dbg_dec(fino as usize); dbg_str(" ofs "); dbg_dec(fofs as usize); dbg_str("\n");
            }
        }
    }
    let mut verdict = "check only";
    if repair {
        if ms.read_only || io_err(ms.dev) { verdict = "repair refused (read-only or I/O error mount)"; }
        else if rep.other != 0 { verdict = "repair refused (other damage, nothing written)"; }
        else if fixes.is_empty() { verdict = "nothing to repair"; }
        else {
            for &(n, owner, addr) in &fixes { nat_update_owned(ms, n, Some(owner), addr); }
            ms.cp.valid_inodes = nat_count_inodes(ms);
            if write_checkpoint(ms, false) { rep.repaired = fixes.len() as u32; verdict = "repaired"; }
            else { rep.failed = true; verdict = "repair checkpoint FAILED (old state kept)"; }
        }
    }
    rep.us = sched::monotonic_ns().saturating_sub(t0) / 1000;
    dbg_str("[F2FS] ownerfix: "); dbg_str(verdict);
    dbg_str(": inode entries "); dbg_dec(rep.inodes as usize);
    dbg_str(" foreign-owner nodes "); dbg_dec(rep.verified as usize);
    dbg_str(" other-damage "); dbg_dec(rep.other as usize);
    dbg_str(" repaired "); dbg_dec(rep.repaired as usize);
    dbg_str(" scan_us "); dbg_dec(rep.us as usize); dbg_str("\n");
    rep
}

/// The knob at mount (`f2fs.ownerfix=1|2`), after recovery and the inode recount.
pub(crate) fn at_mount(ms: &mut MountState) {
    match drivers::nvidia_probe::cmdline_opt("f2fs.ownerfix") {
        Some(1) => { scan(ms, false); }
        Some(2) => { scan(ms, true); }
        _ => {}
    }
}

/// `mount -o remount,f2fs_owner=check|repair` of the volume behind `port`: 0, -5 (repair checkpoint failed),
/// -22 (no such volume).
pub fn scan_by_port(port: u32, repair: bool) -> i32 {
    let mut mounts = lock_mounts();
    for slot in mounts.iter_mut() {
        if let Some(ref mut ms) = slot {
            if ms.port == port {
                let r = scan(ms, repair);
                return if r.failed { -5 } else { 0 };
            }
        }
    }
    -22
}
