//! Wrong owner entries in the segment summaries (SSA), put right once per volume.
//!
//! The import of a Linux checkpoint took over too few owner entries of logs that Linux had filled in old segments (until
//! 739376f01). A valid block whose entry is empty, or names what was there before, is nothing to this server, which does not
//! clean by the SSA. Linux's cleaner does: such an entry makes it ask for fsck.f2fs (CP_FSCK_FLAG), and its segment never
//! gets free. No entry can be judged by itself, only by the node that has the block.
//!
//! So a commit block says whether the entries are known to be right, as with the reservations (`resv.rs`): a mark tied to
//! its version. Linux carries the private area on and keeps the entries itself, so what the last LeandrOS kernel vouched
//! for stays true. A volume without the mark is walked once: every node of the NAT is read, and the entry of the node's
//! block and of every block it holds is compared, and corrected where it differs. That is one block read per node (a file has
//! one, a big file one more per 4 MiB), in a thread after the mount, a few nodes for each hold of the volume's lock. What is
//! written meanwhile gets right entries anyway. The next checkpoint then has the corrections and the mark together; before it
//! the walk is only repeated. It asks for no checkpoint, so a volume that is only read is not written.

use super::*;

/// u32: CRC over the checkpoint version and a tag. In the private area, after `resv::CP_RESV_SIG`.
pub(crate) const CP_SSA_SIG: usize = 2076;
const _: () = assert!(CP_SSA_SIG == resv::CP_RESV_SIG + 4);

fn sig(ver: &[u8]) -> [u8; 4] {
    let mut f = *b"\0\0\0\0\0\0\0\0SSA-GOOD";
    f[..8].copy_from_slice(&ver[..8]);
    lxchain::linux_crc(&f).to_le_bytes()
}

/// Mark commit block `b` (its version is in place): every valid block has its owner in the SSA.
pub(crate) fn set_mark(b: &mut [u8; BLOCK_SIZE]) {
    let s = sig(&b[CP_VER..]);
    b[CP_SSA_SIG..CP_SSA_SIG + 4].copy_from_slice(&s);
}

/// Are the entries of the volume with commit block `b` known to be right? `foreign`: Linux or its tools wrote it.
pub(crate) fn known_good(b: &[u8; BLOCK_SIZE], foreign: bool) -> bool {
    let ver = if foreign {
        if b[CP_OWN_VER..CP_SSA_SIG + 4].iter().all(|&x| x == 0) { return true; } // never one of ours
        CP_OWN_VER
    } else { CP_VER };
    b[CP_SSA_SIG..CP_SSA_SIG + 4] == sig(&b[ver..])
}

/// Nodes looked at for one hold of the lock (a run is repeated for every block it had to wait for).
const STEP: u32 = 16;

/// Compare and correct the entries of node `nid` and of the blocks it holds; how many were wrong.
fn node(ms: &mut MountState, nid: u32) -> u32 {
    let addr = nat_lookup(ms, nid);
    if addr == 0 || !sit_valid(ms, addr) { return 0; }
    let (ino, ofs, n) = {
        let b = ms.cache.read(ms.dev, addr as u64);
        if footer_nid(b) != nid { return 0; }
        let (ino, ofs) = (footer_ino(b), r32(b, NODE_FOOTER + 8) >> 3);
        let n = if ino == nid { inode_max_direct(b) } else if ofs == NODE_OFS_XATTR || lxchain::lx_ofs_indirect(ofs) { 0 } else { ADDRS_PER_BLOCK };
        (ino, ofs, n)
    };
    if (ino == nid) != (ofs == 0) { return 0; }
    let ver = nat_version(ms, nid);
    // A node's version is not used (Linux writes 0, this server the NAT's): another one is not wrong.
    let mut wrong = match ssa_get(ms, addr) { Some((n, 0)) if n == nid => 0, _ => ssa_set(ms, addr, nid, 0, Some(ver)) as u32 };
    for i in 0..n {
        let b = ms.cache.read(ms.dev, addr as u64);
        let a = if ino == nid { inode_get_blkaddr(b, i) } else { dnode_get_blkaddr(b, i) };
        if a == 0 || a == NEW_ADDR || !sit_valid(ms, a) { continue; }
        wrong += ssa_set(ms, a, nid, i as u16, Some(ver)) as u32;
    }
    wrong
}

/// Does the volume on `port` need the walk, and may it be written?
fn wanted(ms: &MountState) -> bool { !ms.ssa_ok && !ms.read_only && !io_err(ms.dev) }

/// Walk the volume on `port`. None: it went away, became read-only, or a block could not be read; the next mount walks again.
pub(crate) fn run(port: u32) -> Option<u32> {
    let t0 = sched::monotonic_ns();
    let (mut nid, mut wrong) = (1u32, 0u32);
    loop {
        let (next, n) = with_mount_ok(port, |ms| {
            if !wanted(ms) { return None; }
            let last = ms.sb.seg_cnt_nat / 2 * ms.sb.blocks_per_seg * NAT_ENTRY_PER_BLK as u32;
            let (mut at, mut seen, mut n) = (nid, 0, 0);
            // Free numbers cost nothing but their place in a table block: one such block for each hold at most.
            while at < last && seen < STEP && at - nid < NAT_ENTRY_PER_BLK as u32 {
                if nat_lookup(ms, at) != 0 { seen += 1; n += node(ms, at); }
                at += 1;
            }
            Some((if at >= last { 0 } else { at }, n))
        })??;
        wrong += n;
        if next == 0 { break; }
        nid = next;
        sched::kthread::cond_resched();
    }
    // Not in a run above: one that is taken back and repeated would leave the mark without its corrections.
    with_mount(port, |ms| if wanted(ms) { ms.ssa_ok = true; })?;
    dbg_str("[F2FS] segment summaries checked: "); dbg_dec(wrong as usize);
    dbg_str(" owner(s) corrected, ms "); dbg_dec((sched::monotonic_ns().saturating_sub(t0) / 1_000_000) as usize); dbg_str("\n");
    Some(wrong)
}

extern "C" fn thread(port: usize) -> ! {
    let _ = run(port as u32);
    sched::kthread_exit()
}

#[cfg(test)]
pub(crate) static STARTS: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// At the end of a mount or of a remount rw: start the walk if the volume needs it.
pub(crate) fn start(port: u32) {
    if with_mount(port, |ms| wanted(ms)) != Some(true) { return; }
    #[cfg(test)]
    STARTS.fetch_add(1, atomic::Ordering::Relaxed);
    if sched::spawn_with_arg_named(thread, port as usize, b"f2fs-ssa").is_none() {
        dbg_str("[F2FS] no thread to check the segment summaries; the next mount does it\n");
    }
}
