//! Crash consistency of this f2fs server (lane f2fsync, 2026-10-19):
//! atomic checkpoints, roll-forward fsync and node-id recycling.
//!
//! ## Why a journal
//!
//! This server updates node and data blocks in place, and NAT and SIT have a
//! single copy each (no upstream NAT/SIT sets with version bitmaps). A
//! checkpoint used to write every dirty block home and then the commit block,
//! so a crash in the middle left some NAT/SIT/inode/dentry blocks of the new
//! state next to the rest of the old one: the old commit block then described
//! a volume that no longer existed (blocks referenced but free in the SIT,
//! dentries naming inodes the NAT did not map).
//!
//! Now a checkpoint is a redo transaction. Every dirty block is classified:
//!
//! - **direct**: regular-file data (tagged by `write_file_data`), or a block
//!   allocated since the last snapshot ("fresh": free in the durable
//!   checkpoint, and the allocator never reuses a block freed since it, see
//!   `prot_*`). Nothing durable refers to its old contents, so it is written
//!   in place before the commit.
//! - **journal**: everything else (NAT, SIT, existing inode/dnode blocks,
//!   existing dentry blocks). Their images go to the free blocks of the
//!   checkpoint pack being written (an index of home addresses first), and
//!   only after the commit block is on the medium are they written home.
//!
//! Order: direct + journal, flush, commit block (CRC32, journal size and
//! CRC), flush, home writes. A crash before the commit leaves every home
//! location as the previous checkpoint wrote it; after it, the mount replays
//! the journal of the newest valid pack (idempotent). A journal larger than
//! the pack's 511 spare blocks continues in whole free main-area segments
//! (listed in the commit block, reserved until the next checkpoint commits).
//!
//! With the option `lxcp` a checkpoint has Linux's own form instead, without a journal: `durable/lxcp.rs`.
//!
//! ## Roll-forward fsync
//!
//! fsync of a regular file no longer needs a checkpoint. With `CpSeq::lock` held
//! (no checkpoint in flight) it writes the file's dirty data blocks in place,
//! flushes, appends one record to the durable pack (after its journal): a
//! header listing `(nid, home address)` of every dirty node block of the file
//! plus their images, CRC-protected and stamped with the durable checkpoint's
//! version and a sequence number, then flushes. The node blocks stay dirty
//! and reach home through the next checkpoint, which makes the records
//! obsolete. Cost is proportional to the file's dirty state, not the volume's.
//!
//! The mount replays the records (upstream f2fs's roll-forward recovery):
//! per inode it walks the block tree as the checkpoint has it, installs the
//! images (NAT entries follow), walks it again, and moves the difference in
//! the SIT (blocks only the new tree uses become valid, blocks only the old
//! tree used become free, nids it dropped lose their NAT entry). A file
//! created since the checkpoint (and touched by no other namespace operation)
//! carries the dentry mark: its name is re-added to its parent from the
//! inode's i_pino/i_name. Any other namespace change of the file since the
//! checkpoint (link, unlink, rename) or a directory makes fsync take a full
//! checkpoint, as before.
//!
//! ## Node ids
//!
//! A freed node id loses its NAT entry and becomes reusable once a checkpoint
//! recording the free is on the medium (pending -> in flight -> pool). When
//! the bump allocator reaches the end of the NAT the NAT is scanned for free
//! entries.

use super::*;
use crate::cplaps::{Laps, Part};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

pub(crate) mod lxcp;

// ── On-disk format ───────────────────────────────────────────────────────────

/// Commit-block extension: "LPJ1" at `CPJ_MAGIC_OFF` marks a pack written by
/// this design (the commit block then carries a CRC32 at `CP_CRC_OFF`).
pub(crate) const CPJ_MAGIC: u32 = 0x314A_504C;
pub(crate) const CPJ_MAGIC_OFF: usize = 3072;
pub(crate) const CPJ_BLOCKS_OFF: usize = 3076;
const CPJ_COUNT_OFF: usize = 3080;
const CPJ_CRC_OFF: usize = 3084;
const CPJ_NEXT_OFF: usize = 3088;
const CPJ_EXT_OFF: usize = 3092;
const CPJ_EXT_MAX: usize = 64;
/// Unknown-feature mask (lane f2fsrf): a u32 after the extent list. Bit 0 =
/// "LRF1 roll-forward records may be present" (informational). A kernel that
/// finds a set bit outside `CPJ_INCOMPAT_KNOWN` mounts the volume read-only.
/// Kernels older than this lane ignore the field.
pub(crate) const CPJ_INCOMPAT_OFF: usize = 3360;
// The own-heads field (lane f2fscrc3) sits between the extension list and the incompat word.
const _: () = assert!(CPJ_EXT_OFF + 4 * CPJ_EXT_MAX <= crate::CP_OWN_HEADS && crate::CP_OWN_HEADS + 12 <= CPJ_INCOMPAT_OFF);
pub(crate) const CPJ_INCOMPAT_RF: u32 = 1;
pub(crate) const CPJ_INCOMPAT_KNOWN: u32 = CPJ_INCOMPAT_RF;
// Every dirty/write-back slot fits: the cache holds at most 2 * CACHE_MAX_SLOTS
// slots, the pack at least 511 journal blocks, an extension 512 (lane f2fsfu).
// The emergency spare chunk (`grow_spare`) may exceed `grow_max` by one chunk.
const _: () = assert!(2 * crate::CACHE_MAX_SLOTS + crate::CACHE_CHUNK
                      + (2 * crate::CACHE_MAX_SLOTS + crate::CACHE_CHUNK + JIX_PER_BLK - 1) / JIX_PER_BLK
                      <= 511 + CPJ_EXT_MAX * 512);
pub(crate) const CP_CRC_OFF: usize = 4092;
/// Linux layout (lane f2fscrc, L12 #46): `checksum_offset` holds
/// CP_CHKSUM_OFFSET (4092) and the CRC at `CP_CRC_OFF` is Linux's f2fs_crc32
/// (crc32_le seeded with the superblock magic, no inversion). A commit block
/// whose field is 0 was written before this lane: zlib CRC32 there, and its
/// journal and roll-forward records may use the whole pack.
pub(crate) const CP_CHKSUM_FIELD: usize = 164;
/// Blocks at the end of every pack this kernel's journal and records stay out
/// of (lane f2fscrc4, L12 #46). Linux's validate_checkpoint wants
/// `F2FS_CP_PACKS < cp_pack_total_block_count <= blocks_per_seg` and a copy
/// of the commit block (same version, valid CRC) as the pack's last block,
/// and restore_curseg_summaries reads normal summaries from the blocks just
/// before it (data at total-7..-5 and node at total-4..-2 on an unmount
/// checkpoint, data at total-4..-2 otherwise). So the commit block says
/// total = the whole pack, the last block is the footer, and the six blocks
/// before it stay zero (empty summaries and journals).
pub(crate) const LINUX_TAIL: u32 = 7;
/// Lane f2fscrc packs before f2fscrc4 said total = 1 and kept six blocks free.
pub(crate) const LINUX_TAIL_V1: u32 = 6;
/// The tail the pack of commit block `b` reserves (0: pre-f2fscrc, whole pack).
pub(crate) fn cp_tail(b: &[u8; BLOCK_SIZE]) -> u32 {
    if cp_is_legacy(b) { 0 } else if r32(b, crate::CP_PACK_TOTAL) <= 2 { LINUX_TAIL_V1 } else { LINUX_TAIL }
}
/// Linux's f2fs_crc32 over `data`.
pub(crate) fn linux_crc(data: &[u8]) -> u32 { !crc32_upd(!F2FS_MAGIC, data) }
/// Linux's checksum of a commit block that has it in front of the version bitmaps (`CP_LARGE_NAT_BITMAP_FLAG`): of all but
/// the four bytes it is in (`f2fs_checkpoint_chksum`).
pub(crate) fn large_nat_crc(b: &[u8; BLOCK_SIZE]) -> u32 {
    let c = crc32_upd(!F2FS_MAGIC, &b[..crate::CP_VER_BITMAP]);
    !crc32_upd(c, &b[crate::CP_VER_BITMAP + 4..])
}
/// Commit block written before lane f2fscrc (zlib CRC, full-size pack)?
pub(crate) fn cp_is_legacy(b: &[u8; BLOCK_SIZE]) -> bool { r32(b, CP_CHKSUM_FIELD) != CP_CRC_OFF as u32 }
/// Stamp `checksum_offset` and the Linux CRC into a finished commit block.
pub(crate) fn cp_seal(b: &mut [u8; BLOCK_SIZE]) {
    w32(b, CP_CHKSUM_FIELD, CP_CRC_OFF as u32);
    let c = linux_crc(&b[..CP_CRC_OFF]);
    w32(b, CP_CRC_OFF, c);
}
/// Orphan list (lane f2fsorphan): a u32 count at `CPJ_ORPHAN_CNT_OFF`, then
/// the nids of inodes whose last name was gone while a descriptor or mapping
/// still held them when the checkpoint was cut (Linux's orphan area). Inside
/// the commit block, so under its CRC. The mount reaps every listed inode
/// that is still an unlinked inode. No feature bit: a kernel older than this
/// lane ignores the field (it only leaks such an inode, as before) and writes
/// zeroes there.
const CPJ_ORPHAN_CNT_OFF: usize = 3364;
const CPJ_ORPHAN_OFF: usize = 3368;
pub(crate) const CPJ_ORPHAN_MAX: usize = (CP_CRC_OFF - CPJ_ORPHAN_OFF) / 4;

/// Write the mount's orphan list into commit block `cp` (at most
/// `CPJ_ORPHAN_MAX`; the rest leak on a crash, as every orphan did before).
pub(crate) fn put_orphans(ms: &MountState, cp: &mut [u8; BLOCK_SIZE]) {
    let mut n = 0;
    for &ino in ms.orphans.iter().chain(&ms.stuck).take(CPJ_ORPHAN_MAX) {
        w32(cp, CPJ_ORPHAN_OFF + 4 * n, ino);
        n += 1;
    }
    w32(cp, CPJ_ORPHAN_CNT_OFF, n as u32);
}

/// The orphan list of commit block `cp` (empty for a pre-LPJ1 pack).
pub(crate) fn orphans_of(cp: &[u8; BLOCK_SIZE]) -> Vec<u32> {
    if r32(cp, CPJ_MAGIC_OFF) != CPJ_MAGIC { return Vec::new(); }
    let n = (r32(cp, CPJ_ORPHAN_CNT_OFF) as usize).min(CPJ_ORPHAN_MAX);
    (0..n).map(|q| r32(cp, CPJ_ORPHAN_OFF + 4 * q)).collect()
}

/// Journal index block: magic, entries in this block, then home addresses.
const JIX_MAGIC: u32 = 0x5849_4A4C; // "LJIX"
const JIX_HDR: usize = 16;
const JIX_PER_BLK: usize = (BLOCK_SIZE - JIX_HDR) / 4;

/// Roll-forward record header.
const RF_MAGIC: u32 = 0x3146_524C; // "LRF1"
const RF_FLAG_DENTRY: u32 = 1;
/// The header carries `dcnt` (addr, crc32c) entries for the record's newly bound data blocks.
const RF_FLAG_DCRC: u32 = 2;
/// Flush #1 was issued before this record: no verification needed.
const RF_FLAG_FLUSHED: u32 = 4;
/// Seal record (a copy of the previous record's first node, written before an in-place overwrite).
const RF_FLAG_SEAL: u32 = 8;
const RF_DCNT_OFF: usize = 36;
const RF_HDR: usize = 64;
pub(crate) const RF_MAX_NODES: usize = (BLOCK_SIZE - RF_HDR) / 8;

// ── CRC32 (IEEE, as Python's zlib.crc32) ─────────────────────────────────────

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC_TABLE: [u32; 256] = crc_table();

pub(crate) fn crc32_upd(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &b in data { c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8); }
    !c
}

/// A commit block with the journal extension: is its CRC right?
pub(crate) fn cp_block_valid(b: &[u8; BLOCK_SIZE]) -> bool {
    let want = r32(b, CP_CRC_OFF);
    if cp_is_legacy(b) { crc32_upd(0, &b[..CP_CRC_OFF]) == want } else { linux_crc(&b[..CP_CRC_OFF]) == want }
}

pub(crate) fn cp_block_has_journal(b: &[u8; BLOCK_SIZE]) -> bool {
    r32(b, CPJ_MAGIC_OFF) == CPJ_MAGIC
}

// ── Switches and the crash-test hook ─────────────────────────────────────────

/// `f2fs.rf=0`: fsync takes a full checkpoint every time (the pre-f2fsync
/// behaviour), for A/B timing.
pub(crate) fn rf_enabled() -> bool {
    static S: atomic::AtomicU8 = atomic::AtomicU8::new(0);
    match S.load(atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = drivers::nvidia_probe::cmdline_opt("f2fs.rf").map_or(true, |v| v != 0);
            S.store(if on { 1 } else { 2 }, atomic::Ordering::Relaxed);
            if !on { dbg_str("[F2FS] f2fs.rf=0: every fsync takes a full checkpoint\n"); }
            on
        }
    }
}

/// `f2fs.lxchain` (default ON since lane lapf2fslx; `f2fs.lxchain=0` turns it
/// off): roll-forward fsync also writes a Linux warm-node chain, so a Linux
/// mount replays it. Needs `rf`. Laptop NVMe A/B: ~2.05 ms vs ~2.15 ms per fsync.
pub(crate) fn lx_enabled() -> bool {
    static S: atomic::AtomicU8 = atomic::AtomicU8::new(0);
    match S.load(atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = rf_enabled() && drivers::nvidia_probe::cmdline_opt("f2fs.lxchain").map_or(true, |v| v != 0);
            S.store(if on { 1 } else { 2 }, atomic::Ordering::Relaxed);
            if on { dbg_str("[F2FS] f2fs.lxchain on: fsync also writes the Linux warm-node chain\n"); }
            on
        }
    }
}
/// `f2fs.rfdcrc=0`: flush #1 before every record (the pre-f2fs1fl order), for A/B timing.
fn rf_dcrc_enabled() -> bool {
    static S: atomic::AtomicU8 = atomic::AtomicU8::new(0);
    match S.load(atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = drivers::nvidia_probe::cmdline_opt("f2fs.rfdcrc").map_or(RF_DCRC_DEFAULT, |v| v != 0);
            S.store(if on { 1 } else { 2 }, atomic::Ordering::Relaxed);
            on
        }
    }
}
const RF_DCRC_DEFAULT: bool = true;

/// Device of the /mnt volume armed by `crash_arm`; the rfdrop/lxtorn hooks count only its fsyncs.
pub(crate) static RFDROP_DEV: atomic::AtomicUsize = atomic::AtomicUsize::new(usize::MAX);

/// `f2fs.rfdrop=K` (test only): the K-th record with data CRC entries is written without its data
/// (a volatile cache that reordered the writes), then every write to the volume is dropped.
fn rf_drop_hit(dev: usize) -> bool {
    static N: atomic::AtomicU32 = atomic::AtomicU32::new(0);
    let k = drivers::nvidia_probe::cmdline_opt("f2fs.rfdrop").unwrap_or(0) as u32;
    k != 0 && dev == RFDROP_DEV.load(atomic::Ordering::SeqCst) && N.fetch_add(1, atomic::Ordering::Relaxed) + 1 == k
}

/// Power cut now: every further write and flush to `dev` fails.
pub(crate) fn crash_kill(dev: usize) {
    CRASH_DEV.store(dev, atomic::Ordering::SeqCst);
    CRASH_LEFT.store(0, atomic::Ordering::SeqCst);
    CRASH_HIT.store(true, atomic::Ordering::SeqCst);
}

/// R2 emergency seal (lane f2fsr2): the seal record for the last roll-forward record, kept ready
/// in a buffer allocated at mount, so eviction can seal and then write an unsealed block in place
/// without allocating. Armed only while no fsync holds a reservation (no Phase 2 in flight).
pub(crate) struct ESeal {
    /// Seal header block, then the last record's first node image.
    pub buf: Box<[u8]>,
    pub armed: bool,
    /// The seal is on the medium: the next fsync reservation skips 2 blocks and one sequence number.
    pub used: bool,
    /// Where it goes: behind the last record that is on the medium. 0: nowhere.
    pub at: u64,
    pub seq: u32,
    pub ver: u64,
    pub ino: u32,
    pub nid: u32,
    pub addr: u32,
}

impl ESeal {
    /// `buf`: two blocks.
    pub(crate) fn new(buf: Box<[u8]>) -> Self {
        ESeal { buf, armed: false, used: false,
                at: 0, seq: 0, ver: 0, ino: 0, nid: 0, addr: 0 }
    }
    fn arm(&mut self, ms_at: u64, seq: u32, ver: u64, tail: &(u32, u32, u32, Box<[u8; BLOCK_SIZE]>)) {
        self.buf[BLOCK_SIZE..].copy_from_slice(&tail.3[..]);
        self.at = ms_at; self.seq = seq; self.ver = ver;
        self.ino = tail.0; self.nid = tail.1; self.addr = tail.2;
        self.armed = true;
        self.used = false;
    }
}

/// R2: an eviction sealed the last record in place: its 2 blocks and sequence number are taken.
fn p1_settle_used(ms: &mut MountState) {
    if ms.cache.eseal.used {
        ms.cache.eseal.used = false;
        ms.dur.rf_next += 2;
        ms.dur.rf_seq += 1;
    }
}

/// Phase 1 leaves without a record: account a consumed seal and re-arm.
fn p1_bail(ms: &mut MountState) -> Option<Result<(), ()>> { p1_settle_used(ms); eseal_arm(ms); None }
/// The same for a block of the last checkpoint's journal (`jhomes`), counted: this is what the guard costs.
fn p1_jguard(ms: &mut MountState) -> Option<Result<(), ()>> { RF_JGUARD.fetch_add(1, atomic::Ordering::Relaxed); p1_bail(ms) }
fn p1_ok(ms: &mut MountState) -> Option<Result<(), ()>> { p1_settle_used(ms); eseal_arm(ms); Some(Ok(())) }
/// Nothing of the file is dirty. That is not "on the medium" when an eviction wrote blocks in place since the last flush
/// (they may be this file's): then a checkpoint, which flushes.
/// With nothing dirty the volume may still need a flush, or a checkpoint that retires the journal: something was written in place.
pub(crate) fn owes_cp(ms: &MountState) -> bool { ms.cache.evicted.due() || ms.cache.jh.stale() }
fn p1_clean(ms: &mut MountState) -> Option<Result<(), ()>> { if owes_cp(ms) { p1_bail(ms) } else { p1_ok(ms) } }

/// Arm the emergency seal for the last record (needs its tail image and room for 2 more blocks).
fn eseal_arm(ms: &mut MountState) {
    // (`rf_end` 0 after a failed write: `at` stays the place right behind the last good record)
    if !ms.cache.eseal_on || ms.dur.rf_end == 0 || ms.cache.unsealed.is_empty() { return; }
    if ms.dur.rf_next + 2 > ms.dur.rf_end { ms.cache.eseal.at = 0; return; }
    let at = pack_base(ms, ms.dur.durable_pack) + ms.dur.rf_next as u64;
    let (seq, ver) = (ms.dur.rf_seq, ms.dur.durable_ver);
    if let Some(t) = ms.dur.rf_tail.as_ref() { ms.cache.eseal.arm(at, seq, ver, t); }
}

/// Write and flush the armed seal (no allocation). The record is the one `fsync_rf` builds.
pub(crate) fn eseal_write(dev: usize, e: &mut ESeal) -> bool {
    eseal_fill(e);
    let mut cmds = 0u32;
    if !dws(dev, e.at, &e.buf, &mut cmds) { return false; }
    RF_FLUSH.fetch_add(1, atomic::Ordering::Relaxed);
    dflush(dev)
}

/// The header of the seal in front of its node.
fn eseal_fill(e: &mut ESeal) {
    {
        let h = &mut e.buf[..BLOCK_SIZE];
        h.fill(0);
        w32(h, 0, RF_MAGIC);
        w32(h, 4, RF_FLAG_SEAL);
        w64(h, 8, e.ver);
        w32(h, 16, e.seq);
        w32(h, 20, 1);
        w32(h, 28, e.ino);
        w32(h, RF_HDR, e.nid);
        w32(h, RF_HDR + 4, e.addr);
    }
    let crc = crc32_upd(crc32_upd(0, &e.buf[..BLOCK_SIZE]), &e.buf[BLOCK_SIZE..]);
    w32(&mut e.buf[..BLOCK_SIZE], 24, crc);
}

/// `f2fs.rfaudit=1` (tests): flag any in-place write of a block the last record left unsealed.
pub(crate) fn rf_audit_on() -> bool {
    static S: atomic::AtomicU8 = atomic::AtomicU8::new(0);
    match S.load(atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = drivers::nvidia_probe::cmdline_opt("f2fs.rfaudit").map_or(false, |v| v != 0);
            S.store(if on { 1 } else { 2 }, atomic::Ordering::Relaxed);
            on
        }
    }
}

/// A block of `U` is about to be written in place without proof (a seal, or a newer record).
pub(crate) fn rf_audit_hit(site: &str, blk: u64) {
    RF_AUDIT.fetch_add(1, atomic::Ordering::Relaxed);
    dbg_str("[F2FS] rfaudit: unsealed block ");
    dbg_dec(blk as usize);
    dbg_str(" written in place at ");
    dbg_str(site);
    dbg_str("\n");
}

/// `f2fs.rfverify=0` (negative control): skip the mount-time CRC check of the last record.
fn rf_verify_enabled() -> bool { drivers::nvidia_probe::cmdline_opt("f2fs.rfverify").map_or(true, |v| v != 0) }
pub(crate) use vfs_server::{F2FS_RF_FLUSH as RF_FLUSH, F2FS_RF_SEAL as RF_SEAL, F2FS_RF_DCRC_BLOCKS as RF_DCRC_BLOCKS,
                      F2FS_RF_FLUSHED_MODE as RF_FLUSHED_MODE, F2FS_RF_DROP as RF_DROP,
                      F2FS_RF_EVICT_SEAL as RF_EVICT_SEAL, F2FS_RF_AUDIT as RF_AUDIT, F2FS_RF_JGUARD as RF_JGUARD};
pub(crate) use vfs_server::{F2FS_LX_CHAINED as LX_CHAINED,
                      F2FS_LX_FALLBACK as LX_FALLBACK, F2FS_LX_NODES as LX_NODES};

/// `f2fs.crashpt=N` (crash-consistency test only): on the volume mounted
/// under /mnt, every device write after the N-th block is dropped, as if the
/// power failed there, and reported as failed (so is every flush), so no
/// fsync after that point claims success; "[F2FS] crashpoint" is logged
/// once and the test harness kills the machine.
static CRASH_DEV: atomic::AtomicUsize = atomic::AtomicUsize::new(usize::MAX);
static CRASH_LEFT: atomic::AtomicU64 = atomic::AtomicU64::new(u64::MAX);
static CRASH_HIT: atomic::AtomicBool = atomic::AtomicBool::new(false);

/// fsync fell back to a full checkpoint because the roll-forward area is full
/// or the durable checkpoint left none (lane f2fsfu, L4.11). Perf only.
/// Set by `fsync_rf` when the roll-forward area passes 75%: the handler then
/// kicks the background checkpoint so fsync rarely meets a full area.
pub(crate) static RF_KICK: atomic::AtomicBool = atomic::AtomicBool::new(false);
static RF_KICKS: atomic::AtomicU64 = atomic::AtomicU64::new(0);
pub(crate) fn rf_high(ms: &MountState) -> bool {
    let d = &ms.dur;
    (d.rf_end > d.rf_start && d.rf_next >= d.rf_start
        && (d.rf_next - d.rf_start) as u64 * 4 >= (d.rf_end - d.rf_start) as u64 * 3)
        || (d.lx_open && d.lx_next as u64 * 4 >= (ms.sb.blocks_per_seg as u64 - 1) * 3)
}
static RF_FULL: atomic::AtomicU64 = atomic::AtomicU64::new(0);
fn rf_full_note() {
    let n = RF_FULL.fetch_add(1, atomic::Ordering::Relaxed);
    if n == 0 || n.is_power_of_two() {
        dbg_str("[F2FS] fsync: roll-forward area full, checkpointing instead (count ");
        dbg_dec((n + 1) as usize);
        dbg_str(")\n");
    }
}

/// `f2fs.cpfail=1` (test only): on the volume mounted under /mnt every third
/// `cp_prepare` fails as if memory or journal space had run out, which forces
/// the emergency (zero-copy) commit path. `f2fs.cpfail=2`: every `cp_prepare` fails.
/// `f2fs.cpfail=3`: every `cp_prepare` AND every emergency commit fails (nothing
/// is written, every block stays dirty): fsync must report EIO (lane cpseqfix).
static CPFAIL_DEV: atomic::AtomicUsize = atomic::AtomicUsize::new(usize::MAX);
static CPFAIL_N: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static CPFAIL_MODE: atomic::AtomicU8 = atomic::AtomicU8::new(1);

/// `dev` is the volume last mounted under /mnt/ (tests): the one injected failures may hit.
pub(crate) fn is_test_volume(dev: usize) -> bool { RFDROP_DEV.load(atomic::Ordering::Relaxed) == dev }

/// The volume at `mount_point` is being mounted: injected failures hit it from here on, if it is under /mnt/.
pub(crate) fn test_volume(dev: usize, mount_point: &str) {
    if mount_point.starts_with("/mnt/") { RFDROP_DEV.store(dev, atomic::Ordering::SeqCst); }
}

/// Host tests: every third snapshot fails, and the commit after the next `unknown` ones is written but reported as failed.
#[cfg(test)]
pub(crate) fn test_faults(dev: usize, snapshots: bool, unknown: u64) {
    CPFAIL_MODE.store(1, atomic::Ordering::SeqCst);
    CPFAIL_DEV.store(if snapshots { dev } else { usize::MAX }, atomic::Ordering::SeqCst);
    CPUNK_LEFT.store(unknown, atomic::Ordering::SeqCst);
    CPUNK_DEV.store(if unknown != 0 { dev } else { usize::MAX }, atomic::Ordering::SeqCst);
}

pub(crate) fn crash_arm(dev: usize, mount_point: &str) {
    if !mount_point.starts_with("/mnt/") { return; }
    test_volume(dev, mount_point);
    if let Some(m @ (1 | 2 | 3)) = drivers::nvidia_probe::cmdline_opt("f2fs.cpfail") {
        CPFAIL_MODE.store(m as u8, atomic::Ordering::SeqCst);
        CPFAIL_DEV.store(dev, atomic::Ordering::SeqCst);
        dbg_str(match m {
            1 => "[F2FS] cpfail test armed: mode 1 (every 3rd checkpoint snapshot fails)\n",
            2 => "[F2FS] cpfail test armed: mode 2 (every checkpoint snapshot fails)\n",
            _ => "[F2FS] cpfail test armed: mode 3 (every checkpoint and emergency commit fails)\n",
        });
    }
    if let Some(k) = drivers::nvidia_probe::cmdline_opt("f2fs.cpunk") {
        CPUNK_LEFT.store(k, atomic::Ordering::SeqCst);
        CPUNK_DEV.store(dev, atomic::Ordering::SeqCst);
        dbg_str("[F2FS] cpunk test armed: the K-th commit is reported failed after it landed\n");
    }
    // `f2fs.crashpt_mount=K`: arm at the K-th such mount of this boot
    // (default 1), so the harness can check the previous crash first.
    static MOUNTS: atomic::AtomicU64 = atomic::AtomicU64::new(0);
    let k = MOUNTS.fetch_add(1, atomic::Ordering::SeqCst) + 1;
    if k != drivers::nvidia_probe::cmdline_opt("f2fs.crashpt_mount").unwrap_or(1) {
        if CRASH_DEV.load(atomic::Ordering::SeqCst) == dev { CRASH_DEV.store(usize::MAX, atomic::Ordering::SeqCst); }
        return;
    }
    if let Some(n) = drivers::nvidia_probe::cmdline_opt("f2fs.crashpt") {
        CRASH_LEFT.store(n, atomic::Ordering::SeqCst);
        CRASH_DEV.store(dev, atomic::Ordering::SeqCst);
        CRASH_HIT.store(false, atomic::Ordering::SeqCst);
        dbg_str("[F2FS] crash test armed: writes stop after f2fs.crashpt device writes\n");
    }
}

/// `f2fs.cpunk=K` (test only): the K-th commit block written after the mount
/// lands on the medium but is reported as failed, the "unknown outcome" of a
/// commit write or its flush (a timeout, a link reset): see `CpIo::commit_sent`.
static CPUNK_DEV: atomic::AtomicUsize = atomic::AtomicUsize::new(usize::MAX);
static CPUNK_LEFT: atomic::AtomicU64 = atomic::AtomicU64::new(0);

fn cpunk_hit(dev: usize) -> bool {
    if CPUNK_DEV.load(atomic::Ordering::Relaxed) != dev { return false; }
    let n = CPUNK_LEFT.load(atomic::Ordering::SeqCst);
    if n == 0 { return false; }
    CPUNK_LEFT.store(n - 1, atomic::Ordering::SeqCst);
    if n > 1 { return false; }
    dbg_str("[F2FS] cpunk: commit block written, reported failed (unknown outcome)\n");
    true
}

/// Asked before every write. False: the write must be dropped and fail: the simulated power cut, or a volume with a
/// failed read. That read may have been one of the checkpoint that is now being written: a SIT block it could not read
/// looks like 55 free segments, and its journal would land on live files.
pub(crate) fn crash_pass(dev: usize, nblocks: u64) -> bool {
    if crate::io_err(dev) { return false; }
    if CRASH_DEV.load(atomic::Ordering::Relaxed) != dev { return true; }
    let left = CRASH_LEFT.load(atomic::Ordering::SeqCst);
    if left >= nblocks {
        CRASH_LEFT.store(left - nblocks, atomic::Ordering::SeqCst);
        return true;
    }
    CRASH_LEFT.store(0, atomic::Ordering::SeqCst);
    if !CRASH_HIT.swap(true, atomic::Ordering::SeqCst) {
        dbg_str("[F2FS] crashpoint reached: further writes to the test volume are dropped\n");
    }
    false
}

pub(crate) fn crash_dead(dev: usize) -> bool {
    CRASH_DEV.load(atomic::Ordering::Relaxed) == dev && CRASH_HIT.load(atomic::Ordering::SeqCst)
}

fn dw(dev: usize, blk: u64, buf: &[u8; BLOCK_SIZE]) -> bool {
    if !crash_pass(dev, 1) { return false; }
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::write_block(dev, blk, buf);
    crate::io_charge(dev, crate::IO_WRITE, t0);
    r
}

/// The checkpoint commit block: PREFLUSH|FUA. Every earlier block of the pack was already
/// flushed by `dflush`, so the PREFLUSH is a cheap no-op on a drained cache; FUA makes the
/// commit block durable on its own (native FUA bit on NVMe, write + flush elsewhere), which
/// is the atomic step of the checkpoint.
fn dw_commit(dev: usize, blk: u64, buf: &[u8; BLOCK_SIZE]) -> bool {
    if !crash_pass(dev, 1) { return false; }
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::write_blocks_flags(dev, blk, buf, drivers::blockdev::WRITE_FUA | drivers::blockdev::WRITE_PREFLUSH);
    crate::io_charge(dev, crate::IO_WRITE, t0);
    r
}

/// Write `data` (whole blocks) at `blk` in requests of `WB_IO_BLOCKS`.
/// Write a pack's Linux tail at `at`: the whole of it from `tail` (LINUX_TAIL
/// blocks: the six summary or zero blocks, the last one is filled in here), or
/// only the footer copy of the sealed commit block when there is none.
fn write_tail(dev: usize, at: u64, cp: &[u8; BLOCK_SIZE], tail: Option<&mut Vec<u8>>, cmds: &mut u32) -> bool {
    match tail {
        Some(t) => { t[(LINUX_TAIL as usize - 1) * BLOCK_SIZE..].copy_from_slice(cp); dws(dev, at, t, cmds) }
        None => { *cmds += 1; dw(dev, at + LINUX_TAIL as u64 - 1, cp) }
    }
}

/// [`write_tail`] of the emergency commit, which has no memory to build a tail
/// in: one block at a time from the stack, each tried twice as the batch of the
/// normal commit does. `sums`: the volume holds summaries.
fn write_tail_emerg(ms: &mut MountState, at: u64, cp: &[u8; BLOCK_SIZE], zero: bool, sums: bool, logs: &crate::LinuxLogs, umount: bool, cmds: &mut u32) -> bool {
    let dev = ms.dev;
    let put = |blk: u64, b: &[u8; BLOCK_SIZE]| (0..2).any(|_| !mm::failinj::fail(mm::failinj::F2FS_TAIL_IO) && dw(dev, blk, b));
    let mut ok = true;
    if sums || zero {
        for slot in 0..LINUX_TAIL as usize - 1 {
            let mut b = [0u8; BLOCK_SIZE];
            if sums { crate::lx_tail_block(ms, logs, umount, slot, &mut b); }
            *cmds += 1;
            ok &= put(at + slot as u64, &b);
        }
    }
    *cmds += 1;
    ok & put(at + LINUX_TAIL as u64 - 1, cp)
}

/// Write a sealed commit block `cp_buf` and the pack's Linux tail.
/// Returns (commit written, tail written). On a volume whose version bitmaps
/// reach the private area (`SbInfo::big_cp`), Linux owns that area of the
/// commit block, so the private fields live in the footer copy instead
/// (Linux only needs the footer's version and CRC): the footer goes first and
/// is flushed, then the commit block, with the area zeroed (= every SIT/NAT
/// block is in copy 0) and resealed. The commit block stays the atomic step.
fn commit_pack(dev: usize, big: bool, cp_blkno: u64, payload: u32, cp_buf: &[u8; BLOCK_SIZE],
                pre_tail: bool, cmds: &mut u32, tail: impl FnOnce(&[u8; BLOCK_SIZE], &mut u32) -> bool) -> (bool, bool) {
    if !big {
        // The tail and footer went out with the journal, before its flush,
        // so the commit block never lands on a stale tail.
        return (dw_commit(dev, cp_blkno, cp_buf), pre_tail);
    }
    // cp_payload blocks hold Linux's SIT version bitmap: all zero = every SIT
    // block is in copy 0 (rewritten each time: the other pack may hold the
    // bits a Linux checkpoint left there).
    static ZEROS: [u8; 8 * BLOCK_SIZE] = [0; 8 * BLOCK_SIZE];
    let mut at = 0;
    while at < payload as usize {
        let n = (payload as usize - at).min(8);
        if !dws(dev, cp_blkno + 1 + at as u64, &ZEROS[..n * BLOCK_SIZE], cmds) { return (false, false); }
        at += n;
    }
    if !(tail(cp_buf, cmds) && dflush(dev)) { return (false, false); }
    let real = crate::lxchain::head_block(cp_buf, true);
    (dw_commit(dev, cp_blkno, &real), true)
}

/// Blocks per write request of a checkpoint's write phase. The 120 KiB of
/// `WB_IO_BLOCKS` is one USB MSC command; NVMe and virtio-blk split a longer
/// request into commands that are all in flight together, so a whole run
/// (`MAX_RUN`) goes out at once: 64 MiB of copy went 30 blocks/cmd, one
/// command at a time, at ~700 MB/s, Linux's queue-depth write-back ~1.2 GB/s.
fn wb_io_blocks(dev: usize) -> usize {
    let p = drivers::blkdev::dev_path(dev);
    if p.starts_with("/dev/nvme") || p.starts_with("/dev/vd") { NVME_RUN } else { WB_IO_BLOCKS }
}

/// Longest run of adjacent data blocks one checkpoint or roll-forward write
/// request covers: 1 MiB on a queued device (about 2 commands in flight). The
/// mount lock is held across the request, so 4 MiB (1024) made a reader wait
/// 0.7-2.9 s behind it (f2fsatomictest); 1 MiB keeps ~95 % of that copy gain.
const NVME_RUN: usize = 256;

/// `MAX_RUN` of the data runs of a write-back to device `dev`.
fn data_run_max(dev: usize) -> usize {
    if wb_io_blocks(dev) == WB_IO_BLOCKS { MAX_RUN } else { NVME_RUN }
}

fn dws(dev: usize, blk: u64, data: &[u8], cmds: &mut u32) -> bool {
    let mut ok = true;
    let wb = wb_io_blocks(dev);
    for (p, piece) in data.chunks(wb * BLOCK_SIZE).enumerate() {
        let at = blk + (p * wb) as u64;
        *cmds += 1;
        let t0c = sched::monotonic_ns();
        if !crash_pass(dev, (piece.len() / BLOCK_SIZE) as u64) { ok = false; continue; }
        if piece.len() == BLOCK_SIZE {
            ok &= virtio_blk::write_block(dev, at, piece.try_into().unwrap());
        } else if !virtio_blk::write_blocks(dev, at, piece) {
            for (j, b) in piece.chunks_exact(BLOCK_SIZE).enumerate() {
                ok &= virtio_blk::write_block(dev, at + j as u64, b.try_into().unwrap());
            }
        }
        crate::io_charge(dev, crate::IO_WRITE, t0c);
    }
    ok
}

/// A flush-interval write batch (blkmerge lane 2). Writes added between two flushes are unordered
/// anyway on a volatile-cache device, so on a queued device they go out together in one
/// `blkdev::Batch` (one park, the queue kept full). `finish` returns only when every write
/// completed, so the flush that follows covers all of them. On a device that does not queue (or has
/// no volatile cache) every `add` is today's serial `dws`. `crash_pass` is evaluated per piece at
/// add time in program order: once it trips, that piece and all later ones are dropped (exactly the
/// writes the serial code would not have issued). Never put a flush, FUA or PREFLUSH write, or the
/// commit block/footer, in a WB: `finish` first.
struct WB<'a> {
    dev: usize,
    q: bool,
    b: Option<drivers::blkdev::Batch<'a>>,
    pieces: Vec<(u64, &'a [u8])>,
    ok: bool,
    cmds: u32,
    t0: u64,
}

impl<'a> WB<'a> {
    fn new(dev: usize) -> Self {
        let q = batch_on() && match drivers::blkdev::Batch::new(dev) {
            Some(x) => { let q = x.is_queued(); let _ = x.finish(); q }
            None => false,
        };
        WB { dev, q, b: None, pieces: Vec::new(), ok: true, cmds: 0, t0: 0 }
    }
    /// Queue `data` (whole blocks) at `blk`, in the same `wb_io_blocks` pieces `dws` uses.
    fn add(&mut self, blk: u64, data: &'a [u8]) {
        if !self.ok { return; }
        if !self.q {
            let mut c = 0;
            self.ok &= dws(self.dev, blk, data, &mut c);
            self.cmds += c;
            return;
        }
        let wb = wb_io_blocks(self.dev);
        for (p, piece) in data.chunks(wb * BLOCK_SIZE).enumerate() {
            let at = blk + (p * wb) as u64;
            // The list of pieces cannot grow: write what is queued and use its room again (nothing here is ordered
            // before the flush that follows). No room at all: this piece alone.
            if self.pieces.len() == self.pieces.capacity()
                && (mm::failinj::fail(mm::failinj::F2FS_WB) || self.pieces.try_reserve(1).is_err()) {
                self.finish();
                if self.pieces.capacity() == 0 {
                    let mut c = 0;
                    self.ok &= dws(self.dev, at, piece, &mut c);
                    self.cmds += c;
                    continue;
                }
            }
            if self.b.is_none() {
                self.t0 = sched::monotonic_ns();
                self.b = drivers::blkdev::Batch::new(self.dev);
                if self.b.is_none() { self.ok = false; return; }
            }
            self.cmds += 1;
            if !crash_pass(self.dev, (piece.len() / BLOCK_SIZE) as u64) { self.ok = false; continue; }
            if !self.b.as_mut().unwrap().write(at, piece) { self.ok = false; }
            self.pieces.push((at, piece));
        }
    }
    /// Submit and wait for everything queued; false if any write failed (earlier `add` failures
    /// included). A failed batch is retried block by block like `dws` does, so a single bad
    /// block is the only failure left.
    fn finish(&mut self) -> bool {
        if let Some(b) = self.b.take() {
            if b.finish().is_err() {
                let mut ok = true;
                for &(at, piece) in &self.pieces {
                    for (j, blk) in piece.chunks_exact(BLOCK_SIZE).enumerate() {
                        // (an unmount may wait for this: no more tries on a disk that is given up)
                        ok &= !crate::io_err(self.dev) && virtio_blk::write_block(self.dev, at + j as u64, blk.try_into().unwrap());
                    }
                }
                self.ok &= ok;
            }
            crate::io_charge(self.dev, crate::IO_WRITE, self.t0);
            self.pieces.clear();
        }
        self.ok
    }
    /// Final: finish and release the batch (no further `add`).
    fn done(mut self) -> (bool, u32) {
        let ok = self.finish();
        (ok, self.cmds)
    }
}

/// `f2fs.wbatch=0` turns the batching off (same-binary A/B); default on.
fn batch_on() -> bool {
    static S: atomic::AtomicU8 = atomic::AtomicU8::new(0);
    match S.load(atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = drivers::nvidia_probe::cmdline_opt("f2fs.wbatch").map_or(true, |v| v != 0);
            S.store(if on { 1 } else { 2 }, atomic::Ordering::Relaxed);
            on
        }
    }
}

pub(crate) fn dflush(dev: usize) -> bool {
    if crash_dead(dev) { return false; }
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::flush(dev);
    crate::io_charge(dev, crate::vol::IO_FLUSH, t0);
    r
}

// ── Per-mount state ──────────────────────────────────────────────────────────

pub(crate) struct Durable {
    /// The pack's Linux tail may hold older data (a pre-f2fscrc journal or
    /// records, a lane-f2fscrc V1 footer gap): zeroed by its first commit.
    pub tail_dirty: [bool; 2],
    /// Main-area blocks allocated since the last checkpoint snapshot (free
    /// in the durable checkpoint): written in place before the commit.
    pub fresh_pending: BTreeMap<u32, SegMap>,
    /// The same, up to the snapshot of the checkpoint in flight.
    pub fresh_inflight: BTreeMap<u32, SegMap>,
    /// Node ids freed since the last snapshot (NAT entry cleared).
    pub nid_pending: BTreeSet<u32>,
    /// Ids freed before the snapshot of the checkpoint in flight.
    pub nid_inflight: Vec<u32>,
    /// Ids whose free is durable: handed out first.
    pub nid_pool: Vec<u32>,
    /// The prepared checkpoint not yet settled (0 = none) and where it goes.
    pub inflight_ver: u64,
    pub inflight_pack: u8,
    pub inflight_rf_start: u32,
    /// The newest checkpoint known to be on the medium.
    pub durable_ver: u64,
    pub durable_pack: u8,
    /// Roll-forward area of the durable pack (pack-relative blocks): the
    /// next record goes at `rf_next`; `rf_end == 0`: no room (fsync then
    /// checkpoints).
    pub rf_next: u32,
    pub rf_end: u32,
    /// A commit block was sent and its outcome is unknown (the write or the
    /// flush after it failed): the device may hold the next era in the other
    /// pack, so no record may go to this era's pack. Every fsync then takes a
    /// full checkpoint until a later commit succeeds (`settle`).
    /// Hook for the Linux node chain (`lx_open` must be false while set).
    pub commit_unknown: bool,
    /// First block of the roll-forward area (for the 75% background trigger).
    pub rf_start: u32,
    pub rf_seq: u32,
    /// Namespace changes since the checkpoint numbered `.0` started:
    /// `.1` = the only change is the file's creation (dentry mark).
    pub ns: BTreeMap<u32, (u64, bool)>,
    /// CRC of each inode's last record in the current roll-forward era.
    pub rf_last: BTreeMap<u32, u32>,
    /// Fresh data addresses already covered by a CRC entry this era (lane f2fs1fl).
    pub rf_bound: BTreeSet<u32>,
    /// The first node of the last record (ino, nid, addr, image): the body of a seal record.
    /// The set of unsealed data blocks (U) lives in `cache.unsealed`.
    pub rf_tail: Option<(u32, u32, u32, Box<[u8; BLOCK_SIZE]>)>,
    /// Free unprotected whole segments a journal could extend into (capped
    /// at CPJ_EXT_MAX), as of the last settled checkpoint (a throttle bound).
    pub ext_free: u32,
    /// Index arrays of the emergency checkpoint, preallocated at mount so it
    /// never allocates (capacity `2 * cache.cap`; never grown).
    pub emerg_a: Vec<u32>,
    pub emerg_b: Vec<u32>,
    // ── Linux warm-node fsync chain (lane f2fsnlog1, knob `f2fs.lxchain`) ──
    // The `lx_*` fields are read and written only under `CpSeq::lock` or the
    // mount-time lock, and changed only in `settle` (committed branch),
    // `fsync_rf` and the two closers (`cp_finish`, `cp_emergency_in` after
    // `settle`). Nothing else may touch them (invariant M1).
    /// Log heads of the checkpoint in flight, and whether it is an umount CP.
    pub inflight_logs: crate::LinuxLogs,
    pub inflight_umount: bool,
    /// Blocks allocated or reserved since the mount.
    pub allocs: u64,
    /// The value of `allocs` up to which Linux has room to recover the fsyncs after the last checkpoint: it counts their new blocks
    /// against the checkpoint's `user_block_count` (its own fsync asks `f2fs_space_for_roll_forward`). The same for the one in flight.
    pub lx_limit: u64,
    pub inflight_limit: u64,
    /// The durable checkpoint's six heads (`[(MAX,0);6]` until a commit).
    pub lx_heads: crate::LinuxLogs,
    /// The chain segment S (warm node head of the durable CP); u32::MAX: none.
    pub lx_seg: u32,
    /// cp_ver | head-commit CRC << 32: the stamp every chain footer carries.
    pub lx_stamp: u64,
    /// Next free block of S.
    pub lx_next: u32,
    /// The era is open: chained fsyncs allowed.
    pub lx_open: bool,
    /// A flush already separates the era's data from its first chain block.
    pub lx_flushed: bool,
    /// Inos whose node was freed this era (pending) / before the snapshot of
    /// the checkpoint in flight (M4).
    pub lx_freed_pending: BTreeSet<u32>,
    pub lx_freed_inflight: Vec<u32>,
    /// This mount writes its checkpoints in Linux's own form.
    pub lx: Option<lxcp::LxCp>,
    /// `lxcp`: the free blocks that data and nodes can take besides those in empty segments (`lxcp::count_room`).
    pub room: [u32; 2],
}

impl Durable {
    /// The cache's name for the block at `at`: a table block is known by its copy 0 only.
    fn home(&self, at: u64) -> u64 { self.lx.as_ref().map_or(at, |x| x.home(at)) }

    pub(crate) fn new(ver: u64, pack: u8) -> Self {
        Durable {
            tail_dirty: [true; 2],
            fresh_pending: BTreeMap::new(), fresh_inflight: BTreeMap::new(), nid_pending: BTreeSet::new(), nid_inflight: Vec::new(),
            nid_pool: Vec::new(), inflight_ver: 0, inflight_pack: 0, inflight_rf_start: 0,
            durable_ver: ver, durable_pack: pack, rf_next: 0, rf_end: 0, commit_unknown: false, rf_start: 0, rf_seq: 0,
            ns: BTreeMap::new(), rf_last: BTreeMap::new(), rf_bound: BTreeSet::new(), rf_tail: None,
            ext_free: 0, emerg_a: Vec::new(), emerg_b: Vec::new(),
            inflight_logs: [(u32::MAX, 0); 6], inflight_umount: false, allocs: 0, lx_limit: 0, inflight_limit: 0, lx_heads: [(u32::MAX, 0); 6], lx_seg: u32::MAX,
            lx_stamp: 0, lx_next: 0, lx_open: false, lx_flushed: false,
            lx_freed_pending: BTreeSet::new(), lx_freed_inflight: Vec::new(), lx: None, room: [u32::MAX; 2],
        }
    }
}

/// Committed checkpoint versions, per mount slot (set the moment the commit
/// block is on the medium, before the lock is taken again).
static COMMITTED: [atomic::AtomicU64; MAX_MOUNTS] = [const { atomic::AtomicU64::new(0) }; MAX_MOUNTS];
pub(crate) static RF_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
pub(crate) static RF_FALLBACK: atomic::AtomicU32 = atomic::AtomicU32::new(0);

fn committed_slot(port: u32) -> Option<&'static atomic::AtomicU64> {
    CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port).map(|i| &COMMITTED[i])
}

/// Per mount slot: `(ver as u32) << 32 | head-commit-block CRC` of the newest
/// commit sent (stored before `COMMITTED`, so `settle` can stamp the chain).
static COMMITTED_LX: [atomic::AtomicU64; MAX_MOUNTS] = [const { atomic::AtomicU64::new(0) }; MAX_MOUNTS];

fn committed_lx_set(port: u32, ver: u64, cp_buf: &[u8; BLOCK_SIZE], big: bool) {
    if !lx_enabled() { return; }
    if let Some(i) = CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port) {
        let crc = crate::lxchain::head_crc(cp_buf, big) as u64;
        COMMITTED_LX[i].store(((ver as u32 as u64) << 32) | crc, atomic::Ordering::SeqCst);
    }
}
fn committed_lx_get(port: u32) -> u64 {
    CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port)
        .map_or(0, |i| COMMITTED_LX[i].load(atomic::Ordering::SeqCst))
}

/// Per mount slot: the checkpoint whose commit block was sent with an unknown outcome (0: none), and the last block of its pack.
/// Stored before `CpSeq::wb_inflight` goes, so that a synchronous checkpoint which has the lock before `cp_finish` knows it too.
static UNKNOWN: [(atomic::AtomicU64, atomic::AtomicU64); MAX_MOUNTS] = [const { (atomic::AtomicU64::new(0), atomic::AtomicU64::new(0)) }; MAX_MOUNTS];
/// The same for a checkpoint that failed and had a seal for the last fsync record (0: none), and whether that seal is on the disk.
static SEAL: [(atomic::AtomicU64, atomic::AtomicBool); MAX_MOUNTS] = [const { (atomic::AtomicU64::new(0), atomic::AtomicBool::new(false)) }; MAX_MOUNTS];

/// `cp_write` ended: from here on `settle` knows everything about it.
pub(crate) fn note_outcome(port: u32, job: &CpJob, io: &CpIo) {
    if io.ok { return; }
    if let Some(i) = CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port) {
        if job.lx.as_ref().is_some_and(|p| p.has_seal()) {
            SEAL[i].1.store(io.sealed, atomic::Ordering::SeqCst);
            SEAL[i].0.store(job.ver, atomic::Ordering::SeqCst);
        }
        if !io.commit_sent { return; }
        UNKNOWN[i].1.store(job.lx.as_ref().map_or(0, |p| job.cp_blkno + p.total() - 1), atomic::Ordering::SeqCst);
        UNKNOWN[i].0.store(job.ver, atomic::Ordering::SeqCst);
    }
}

pub(crate) fn committed_init(slot: usize, ver: u64) {
    COMMITTED[slot].store(ver, atomic::Ordering::SeqCst);
    UNKNOWN[slot].0.store(0, atomic::Ordering::SeqCst);
    SEAL[slot].0.store(0, atomic::Ordering::SeqCst);
}

fn pack_blocks(ms: &MountState) -> u32 { (ms.sb.seg_cnt_ckpt / 2) * ms.sb.blocks_per_seg }
/// The part of a pack this kernel writes (journal, roll-forward records).
fn pack_room(ms: &MountState) -> u32 { pack_blocks(ms) - ms.sb.cp_payload - LINUX_TAIL }
/// Where this kernel's journal and records start (minus one): the commit block
/// is followed by the `cp_payload` blocks Linux keeps the SIT version bitmap in
/// (and its orphan blocks after them), so records begin past those.
fn pack_base(ms: &MountState, pack: u8) -> u64 { (ms.sb.cp_blkaddr + pack as u32 * pack_blocks(ms) + ms.sb.cp_payload) as u64 }

/// A block was allocated (log_alloc).
pub(crate) fn note_alloc(ms: &mut MountState, seg: u32, b: u32) {
    if b >= 512 { return; }
    let e = ms.dur.fresh_pending.entry(seg).or_insert([0; 8]);
    e[b as usize / 64] |= 1u64 << (b % 64);
    ms.dur.allocs += 1;
}

/// `sit_valid` without a cache load: None when the SIT block is not cached.
fn sit_valid_nl(ms: &MountState, blk: u64) -> Option<bool> {
    let Some((seg, b)) = blkaddr_to_seg(ms, blk as u32) else { return Some(true) };
    if seg >= ms.sb.seg_cnt_main { return Some(true); }
    let (blkno, off) = sit_entry_loc(ms, seg);
    let i = ms.cache.find(blkno)?;
    Some(ms.cache.data(i)[off + SIT_VMAP_OFF + b as usize / 8] & sit_vbit(b as usize) != 0)
}

/// Does the SIT (as cached now) mark main-area block `blk` valid?
fn sit_valid(ms: &mut MountState, blk: u64) -> bool {
    let Some((seg, b)) = blkaddr_to_seg(ms, blk as u32) else { return true };
    if seg >= ms.sb.seg_cnt_main { return true; }
    let (blkno, off) = sit_entry_loc(ms, seg);
    let sit = ms.cache.read(ms.dev, blkno);
    sit[off + SIT_VMAP_OFF + b as usize / 8] & sit_vbit(b as usize) != 0
}

/// `blk` was bound by the last roll-forward record and no newer record is durable (U): a
/// checkpoint journals it (its home is written after the commit) instead of writing it in place.
fn is_unsealed(ms: &MountState, blk: u64) -> bool {
    !ms.cache.unsealed.is_empty() && ms.cache.unsealed.contains(&(blk as u32))
}

fn is_fresh_inflight(ms: &MountState, blk: u64) -> bool {
    let Some((seg, b)) = blkaddr_to_seg(ms, blk as u32) else { return false };
    ms.dur.fresh_inflight.get(&seg).map_or(false, |m| m[b as usize / 64] & (1u64 << (b % 64)) != 0)
}

/// Node block `img` (of the inode itself when `is_inode`) holds data block addresses (not an
/// indirect or xattr node, not an inline inode).
fn node_has_addrs(img: &[u8; BLOCK_SIZE], is_inode: bool) -> bool {
    if is_inode { return img[INO_INLINE] & (F2FS_INLINE_DATA | F2FS_INLINE_DENTRY) == 0; }
    let ofs = r32(img, NODE_FOOTER + 8) >> 3;
    match ofs {
        0 => false,
        1 | 2 => true,
        NODE_OFS_IND1 | NODE_OFS_IND2 | NODE_OFS_DIND | NODE_OFS_XATTR => false,
        _ if ofs > NODE_OFS_DIND => ofs < NODE_OFS_XATTR && (ofs - NODE_OFS_DIND - 1) % (LX_N + 1) != 0,
        _ => true,
    }
}

fn is_fresh(ms: &MountState, blk: u64) -> bool {
    let Some((seg, b)) = blkaddr_to_seg(ms, blk as u32) else { return false };
    ms.dur.fresh_pending.get(&seg).map_or(false, |m| m[b as usize / 64] & (1u64 << (b % 64)) != 0)
}

/// A crash after a write in place of data block `blk` leaves that write, or a part of it, and nothing else: no fsync record lists
/// the block (only blocks allocated since the last checkpoint are listed), and no journal has an image of it.
pub(crate) fn is_settled(ms: &MountState, blk: u64) -> bool {
    !is_fresh(ms, blk) && !is_fresh_inflight(ms, blk) && !is_unsealed(ms, blk) && !ms.cache.jh.has(blk)
}

/// Namespace change of `ino` (`created`: its creation).
pub(crate) fn ns_note(ms: &mut MountState, ino: u32, created: bool) {
    if ino == 0 { return; }
    let n = next_cp_seq(ms.port);
    let e = ms.dur.ns.entry(ino).or_insert((n, created));
    if !(created && e.1) { e.1 = false; }
    e.0 = e.0.max(n);
}

// ── Node ids ─────────────────────────────────────────────────────────────────

/// Clear `nid`'s NAT entry (the node is gone) and queue the id for reuse.
pub(crate) fn node_freed(ms: &mut MountState, nid: u32) {
    if nid == 0 || nid <= ms.sb.root_ino { return; }
    crate::fsimpl::forget_map(ms.port, nid);
    if lx_enabled() {
        // M4: remember whose node this was (footer ino) before the NAT entry goes.
        let a = nat_lookup(ms, nid);
        if a != 0 {
            let ino = footer_ino(ms.cache.read(ms.dev, a as u64));
            if ino != 0 && !ms.cache.poisoned() { ms.dur.lx_freed_pending.insert(ino); }
        }
    }
    nat_clear(ms, nid);
    if !ms.cache.poisoned() { ms.dur.nid_pending.insert(nid); }
}

fn nat_clear(ms: &mut MountState, nid: u32) {
    let nat_blk = ms.sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32);
    let off = (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE;
    {
        let cur = ms.cache.read(ms.dev, nat_blk as u64);
        if r32(cur, off + 1) == 0 && r32(cur, off + 5) == 0 { return; }
        // lx: an inode's NAT entry names itself as owner.
        if nid >= 3 && r32(cur, off + 1) == nid && r32(cur, off + 5) != 0 {
            ms.cp.valid_inodes = ms.cp.valid_inodes.saturating_sub(1);
        }
    }
    let blk = ms.cache.get_mut(ms.dev, nat_blk as u64);
    w32(blk, off + 1, 0);
    w32(blk, off + 5, 0);
}

/// `f2fs.nid_max=N` (tests; volumes mounted under /mnt only): the NAT is
/// treated as N entries long.
fn nid_cap() -> u64 {
    static CAP: atomic::AtomicU64 = atomic::AtomicU64::new(0);
    let c = CAP.load(atomic::Ordering::Relaxed);
    if c != 0 { return c; }
    let v = drivers::nvidia_probe::cmdline_opt("f2fs.nid_max").filter(|&v| v > 0).unwrap_or(u64::MAX);
    CAP.store(v, atomic::Ordering::Relaxed);
    v
}

/// `f2fs.nidscan=0`: the pre-lane-f2fsnid allocator (trust the checkpoint
/// cursor), so the regress test can show the corruption it prevents.
pub(crate) fn nid_scan() -> bool {
    drivers::nvidia_probe::cmdline_opt("f2fs.nidscan") != Some(0)
}

/// The next node id: a recycled one, else the next never-used one, else
/// (NAT exhausted) one found free by scanning the NAT. None: ENOSPC.
pub(crate) fn take_nid(ms: &mut MountState) -> Option<u32> {
    while let Some(n) = ms.dur.nid_pool.pop() {
        if !ms.dur.nid_pending.contains(&n) && nat_lookup(ms, n) == 0 { return Some(n); }
    }
    // Linux: total_node_count = (segment_count_nat / 2) * blocks_per_seg *
    // NAT_ENTRY_PER_BLOCK (the second half is the mirror). One-copy-SIT
    // volumes predate the Linux layout and keep their whole range.
    let nat_copies = if ms.sb.seg_cnt_sit >= 2 { 2 } else { 1 };
    let max = (ms.sb.seg_cnt_nat as u64 / nat_copies * ms.sb.blocks_per_seg as u64 * NAT_ENTRY_PER_BLK as u64)
        .min(u32::MAX as u64).min(if ms.mount_prefix.starts_with("/mnt/") { nid_cap() } else { u64::MAX });
    // The checkpoint cursor is only a hint (Linux scans the NAT too): a stale
    // one (NAT blocks written in place after the checkpoint, a block-copied
    // volume) must never hand out a nid whose NAT entry is live (lane
    // f2fsnid: ~30 live inodes were overwritten that way).
    let mut nid = ms.cp.next_free_nid;
    while nid_scan() && (nid as u64) < max && nat_lookup(ms, nid) != 0 {
        if ms.cache.poisoned() { return None; }
        nid += 1;
    }
    if (nid as u64) < max {
        ms.cp.next_free_nid = nid + 1;
        return Some(nid);
    }
    // Every id was handed out once: look for ones freed by a durable
    // checkpoint (NAT entry 0, not freed since the last snapshot).
    if !ms.cache.poisoned() {
        let first = ms.sb.root_ino + 1;
        let inflight: BTreeSet<u32> = ms.dur.nid_inflight.iter().copied().collect();
        let mut found = Vec::new();
        let mut n = first;
        while n < ms.cp.next_free_nid && found.len() < 256 {
            if nat_lookup(ms, n) == 0 && !ms.dur.nid_pending.contains(&n) && !inflight.contains(&n) {
                found.push(n);
            }
            if ms.cache.poisoned() { return None; }
            n += 1;
        }
        if let Some(&n) = found.first() {
            ms.dur.nid_pool.extend(found.into_iter().skip(1).rev());
            return Some(n);
        }
    }
    // Ids freed since the last checkpoint become usable once one commits:
    // doom the request like a space shortage (`with_mount` checkpoints and
    // runs it again).
    if !ms.cache.poisoned() && (!ms.dur.nid_pending.is_empty() || !ms.dur.nid_inflight.is_empty()) {
        if ms.cache.probe == PROBE_ON && !ms.cache.cp.mine() {
            ms.space_short = true;
            ms.cache.doom();
            return None;
        }
    }
    static REPORTED: atomic::AtomicBool = atomic::AtomicBool::new(false);
    if !ms.cache.poisoned() && !REPORTED.swap(true, atomic::Ordering::Relaxed) {
        dbg_str("[F2FS] out of node ids (every NAT entry is in use): ENOSPC\n");
    }
    None
}

// ── Checkpoint transaction ───────────────────────────────────────────────────

pub(crate) struct CpJob {
    pub dev: usize,
    pub ver: u64,
    /// Written in place before the commit (block order, adjacent merged).
    pub direct: Vec<(u64, Vec<u8>)>,
    pub direct_reg: Vec<u8>,
    /// Journaled blocks: home addresses (ascending) and their images.
    pub jhome: Vec<u32>,
    pub jimg: Vec<u8>,
    /// Journal placement: pack base (the commit block's address), spare
    /// blocks in the pack, extension segments (first block each).
    pub pack_base: u64,
    pub pack_cap: u32,
    pub ext: Vec<u64>,
    pub cp_blkno: u64,
    pub cp_buf: [u8; BLOCK_SIZE],
    /// `SbInfo::big_cp`: the private fields travel in the footer (`commit_pack`).
    pub big: bool,
    pub payload: u32,
    pub umount: bool,
    /// Zero the six summary blocks of the Linux tail with this commit (the
    /// footer copy of the commit block is written every time).
    pub zero_tail: bool,
    /// The whole Linux tail (LINUX_TAIL blocks), when more than the footer is written: the six summary
    /// blocks (SSA copies of the current logs, every commit) or zeros; the footer is filled in by `cp_write`.
    pub tail: Option<Vec<u8>>,
    /// Room for the journal index blocks, reserved with the snapshot; `cp_write` fills it.
    pub ixs: Vec<u8>,
    pub reg_blocks: [u32; REGS],
    /// Blocks were written in place before this commit, whose first flush covers them (`EvictFlag`).
    pub evicted: bool,
    /// The checkpoint tried before this one may be on the disk, in the same pack (`DurState::commit_unknown`).
    pub clear: bool,
    /// In Linux's own form (`lxcp`): the pack. Everything else is in `direct` then, each block where it goes.
    pub lx: Option<lxcp::Pack>,
}

/// The committed branch of `settle`: open (or keep closed) the Linux chain era
/// that starts with checkpoint `v` (invariants I2, I10, B).
fn lx_open_era(ms: &mut MountState, v: u64) {
    ms.dur.lx_heads = ms.dur.inflight_logs;
    ms.dur.lx_limit = ms.dur.inflight_limit;
    ms.dur.lx_next = 0;
    ms.dur.lx_flushed = false;
    ms.dur.lx_freed_inflight.clear();
    ms.dur.lx_open = false;
    ms.dur.lx_seg = u32::MAX;
    if !lx_enabled() || ms.dur.inflight_umount { return; }
    let tag = committed_lx_get(ms.port);
    if (tag >> 32) as u32 != v as u32 { return; }
    let (seg, off) = ms.dur.inflight_logs[4];
    if seg >= ms.sb.seg_cnt_main || off != 0 || ms.sb.seg_cnt_sit < 2 { return; }
    let (blkno, o) = sit_entry_loc(ms, seg);
    if r16(ms.cache.read(ms.dev, blkno), o) & SIT_VBLOCKS_MASK != 0 { return; }
    if ms.cache.poisoned() { return; }
    ms.dur.lx_seg = seg;
    ms.dur.lx_stamp = v | (tag << 32);
    ms.dur.lx_open = true;
}

/// Resolve the checkpoint prepared last: committed (its frees, fresh
/// blocks and ids are durable; its pack is the durable one and its spare
/// blocks the roll-forward area) or failed (everything goes back to
/// pending, so the next checkpoint commits it). Idempotent.
pub(crate) fn settle(ms: &mut MountState) {
    let v = ms.dur.inflight_ver;
    if v == 0 { return; }
    ms.dur.inflight_ver = 0;
    let committed = committed_slot(ms.port).map_or(false, |c| c.load(atomic::Ordering::SeqCst) >= v);
    if committed {
        trim::freed(ms);
        let ids = core::mem::take(&mut ms.dur.nid_inflight);
        ms.dur.nid_pool.extend(ids);
        ms.dur.durable_ver = v;
        ms.dur.durable_pack = ms.dur.inflight_pack;
        let st = ms.dur.inflight_rf_start;
        ms.dur.rf_next = st;
        ms.dur.rf_start = st;
        if let Some(x) = ms.dur.lx.as_mut() { x.committed(ms.dev); }
        ms.dur.rf_end = if st == 0 { 0 } else if ms.dur.lx.is_some() { lxcp::records_end(ms) } else { pack_room(ms) };
        ms.dur.rf_seq = 0;
        ms.dur.rf_last.clear();
        // A new era: the old records are dead, and the checkpoint wrote every unsealed block
        // (journaled, so their homes landed only after the commit).
        ms.dur.rf_bound.clear();
        ms.dur.rf_tail = None;
        ms.cache.unsealed.clear();
        ms.cache.jh.committed();
        ms.cache.eseal.armed = false;
        ms.cache.eseal.used = false;
        ms.cache.eseal.at = 0;
        ms.dur.commit_unknown = false;
        // (cp_total is counted once, where the checkpoint starts: here it
        // counted every unlocked checkpoint twice, lane f2fsckpt3.)
        lx_open_era(ms, v);
        let done = cp_seq(ms.port).map_or(0, |s| s.done.load(atomic::Ordering::SeqCst));
        ms.dur.ns.retain(|_, e| e.0 > done);
        ms.dur.ext_free = count_ext_free(ms);
    } else {
        // What it had to write is still owed (a caller may look before `cp_finish` says so).
        ms.dirty_writes = ms.dirty_writes.max(1);
        if let Some(i) = CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == ms.port) {
            if SEAL[i].0.load(atomic::Ordering::SeqCst) == v { lxcp::sealed(ms, SEAL[i].1.load(atomic::Ordering::SeqCst)); }
            if UNKNOWN[i].0.load(atomic::Ordering::SeqCst) == v {
                ms.dur.commit_unknown = true;
                lxcp::unknown(ms, UNKNOWN[i].1.load(atomic::Ordering::SeqCst));
            }
        }
        ms.cache.jh.failed(ms.dur.commit_unknown);
        if ms.dur.commit_unknown {
            // The commit may be on the medium although we were told it failed:
            // pack B can hold era N+1 while pack A is the one we know. A record
            // appended to A would be lost behind B at the next mount.
            ms.dur.rf_end = 0;
            ms.cache.eseal.armed = false;
        }
        prot_committed(ms, false);
        let ids = core::mem::take(&mut ms.dur.nid_inflight);
        ms.dur.nid_pending.extend(ids);
        let fr = core::mem::take(&mut ms.dur.lx_freed_inflight);
        ms.dur.lx_freed_pending.extend(fr);
        // The old era's S stays reserved (`lx_heads`/`lx_seg` unchanged): the
        // old checkpoint may still be the durable one.
        if ms.dur.commit_unknown { ms.dur.lx_open = false; }
        // The fresh blocks of the failed snapshot are still fresh.
        let f = core::mem::take(&mut ms.dur.fresh_inflight);
        for (seg, m) in f {
            let e = ms.dur.fresh_pending.entry(seg).or_insert([0; 8]);
            for w in 0..8 { e[w] |= m[w]; }
        }
    }
    ms.dur.fresh_inflight.clear();
}

/// Free unprotected whole segments (a journal's extension candidates), up to
/// CPJ_EXT_MAX. The scan stops at the cap, so it is short unless the volume is
/// nearly full.
pub(crate) fn count_ext_free(ms: &mut MountState) -> u32 {
    if ms.dur.lx.is_some() { return lxcp::count_room(ms); }
    let mut cnt = 0u32;
    let mut seg = ms.sb.seg_cnt_main;
    while (cnt as usize) < CPJ_EXT_MAX && seg > 0 {
        seg -= 1;
        if seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno || prot_any(ms, seg) || crate::lx_reserved(ms, seg) { continue; }
        let (blkno, off) = sit_entry_loc(ms, seg);
        if r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK == 0 { cnt += 1; }
    }
    cnt
}

/// Whole free segments for a journal that does not fit in its pack: no
/// valid block, nothing protected, not a log's segment.
fn pick_ext(ms: &mut MountState, out: &mut [u32; CPJ_EXT_MAX], n: usize) -> bool {
    let mut cnt = 0;
    let mut seg = ms.sb.seg_cnt_main;
    while cnt < n && seg > 0 {
        seg -= 1;
        if seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno || prot_any(ms, seg) { continue; }
        if ms.cp.logs.iter().any(|l| l.0 == seg) || crate::lx_reserved(ms, seg) { continue; }
        let (blkno, off) = sit_entry_loc(ms, seg);
        let vb = r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK;
        if vb == 0 { out[cnt] = seg; cnt += 1; }
    }
    cnt == n
}

/// Upper bound of the blocks a checkpoint journal can hold: the pack's spare
/// blocks plus half the (stale-high) free whole segments, 512 blocks each.
pub(crate) fn journal_room(ms: &MountState) -> usize {
    if ms.dur.lx.is_some() { return lxcp::room(ms); }
    (pack_room(ms) as usize).saturating_sub(1) + 512 * (ms.dur.ext_free as usize / 2)
}

/// `f2fs.cpfail` (test only): this snapshot fails.
fn cpfail_hit(ms: &MountState) -> bool {
    CPFAIL_DEV.load(atomic::Ordering::Relaxed) == ms.dev
        && (CPFAIL_MODE.load(atomic::Ordering::Relaxed) >= 2 || CPFAIL_N.fetch_add(1, atomic::Ordering::Relaxed) % 3 == 2)
}

/// Phase 1 (lock held): snapshot every dirty slot (and, `with_wb`, every
/// slot in write-back) into a job and mark them clean-but-pinned. Err if
/// memory or journal space ran out (nothing changed then).
pub(crate) fn cp_prepare(ms: &mut MountState, umount: bool, with_wb: bool) -> Result<CpJob, ()> {
    let mut laps = Laps::start();
    if crate::io_err(ms.dev) { return Err(()); }
    settle(ms);
    crate::resv_settle(ms);
    if lxcp::ready(ms, with_wb)? { return lxcp::prepare(ms, umount, with_wb, laps); }
    laps.lap(Part::Rest);
    crate::lx_cp_prep(ms);
    if cpfail_hit(ms) { return Err(()); }
    laps.lap(Part::Scan);
    let c = &ms.cache;
    let mut idx: Vec<usize> = Vec::new();
    idx.try_reserve_exact(c.npinned).map_err(|_| ())?;
    idx.extend((0..c.meta.len()).filter(|&i| c.meta[i].dirty || (with_wb && c.meta[i].wb)));
    idx.sort_unstable_by_key(|&i| c.meta[i].blk_no);
    let main = ms.sb.main_blkaddr as u64;
    let cp_lo = ms.sb.cp_blkaddr as u64;
    let cp_hi = cp_lo + 2 * pack_blocks(ms) as u64;
    // Classify.
    let mut direct_idx: Vec<usize> = Vec::new();
    let mut jidx: Vec<usize> = Vec::new();
    let mut dead: Vec<usize> = Vec::new();
    direct_idx.try_reserve_exact(idx.len()).map_err(|_| ())?;
    jidx.try_reserve_exact(idx.len()).map_err(|_| ())?;
    dead.try_reserve_exact(idx.len()).map_err(|_| ())?;
    for &i in &idx {
        let m = ms.cache.meta[i];
        if m.blk_no >= cp_lo && m.blk_no < cp_hi { continue; } // never cached; never written here
        // A main-area block the new checkpoint marks free (freed since it
        // was dirtied): its contents mean nothing. Not written at all: it
        // may still be valid in the durable checkpoint, and a journaled
        // copy would be replayed over its next owner after a crash.
        if m.blk_no >= main && !sit_valid(ms, m.blk_no) { dead.push(i); continue; }
        if m.blk_no >= main && (m.udata || is_fresh(ms, m.blk_no)) && !is_unsealed(ms, m.blk_no) { direct_idx.push(i); } else { jidx.push(i); }
    }
    if rf_audit_on() {
        for &i in &direct_idx { if is_unsealed(ms, ms.cache.meta[i].blk_no) { rf_audit_hit("cp_write direct", ms.cache.meta[i].blk_no); } }
    }
    let j = jidx.len();
    let h = (j + JIX_PER_BLK - 1) / JIX_PER_BLK;
    let total = (h + j) as u32;
    let pack_cap = pack_room(ms) - 1;
    let ext_n = if total > pack_cap { ((total - pack_cap) as usize + 511) / 512 } else { 0 };
    if ext_n > CPJ_EXT_MAX { return Err(()); }
    laps.lap(Part::List);
    let mut ext_arr = [0u32; CPJ_EXT_MAX];
    if ext_n > 0 && !pick_ext(ms, &mut ext_arr, ext_n) { return Err(()); }
    let ext_segs = &ext_arr[..ext_n];
    let logs = crate::linux_logs(ms, ext_segs);
    // Buffers (all allocations before any slot changes; none is left for `cp_write`).
    let pack = 1 - ms.dur.durable_pack;
    let sums = crate::lx_tail_ok(ms, &logs);
    // One of the SIT blocks read above failed: which blocks are dead and which segments are free is not known. Nothing
    // has changed yet.
    if crate::io_err(ms.dev) { return Err(()); }
    laps.lap(Part::Scan);
    let mut tail: Option<Vec<u8>> = None;
    if sums || ms.dur.tail_dirty[pack as usize] {
        let mut t: Vec<u8> = Vec::new();
        if mm::failinj::fail(mm::failinj::F2FS_TAIL) { return Err(()); }
        t.try_reserve_exact(LINUX_TAIL as usize * BLOCK_SIZE).map_err(|_| ())?;
        t.resize(LINUX_TAIL as usize * BLOCK_SIZE, 0);
        tail = Some(t);
    }
    let mut ixs: Vec<u8> = Vec::new();
    if h > 0 && mm::failinj::fail(mm::failinj::F2FS_TAIL) { return Err(()); }
    ixs.try_reserve_exact(h * BLOCK_SIZE).map_err(|_| ())?;
    let mut jimg: Vec<u8> = Vec::new();
    jimg.try_reserve_exact(j * BLOCK_SIZE).map_err(|_| ())?;
    let mut jhome: Vec<u32> = Vec::new();
    jhome.try_reserve_exact(j).map_err(|_| ())?;
    let mut bounds: Vec<(usize, usize)> = Vec::new();
    let mut k = 0;
    while k < direct_idx.len() {
        let mut n = 1;
        while k + n < direct_idx.len() && n < data_run_max(ms.dev)
            && ms.cache.meta[direct_idx[k + n]].blk_no == ms.cache.meta[direct_idx[k]].blk_no + n as u64 { n += 1; }
        bounds.try_reserve(1).map_err(|_| ())?;
        bounds.push((k, n));
        k += n;
    }
    let mut direct: Vec<(u64, Vec<u8>)> = Vec::new();
    direct.try_reserve_exact(bounds.len()).map_err(|_| ())?;
    let mut direct_reg: Vec<u8> = Vec::new();
    direct_reg.try_reserve_exact(bounds.len()).map_err(|_| ())?;
    for &(k, n) in &bounds {
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve_exact(n * BLOCK_SIZE).map_err(|_| ())?;
        direct.push((ms.cache.meta[direct_idx[k]].blk_no, v));
    }
    laps.lap(Part::Alloc);
    // Copy and pin.
    for &i in &dead { ms.cache.set_flags(i, false, false); }
    let mut reg_blocks = [0u32; REGS];
    for (r, &(k, n)) in bounds.iter().enumerate() {
        for q in 0..n {
            let i = direct_idx[k + q];
            let reg = block_region(ms, ms.cache.meta[i].blk_no, ms.cache.data(i));
            reg_blocks[reg] += 1;
            if q == 0 { direct_reg.push(reg as u8); }
            direct[r].1.extend_from_slice(ms.cache.data(i));
            ms.cache.set_flags(i, false, true);
        }
    }
    for &i in &jidx {
        let reg = block_region(ms, ms.cache.meta[i].blk_no, ms.cache.data(i));
        reg_blocks[reg] += 1;
        jhome.push(ms.cache.meta[i].blk_no as u32);
        jimg.extend_from_slice(ms.cache.data(i));
        ms.cache.set_flags(i, false, true);
    }
    laps.lap(Part::Copy);
    // Commit block.
    let (cp_blkno, mut cp_buf) = build_cp_block(ms, umount, pack, &logs);
    w32(&mut cp_buf, CPJ_MAGIC_OFF, CPJ_MAGIC);
    w32(&mut cp_buf, CPJ_INCOMPAT_OFF, if rf_enabled() { CPJ_INCOMPAT_RF } else { 0 });
    put_orphans(ms, &mut cp_buf);
    w32(&mut cp_buf, CPJ_BLOCKS_OFF, total);
    w32(&mut cp_buf, CPJ_COUNT_OFF, j as u32);
    w32(&mut cp_buf, CPJ_NEXT_OFF, ext_segs.len() as u32);
    for (q, &s) in ext_segs.iter().enumerate() { w32(&mut cp_buf, CPJ_EXT_OFF + 4 * q, s); }
    let rf_start = if ext_n == 0 && 1 + total < pack_room(ms) { 1 + total } else { 0 };
    // The snapshot: frees, fresh blocks and ids up to now belong to it.
    prot_snapshot(ms);
    for &s in ext_segs {
        let e = ms.prot_pending.entry(s).or_insert([0; 8]);
        *e = [u64::MAX; 8];
    }
    ms.dur.fresh_inflight = core::mem::take(&mut ms.dur.fresh_pending);
    let pend = core::mem::take(&mut ms.dur.nid_pending);
    for n in pend {
        if nat_lookup(ms, n) == 0 { ms.dur.nid_inflight.push(n); }
    }
    ms.dur.inflight_ver = ms.cp.ver;
    ms.dur.inflight_pack = pack;
    ms.dur.inflight_rf_start = rf_start;
    ms.dur.inflight_logs = logs;
    ms.dur.inflight_umount = umount;
    ms.cache.jh.prepared(&jhome, main as u32);
    let fr = core::mem::take(&mut ms.dur.lx_freed_pending);
    ms.dur.lx_freed_inflight.extend(fr);
    let ext = ext_segs.iter().map(|&s| ms.sb.main_blkaddr as u64 + s as u64 * ms.sb.blocks_per_seg as u64).collect();
    let zero_tail = core::mem::replace(&mut ms.dur.tail_dirty[pack as usize], false);
    if let Some(t) = tail.as_mut().filter(|_| sums) {
        for (slot, d) in t.chunks_exact_mut(BLOCK_SIZE).take(LINUX_TAIL as usize - 1).enumerate() {
            crate::lx_tail_block(ms, &logs, umount, slot, d);
        }
    }
    laps.done(reg_blocks.iter().sum());
    Ok(CpJob {
        dev: ms.dev, ver: ms.cp.ver, direct, direct_reg, jhome, jimg,
        pack_base: pack_base(ms, pack), pack_cap, ext, cp_blkno, cp_buf, big: ms.sb.big_cp(), payload: ms.sb.cp_payload, umount, reg_blocks, zero_tail, tail, ixs,
        evicted: ms.cache.evicted.take(), clear: ms.dur.commit_unknown, lx: None,
    })
}

/// Journal logical block `k` (index blocks first, then images) -> device block.
fn jaddr(job: &CpJob, k: u32) -> u64 { jaddr_raw(job.pack_base, job.pack_cap, &job.ext, k) }

fn jaddr_raw(pack_base: u64, pack_cap: u32, ext: &[u64], k: u32) -> u64 {
    if k < pack_cap { pack_base + 1 + k as u64 } else {
        let e = (k - pack_cap) as u64;
        ext[(e / 512) as usize] + e % 512
    }
}

/// Add `data` to a write batch as journal blocks from logical `k0`, split at area ends.
fn jwrite_wb<'a>(job: &CpJob, wb: &mut WB<'a>, k0: u32, data: &'a [u8]) {
    let mut k = k0;
    let mut off = 0usize;
    let n = (data.len() / BLOCK_SIZE) as u32;
    while k < k0 + n {
        let room = if k < job.pack_cap { job.pack_cap - k } else { 512 - (k - job.pack_cap) % 512 };
        let take = room.min(k0 + n - k);
        let bytes = take as usize * BLOCK_SIZE;
        wb.add(jaddr(job, k), &data[off..off + bytes]);
        off += bytes;
        k += take;
    }
}

pub(crate) struct CpIo { pub ok: bool, pub home_ok: bool, pub commit_sent: bool, pub sealed: bool, pub reg_ns: [u64; REGS], pub reg_cmds: [u32; REGS], pub flush_ns: u64 }

/// Take back the checkpoint with the commit block at `at`, which may be on the disk although its commit failed. The next one writes
/// over its journal, and a power cut in between would leave a commit block without one: a volume that can only be read. The checkpoint
/// before it has everything that was promised, as nothing went home and no record was written since.
fn clear_tried(dev: usize, at: u64) -> bool {
    static ZERO: [u8; BLOCK_SIZE] = [0; BLOCK_SIZE];
    dw(dev, at, &ZERO) && dflush(dev)
}

/// Phase 2 (no filesystem lock needed): direct blocks and the journal, flush,
/// the commit block, flush, then the journaled blocks home.
pub(crate) fn cp_write(job: &mut CpJob, port: u32) -> CpIo {
    if let Some(p) = &job.lx { return lxcp::write(job, p, port); }
    let dev = job.dev;
    let mut io = CpIo { ok: true, home_ok: true, commit_sent: false, sealed: false, reg_ns: [0; REGS], reg_cmds: [0; REGS], flush_ns: 0 };
    if job.clear && !clear_tried(dev, job.cp_blkno) { io.ok = false; io.home_ok = false; return io; }
    // S1 (one write batch, no flush inside): data runs, journal index + images, tail and footer.
    // Unordered among themselves today (the flush below covers them all), so they go out together.
    let j = job.jhome.len();
    let t = sched::monotonic_ns();
    let mut crc = 0u32;
    // Journal index blocks, built up front (a batch borrows its buffers until `done`), in the room `cp_prepare` reserved.
    let mut ixs = core::mem::take(&mut job.ixs);
    if j > 0 {
        let mut ix = [0u8; BLOCK_SIZE];
        for chunk in job.jhome.chunks(JIX_PER_BLK) {
            ix.fill(0);
            w32(&mut ix, 0, JIX_MAGIC);
            w32(&mut ix, 4, chunk.len() as u32);
            w64(&mut ix, 8, job.ver);
            for (q, &a) in chunk.iter().enumerate() { w32(&mut ix, JIX_HDR + 4 * q, a); }
            crc = crc32_upd(crc, &ix);
            ixs.extend_from_slice(&ix);
        }
        crc = crc32_upd(crc, &job.jimg);
    }
    w32(&mut job.cp_buf, CPJ_CRC_OFF, crc);
    cp_seal(&mut job.cp_buf);
    // A big_cp volume writes its tail inside `commit_pack`.
    let tail_at = job.pack_base + 1 + job.pack_cap as u64;
    if let Some(t) = job.tail.as_mut() { t[(LINUX_TAIL as usize - 1) * BLOCK_SIZE..].copy_from_slice(&job.cp_buf); }
    let pre_t;
    {
        let mut wb = WB::new(dev);
        let t_data = sched::monotonic_ns();
        let mut data_blocks = 0u64;
        for (start, data) in job.direct.iter() { wb.add(*start, data); data_blocks += (data.len() / BLOCK_SIZE) as u64; }
        let data_cmds = wb.cmds;
        if j > 0 {
            jwrite_wb(job, &mut wb, 0, &ixs);
            jwrite_wb(job, &mut wb, (ixs.len() / BLOCK_SIZE) as u32, &job.jimg);
        }
        let cp_cmds = wb.cmds - data_cmds;
        if !job.big {
            match &job.tail { Some(t) => wb.add(tail_at, t), None => wb.add(tail_at + LINUX_TAIL as u64 - 1, &job.cp_buf) }
        }
        let tail_cmds = wb.cmds - data_cmds - cp_cmds;
        let (ok, _) = wb.done();
        io.ok &= ok;
        pre_t = job.big || ok;
        // Stats: commands per region; the batch's time split by blocks (data) vs the rest.
        let el = sched::monotonic_ns().saturating_sub(t_data);
        let total_blocks = (data_blocks + ((ixs.len() + job.jimg.len()) / BLOCK_SIZE) as u64).max(1);
        let mut left = data_cmds;
        for (r, (_, data)) in job.direct.iter().enumerate() {
            let reg = job.direct_reg.get(r).map_or(REG_DATA, |&g| g as usize);
            let share = if data_blocks == 0 { 0 } else { (data.len() / BLOCK_SIZE) as u64 };
            io.reg_ns[reg] += el * share / total_blocks;
            let c = if left > 0 { 1 } else { 0 };
            left -= c;
            io.reg_cmds[reg] += c;
        }
        io.reg_cmds[REG_DATA] += left;
        io.reg_cmds[REG_CP] += cp_cmds + tail_cmds;
        io.reg_ns[REG_CP] += el * (total_blocks - data_blocks) / total_blocks;
    }
    let _ = t;
    let tf = sched::monotonic_ns();
    io.ok &= dflush(dev);
    io.flush_ns += sched::monotonic_ns().saturating_sub(tf);
    if !io.ok { io.home_ok = false; return io; }
    let t = sched::monotonic_ns();
    io.reg_cmds[REG_CP] += 1;
    io.commit_sent = true;
    // Linux's view of the pack, in the same flush as the commit block. Only a
    // big_cp volume reads it back, so elsewhere a failed write does not fail the commit.
    let (big, cp_blkno, payload) = (job.big, job.cp_blkno, job.payload);
    let tail = job.tail.as_mut();
    let (c_ok, t_ok) = commit_pack(dev, big, cp_blkno, payload, &job.cp_buf, pre_t, &mut io.reg_cmds[REG_CP],
                                   |cp, cmds| write_tail(dev, tail_at, cp, tail, cmds));
    io.ok &= c_ok;
    io.home_ok &= t_ok;
    let tf = sched::monotonic_ns();
    io.reg_ns[REG_CP] += tf.saturating_sub(t);
    io.ok &= dflush(dev);
    if cpunk_hit(dev) { io.ok = false; }
    io.flush_ns += sched::monotonic_ns().saturating_sub(tf);
    if !io.ok { io.home_ok = false; return io; }
    committed_lx_set(port, job.ver, &job.cp_buf, job.big);
    if let Some(c) = committed_slot(port) { c.fetch_max(job.ver, atomic::Ordering::SeqCst); }
    // Home writes, adjacent homes merged (the images are in home order). One batch: nothing
    // between them is ordered, and a flush follows only on umount.
    {
        let mut wb = WB::new(dev);
        let t = sched::monotonic_ns();
        let mut q = 0;
        let mut runs = 0u32;
        while q < j {
            let mut n = 1;
            while q + n < j && n < MAX_RUN && job.jhome[q + n] == job.jhome[q] + n as u32 { n += 1; }
            wb.add(job.jhome[q] as u64, &job.jimg[q * BLOCK_SIZE..(q + n) * BLOCK_SIZE]);
            runs += 1;
            q += n;
        }
        let (ok, cmds) = wb.done();
        io.home_ok &= ok;
        let reg = block_region_addr(0);
        io.reg_cmds[reg] += cmds;
        io.reg_ns[reg] += sched::monotonic_ns().saturating_sub(t);
        let _ = runs;
    }
    if job.umount {
        let tf = sched::monotonic_ns();
        io.home_ok &= dflush(dev);
        io.flush_ns += sched::monotonic_ns().saturating_sub(tf);
    }
    io
}

/// Stats region of a home write (NAT/SIT/node+dentry), without the cache.
fn block_region_addr(_blk: u64) -> usize { REG_NODE }

/// Phase 3 (lock held): unpin the job's slots (dirty again if not on the
/// medium) and settle.
pub(crate) fn cp_finish(ms: &mut MountState, job: &CpJob, io: &CpIo) {
    for (start, data) in &job.direct {
        for q in 0..(data.len() / BLOCK_SIZE) as u64 {
            if let Some(i) = ms.cache.find(ms.dur.home(start + q)) {
                if ms.cache.meta[i].wb {
                    let d = ms.cache.meta[i].dirty || !io.ok;
                    ms.cache.set_flags(i, d, false);
                }
            }
        }
    }
    for &h in &job.jhome {
        if let Some(i) = ms.cache.find(h as u64) {
            if ms.cache.meta[i].wb {
                let d = ms.cache.meta[i].dirty || !io.ok || !io.home_ok;
                ms.cache.set_flags(i, d, false);
            }
        }
    }
    // The zeros of a failed commit may not be on the medium: write them again next time.
    if !io.ok && job.zero_tail { ms.dur.tail_dirty = [true; 2]; }
    if !io.ok { ms.dirty_writes = ms.dirty_writes.max(1); }
    if !io.ok && job.evicted { ms.cache.evicted.note(); }
    // (nothing is left to settle if a synchronous checkpoint came in between)
    settle(ms);
    if !io.ok || !io.home_ok { ms.dur.lx_open = false; }
}

// ── Mount: journal replay ────────────────────────────────────────────────────

/// Why something a mount needs is not there.
pub(crate) enum JErr {
    /// It was read and is wrong (torn or foreign): the other pack's may do.
    Bad,
    /// The disk did not give it: it may be fine, and newer than everything else on the volume.
    Io,
    /// It says nothing about the volume: the mount must be refused, or it would drop what was not read.
    NoMem,
}

/// Read the journal of the pack whose commit block is `cpb` (at `base`) and
/// check its CRC. Ok((homes, images, rf_start)).
pub(crate) fn read_journal(dev: usize, sb: &SbInfo, base: u64, cpb: &[u8; BLOCK_SIZE])
    -> Result<(Vec<u32>, Vec<u8>, u32), JErr>
{
    let pack_blks = (sb.seg_cnt_ckpt / 2) * sb.blocks_per_seg;
    if !cp_block_has_journal(cpb) { return Ok((Vec::new(), Vec::new(), 1)); }
    let total = r32(cpb, CPJ_BLOCKS_OFF);
    let j = r32(cpb, CPJ_COUNT_OFF) as usize;
    let next = r32(cpb, CPJ_NEXT_OFF) as usize;
    if next > CPJ_EXT_MAX || j > total as usize { return Err(JErr::Bad); }
    let ext: Vec<u64> = (0..next).map(|q| sb.main_blkaddr as u64
        + r32(cpb, CPJ_EXT_OFF + 4 * q) as u64 * sb.blocks_per_seg as u64).collect();
    let job_like = CpJob {
        dev, ver: 0, direct: Vec::new(), direct_reg: Vec::new(), jhome: Vec::new(), jimg: Vec::new(),
        pack_base: base + sb.cp_payload as u64, pack_cap: pack_blks - sb.cp_payload - 1 - cp_tail(cpb), ext, cp_blkno: 0, cp_buf: [0; BLOCK_SIZE], big: false, payload: 0,
        umount: false, reg_blocks: [0; REGS], zero_tail: false, tail: None, ixs: Vec::new(), evicted: false, clear: false, lx: None,
    };
    if total > job_like.pack_cap + 512 * next as u32 { return Err(JErr::Bad); }
    let h = (j + JIX_PER_BLK - 1) / JIX_PER_BLK;
    if h + j != total as usize { return Err(JErr::Bad); }
    let mut crc = 0u32;
    let mut homes: Vec<u32> = Vec::new();
    let mut imgs: Vec<u8> = Vec::new();
    if imgs.try_reserve_exact(j * BLOCK_SIZE).is_err() || homes.try_reserve_exact(h * JIX_PER_BLK).is_err() { return Err(JErr::NoMem); }
    let mut buf = [0u8; BLOCK_SIZE];
    for k in 0..total {
        if !crate::mount_read(dev, jaddr(&job_like, k), &mut buf) { return Err(JErr::Io); }
        crc = crc32_upd(crc, &buf);
        if (k as usize) < h {
            if r32(&buf, 0) != JIX_MAGIC { return Err(JErr::Bad); }
            let n = (r32(&buf, 4) as usize).min(JIX_PER_BLK);
            for q in 0..n { homes.push(r32(&buf, JIX_HDR + 4 * q)); }
        } else {
            imgs.extend_from_slice(&buf);
        }
    }
    if crc != r32(cpb, CPJ_CRC_OFF) || homes.len() != j { return Err(JErr::Bad); }
    let rf_start = if next == 0 && 1 + total < pack_blks { 1 + total } else { 0 };
    Ok((homes, imgs, rf_start))
}

/// Put the journal's images home. Read-write: write only the blocks whose
/// home differs, then flush (always). Read-only: install them as dirty cache blocks
/// (never written; reads see the committed state). Err: not every block is on
/// the medium. The journal is then still the only good copy, and the caller
/// must not go on to a checkpoint, which would drop it.
pub(crate) fn replay_journal(ms: &mut MountState, homes: &[u32], imgs: &[u8]) -> Result<usize, ()> {
    let mut rewritten = 0;
    for (q, &h) in homes.iter().enumerate() {
        let img: &[u8; BLOCK_SIZE] = imgs[q * BLOCK_SIZE..(q + 1) * BLOCK_SIZE].try_into().unwrap();
        // A home that cannot be read is not the image: writing it may give the block back.
        if crate::peek_block(ms, h as u64, |cur| cur == &img[..]) == Some(true) { continue; }
        rewritten += 1;
        if ms.read_only {
            ms.cache.write(ms.dev, h as u64, img);
        } else {
            if is_test_volume(ms.dev) && mm::failinj::fail(mm::failinj::F2FS_HOME) || !virtio_blk::write_block(ms.dev, h as u64, img) { return Err(()); }
            if let Some(i) = ms.cache.find(h as u64) { ms.cache.data_mut(i).copy_from_slice(img); }
        }
    }
    // Always, also when every home has its image already: a replay whose flush failed may have written them, and then
    // they are still only in the disk's cache.
    if !homes.is_empty() && !ms.read_only
        && (is_test_volume(ms.dev) && mm::failinj::fail(mm::failinj::F2FS_HOME) || !virtio_blk::flush(ms.dev)) { return Err(()); }
    Ok(rewritten)
}

// ── Roll-forward fsync ───────────────────────────────────────────────────────

/// The block tree of `ino` as the cache has it (`sane::walk` checks every node). None: it cannot be had, and the mount's
/// `no_slot` (no memory) or `run_bad` (an unreadable or damaged node) says so: nothing of the roll-forward may be written.
fn tree(ms: &mut MountState, ino: u32) -> Option<crate::sane::Tree> {
    let max = ms.sb.seg_cnt_main as u64 * ms.sb.blocks_per_seg as u64;
    let r = crate::sane::tree(&mut crate::Cached(ms), ino, max);
    tree_ok(ms, ino, r)
}

fn tree_ok<T>(ms: &mut MountState, ino: u32, r: Result<T, crate::sane::Bad>) -> Option<T> {
    use crate::sane::Bad;
    match r {
        Ok(x) => return Some(x),
        Err(Bad::NoMem) => ms.cache.no_slot = true,
        Err(Bad::Wrong) => crate::bad_node(ms, ino, ino),
        Err(Bad::Io) => {}
    }
    ms.cache.run_bad = true;
    None
}

/// Number of `NEW_ADDR` (fallocate reservation) slots in a tree's data list.
fn count_resv(data: &[(u32, u32, u16)]) -> u64 {
    data.iter().filter(|d| d.0 == crate::NEW_ADDR).count() as u64
}

/// The addresses of a tree, sorted, with `more`.
fn addrs(t: &crate::sane::Tree, more: &[u32]) -> Result<Vec<u32>, crate::sane::Bad> {
    crate::sane::sorted(t.nodes.iter().map(|x| x.1).chain(t.data.iter().map(|x| x.0)).chain(more.iter().copied()))
}

/// A file's tree before (`old`) and after its records: note which blocks it dropped and took, and forget the nodes it dropped.
/// The old addresses.
fn tree_diff(ms: &mut MountState, ino: u32, old: &crate::sane::Tree, pre: &[u32], new: &crate::sane::Tree,
             frees: &mut Vec<u32>, uses: &mut Vec<u32>) -> Option<Vec<u32>> {
    use crate::sane::{minus, sorted};
    let r = (|| {
        let (old_a, new_a) = (addrs(old, pre)?, addrs(new, &[])?);
        minus(&old_a, &new_a, frees)?;
        minus(&new_a, &old_a, uses)?;
        Ok((old_a, sorted(new.nodes.iter().map(|x| x.0))?))
    })();
    let (old_a, ids) = tree_ok(ms, ino, r)?;
    ms.reserved_blocks += count_resv(&new.data);
    crate::resv_release(ms, count_resv(&old.data));
    for &(nid, _) in &old.nodes { if ids.binary_search(&nid).is_err() { nat_clear(ms, nid); } }
    Some(old_a)
}

/// lxchain: report a violated invariant once and close the era (fail closed).
fn lx_viol(ms: &mut MountState, id: &str) {
    static N: atomic::AtomicU32 = atomic::AtomicU32::new(0);
    if N.fetch_add(1, atomic::Ordering::Relaxed) < 8 {
        dbg_str("[F2FS] lxchain invariant "); dbg_str(id); dbg_str(" violated\n");
    }
    ms.dur.lx_open = false;
}

/// lxchain (design-f2fsnodelog-p1 step 8): build the Linux warm-node chain
/// for `node_idx`, the dirty nodes of regular file `ino`. None: the fsync must
/// take a checkpoint. Returns (chain blocks, device block of the first, count).
/// Nothing is changed except on a violation (which closes the era).
fn lx_build_chain(ms: &mut MountState, ino: u32, dentry: bool, ia: u32, pino: u32,
                  node_idx: &[(usize, u32)]) -> Option<(Vec<u8>, u64, u32)> {
    use crate::lxchain::*;
    if !ms.dur.lx_open || (ms.dur.allocs > ms.dur.lx_limit && !lxcp::broken(lxcp::Break::Limit)) { return None; }
    if ms.dur.lx_freed_pending.contains(&ino) || ms.dur.lx_freed_inflight.contains(&ino) { return None; }
    if dentry {
        if !is_fresh(ms, ia as u64) { return None; }
        let pa = nat_lookup(ms, pino);
        if pa == 0 || is_fresh(ms, pa as u64) { return None; }
    }
    let bps = ms.sb.blocks_per_seg;
    let seg = ms.dur.lx_seg;
    if seg >= ms.sb.seg_cnt_main || seg != ms.dur.lx_heads[4].0 || seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno {
        lx_viol(ms, "I6a"); return None;
    }
    let (blkno, off) = sit_entry_loc(ms, seg);
    if r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK != 0 { lx_viol(ms, "I6b"); return None; }
    // (ofs, slot, nid) of every non-indirect node, inode last.
    let mut set: Vec<(u32, usize, u32)> = Vec::new();
    set.try_reserve_exact(node_idx.len()).ok()?;
    for &(i, nid) in node_idx {
        let d = ms.cache.data(i);
        let ofs = r32(d, FT_FLAG) >> 3;
        if footer_nid(d) != nid || footer_ino(d) != ino || (ofs == 0) != (nid == ino) { lx_viol(ms, "I1"); return None; }
        if lx_ofs_indirect(ofs) { continue; }
        set.push((ofs, i, nid));
    }
    let key = |e: &(u32, usize, u32)| if e.0 == 0 { (2u32, 0u32) } else if e.0 == crate::NODE_OFS_XATTR { (1, 0) } else { (0, e.0) };
    set.sort_unstable_by_key(key);
    let n = set.len() as u32;
    if n == 0 { return None; }
    if ms.dur.lx_next + n > bps - 1 { rf_full_note(); return None; }
    let mut chain: Vec<u8> = Vec::new();
    chain.try_reserve_exact(n as usize * BLOCK_SIZE).ok()?;
    let base = ms.sb.main_blkaddr as u64 + seg as u64 * bps as u64;
    for (k, &(ofs, i, nid)) in set.iter().enumerate() {
        let mut buf = [0u8; BLOCK_SIZE];
        buf.copy_from_slice(ms.cache.data(i));
        let is_inode = nid == ino;
        if is_inode { buf[crate::I_EXT_OFF..crate::I_EXT_OFF + 12].fill(0); }
        let next = (base + ms.dur.lx_next as u64 + k as u64 + 1) as u32;
        stamp_copy(&mut buf, ms.dur.lx_stamp, next, footer_flag(ofs, is_inode, dentry));
        if is_inode {
            if let Some(seed) = ms.cache.icsum_is_inode(ms.dev, i) {
                let c = crate::icsum_calc(seed, &buf);
                w32(&mut buf, crate::ICSUM_OFF, c);
            }
        }
        chain.extend_from_slice(&buf);
    }
    Some((chain, base + ms.dur.lx_next as u64, n))
}

/// `f2fs.lxtorn=K` (test only): the K-th chained fsync writes its chain, then
/// stops before the LRF1 record (a torn fsync).
fn lx_torn_hit(dev: usize) -> bool {
    static N: atomic::AtomicU32 = atomic::AtomicU32::new(0);
    let k = drivers::nvidia_probe::cmdline_opt("f2fs.lxtorn").unwrap_or(0) as u32;
    k != 0 && dev == RFDROP_DEV.load(atomic::Ordering::SeqCst) && N.fetch_add(1, atomic::Ordering::Relaxed) + 1 == k
}

/// fsync of regular file `ino` by roll-forward record. None: not possible
/// here (directory, namespace change, no room, I/O error): the caller takes
/// a checkpoint. Call without the filesystem lock, in task context.
pub(crate) fn fsync_rf(port: u32, ino: u32) -> Option<Result<(), ()>> {
    if !rf_enabled() { return None; }
    let s = cp_seq(port)?;
    let _cp = s.lock.lock();
    struct P1 { dev: usize, runs: Vec<(u64, Vec<u8>)>, rec: Vec<u8>, at: u64, era: u64, pos: u32,
                chain: Vec<u8>, chain_at: u64, chain_n: u32, first: bool,
                seal_rec: Vec<u8>, seal_at: u64, nb: Vec<(u32, u32)>, fl_bound: Vec<u32>, flushed_mode: bool,
                tail: Option<(u32, u32, u32, Box<[u8; BLOCK_SIZE]>)>, need: u32, evicted: bool }
    let p1 = {
        let mut g = lock_vol(port)?;
        let ms = &mut *g;
        if ms.read_only { return Some(Ok(())); }
        // R2: after a fail-stop (I/O-error state) no record is written and the fsync fails.
        if io_err(ms.dev) { return Some(Err(())); }
        settle(ms);
        // N1: Phase 1's cache reads may evict, and an eviction may seal at rf_next. Disarm the seal
        // now and account a seal already consumed only after the last such read (p1_settle_used).
        ms.cache.eseal.armed = false;
        if ms.dur.rf_end == 0 { rf_full_note(); return p1_bail(ms); }
        // A block of the durable checkpoint's journal was written in place: no record keeps the journal from undoing that.
        if ms.cache.jh.stale() { return p1_jguard(ms); }
        let done = s.done.load(atomic::Ordering::SeqCst);
        let dentry = match ms.dur.ns.get(&ino) {
            Some(&(seq, created)) if seq > done => { if created { true } else { return p1_bail(ms); } }
            _ => false,
        };
        let ia = nat_lookup(ms, ino);
        if ia == 0 { return p1_bail(ms); }
        let (mode, links, pino) = { let b = ms.cache.read(ms.dev, ia as u64); (inode_mode(b), inode_links(b), r32(b, 84)) };
        if mode & S_IFMT != S_IFREG || links == 0 { return p1_bail(ms); }
        if dentry {
            if links != 1 || pino == 0 { return p1_bail(ms); }
            if let Some(&(seq, _)) = ms.dur.ns.get(&pino) { if seq > done { return p1_bail(ms); } }
            if nat_lookup(ms, pino) == 0 { return p1_bail(ms); }
        }
        // The file's dirty blocks: data tagged with its inode, node blocks
        // whose footer names it (and whose NAT entry points at them).
        let main = ms.sb.main_blkaddr as u64;
        let evict_gen0 = ms.cache.evict_gen;
        // A node that a record needs may have left the cache (also just now).
        if ms.cache.meta_out > done { return p1_bail(ms); }
        let mut data_idx: Vec<usize> = Vec::new();
        let mut node_idx: Vec<(usize, u32)> = Vec::new();
        let mut seg_last = (u32::MAX, false);
        for i in 0..ms.cache.meta.len() {
            let m = ms.cache.meta[i];
            if !m.dirty || m.blk_no < main || m.blk_no == NULL_BLK { continue; }
            // Classify by segment type: only node-log slots carry a footer (a directory
            // block's filename bytes can mimic one); data slots are tagged by owner.
            // No cache load or eviction in this loop (a miss could evict a slot already in
            // data_idx/node_idx): any miss falls back to a full checkpoint.
            let Some(is_node) = crate::blk_in_node_seg(ms, m.blk_no, &mut seg_last) else { return p1_bail(ms) };
            if !is_node {
                if m.udata && m.owner == ino {
                    let Some(v) = sit_valid_nl(ms, m.blk_no) else { return p1_bail(ms) };
                    if v { data_idx.push(i); }
                }
                continue;
            }
            let (nid, own) = { let d = ms.cache.data(i); (footer_nid(d), footer_ino(d)) };
            if own == ino && nid != 0 {
                let Some(na) = crate::nat_lookup_nl(ms, nid) else { return p1_bail(ms) };
                if na as u64 == m.blk_no { node_idx.push((i, nid)); }
            }
        }
        if node_idx.is_empty() && data_idx.is_empty() && !dentry { return p1_clean(ms); }
        if dentry && node_idx.is_empty() { return p1_bail(ms); }
        if node_idx.len() > RF_MAX_NODES { return p1_bail(ms); }
        // lxchain: the chain for the non-indirect nodes; any refusal means a checkpoint.
        let (chain, chain_at, chain_n) = if lx_enabled() && !node_idx.is_empty() {
            match lx_build_chain(ms, ino, dentry, ia, pino, &node_idx) {
                Some(c) => c,
                None => { LX_FALLBACK.fetch_add(1, atomic::Ordering::Relaxed); return p1_bail(ms); }
            }
        } else { (Vec::new(), 0, 0) };
        // A cache load above may have reused a slot a collected index points at.
        if ms.cache.evict_gen != evict_gen0 { return p1_bail(ms); }
        let need = if node_idx.is_empty() { 0 } else { 1 + node_idx.len() as u32 };
        let dcrc = rf_dcrc_enabled();
        // V2: the newly bound data blocks of this record get a CRC32c entry (NB).
        // `flushed_mode`: flush #1 stands in for them (knob off, overflow, content unavailable).
        let mut flushed_mode = !dcrc;
        let mut nb: Vec<(u32, u32)> = Vec::new();
        // FLUSHED mode (overflow): flush #1 covers these, so they still join rf_bound (R6) in Phase 3.
        let mut fl_bound: Vec<u32> = Vec::new();
        if need > 0 && dcrc {
            let main_end = main + ms.sb.seg_cnt_main as u64 * ms.sb.blocks_per_seg as u64;
            let mut set: BTreeSet<u32> = BTreeSet::new();
            for &(i, nid) in &node_idx {
                let img = ms.cache.data(i);
                if !node_has_addrs(img, nid == ino) { continue; }
                let n = if nid == ino { inode_max_direct(img) } else { ADDRS_PER_BLOCK };
                for q in 0..n {
                    let a = if nid == ino { inode_get_blkaddr(img, q) } else { dnode_get_blkaddr(img, q) };
                    if a == 0 || a == NEW_ADDR || (a as u64) < main || (a as u64) >= main_end { continue; }
                    if ms.dur.rf_bound.contains(&a) { continue; }
                    if is_fresh(ms, a as u64) || is_fresh_inflight(ms, a as u64) { set.insert(a); }
                }
            }
            if set.len() > RF_MAX_NODES - node_idx.len() { flushed_mode = true; }
            else {
                for &a in &set {
                    let crc = match ms.cache.find(a as u64) {
                        Some(i) => {
                            let m = ms.cache.meta[i];
                            if m.dirty && !data_idx.contains(&i) {
                                // R5: dirty, not tagged with this inode: it joins the runs.
                                if m.udata { data_idx.push(i); } else { flushed_mode = true; break; }
                            }
                            fscrc::crc32c_sum(ms.cache.data(i))
                        }
                        None => {
                            let mut b = [0u8; BLOCK_SIZE];
                            if !virtio_blk::read_block(ms.dev, a as u64, &mut b) { flushed_mode = true; break; }
                            fscrc::crc32c_sum(&b)
                        }
                    };
                    nb.push((a, crc));
                }
            }
            if flushed_mode {
                nb.clear();
                // Overflow only (not a read failure): every block of the set is either clean or
                // written by this record's runs, and flush #1 makes them durable.
                if set.len() > RF_MAX_NODES - node_idx.len() {
                    for &a in &set {
                        let covered = match ms.cache.find(a as u64) {
                            Some(i) => !ms.cache.meta[i].dirty || data_idx.contains(&i),
                            None => true,
                        };
                        if covered { fl_bound.push(a); }
                    }
                }
            }
        }
        if ms.cache.evict_gen != evict_gen0 || io_err(ms.dev) { p1_settle_used(ms); return if io_err(ms.dev) { Some(Err(())) } else { p1_bail(ms) }; }
        p1_settle_used(ms);
        // This would write them in place.
        if data_idx.iter().any(|&i| ms.cache.jh.has(ms.cache.meta[i].blk_no)) { return p1_jguard(ms); }
        // V3: an in-place write of a block the last record left unsealed needs a seal first.
        let seal = !ms.cache.unsealed.is_empty()
            && data_idx.iter().any(|&i| ms.cache.unsealed.contains(&(ms.cache.meta[i].blk_no as u32)));
        let spare = if dcrc && need > 0 { 2 } else { 0 };
        let seal_blocks = if seal { 2 } else { 0 };
        if seal && ms.dur.rf_tail.is_none() { rf_full_note(); return p1_bail(ms); }
        // U is a fixed array: a record that would not fit falls back to a checkpoint (never a silent drop).
        if !ms.cache.unsealed.has_room(nb.len()) { rf_full_note(); return p1_bail(ms); }
        if ms.dur.rf_next + need + seal_blocks + spare > ms.dur.rf_end && (need > 0 || seal) { rf_full_note(); return p1_bail(ms); }
        let mut seal_rec: Vec<u8> = Vec::new();
        let mut seal_at = 0u64;
        if seal {
            let Some(t) = ms.dur.rf_tail.as_ref() else { return p1_bail(ms) };
            if seal_rec.try_reserve_exact(2 * BLOCK_SIZE).is_err() { return p1_bail(ms); }
            seal_rec.resize(BLOCK_SIZE, 0);
            w32(&mut seal_rec, 0, RF_MAGIC);
            w32(&mut seal_rec, 4, RF_FLAG_SEAL);
            w64(&mut seal_rec, 8, ms.dur.durable_ver);
            w32(&mut seal_rec, 16, ms.dur.rf_seq);
            w32(&mut seal_rec, 20, 1);
            w32(&mut seal_rec, 28, t.0);
            w32(&mut seal_rec, RF_HDR, t.1);
            w32(&mut seal_rec, RF_HDR + 4, t.2);
            seal_rec.extend_from_slice(&t.3[..]);
            let crc = crc32_upd(crc32_upd(0, &seal_rec[..BLOCK_SIZE]), &seal_rec[BLOCK_SIZE..]);
            w32(&mut seal_rec, 24, crc);
            seal_at = pack_base(ms, ms.dur.durable_pack) + ms.dur.rf_next as u64;
        }
        // The record.
        let mut rec: Vec<u8> = Vec::new();
        if rec.try_reserve_exact(need as usize * BLOCK_SIZE).is_err() { return p1_bail(ms); }
        if need > 0 {
            rec.resize(BLOCK_SIZE, 0);
            w32(&mut rec, 0, RF_MAGIC);
            let mut fl = if dentry { RF_FLAG_DENTRY } else { 0 };
            if !nb.is_empty() { fl |= RF_FLAG_DCRC; }
            if flushed_mode { fl |= RF_FLAG_FLUSHED; }
            w32(&mut rec, 4, fl);
            w64(&mut rec, 8, ms.dur.durable_ver);
            w32(&mut rec, 16, ms.dur.rf_seq + if seal { 1 } else { 0 });
            w32(&mut rec, 20, node_idx.len() as u32);
            w32(&mut rec, 28, ino);
            w32(&mut rec, 32, pino);
            w16(&mut rec, RF_DCNT_OFF, nb.len() as u16);
            for (q, &(i, nid)) in node_idx.iter().enumerate() {
                w32(&mut rec, RF_HDR + 8 * q, nid);
                w32(&mut rec, RF_HDR + 8 * q + 4, ms.cache.meta[i].blk_no as u32);
            }
            for (q, &(a, c)) in nb.iter().enumerate() {
                w32(&mut rec, RF_HDR + 8 * (node_idx.len() + q), a);
                w32(&mut rec, RF_HDR + 8 * (node_idx.len() + q) + 4, c);
            }
            for &(i, _) in &node_idx { rec.extend_from_slice(ms.cache.data(i)); }
            let crc = crc32_upd(crc32_upd(0, &rec[..BLOCK_SIZE]), &rec[BLOCK_SIZE..]);
            w32(&mut rec, 24, crc);
            // The same nodes as this file's last record, no new data: on
            // the medium already.
            let body = crc32_upd(0, &rec[RF_HDR..]);
            if data_idx.is_empty() && ms.dur.rf_last.get(&ino) == Some(&body) { return p1_clean(ms); }
            ms.dur.rf_last.insert(ino, body);
        }
        data_idx.sort_unstable_by_key(|&i| ms.cache.meta[i].blk_no);
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut k = 0;
        while k < data_idx.len() {
            let mut n = 1;
            while k + n < data_idx.len() && n < data_run_max(ms.dev)
                && ms.cache.meta[data_idx[k + n]].blk_no == ms.cache.meta[data_idx[k]].blk_no + n as u64 { n += 1; }
            let mut v: Vec<u8> = Vec::new();
            if v.try_reserve_exact(n * BLOCK_SIZE).is_err() { return p1_bail(ms); }
            for q in 0..n { v.extend_from_slice(ms.cache.data(data_idx[k + q])); }
            runs.push((ms.cache.meta[data_idx[k]].blk_no, v));
            k += n;
        }
        for &i in &data_idx { ms.cache.set_flags(i, false, true); }
        let tail = if need > 0 {
            let mut img: Box<[u8; BLOCK_SIZE]> = Box::new([0u8; BLOCK_SIZE]);
            img.copy_from_slice(ms.cache.data(node_idx[0].0));
            Some((ino, node_idx[0].1, ms.cache.meta[node_idx[0].0].blk_no as u32, img))
        } else { None };
        // R1: the blocks this record binds are unsealed from now on (a re-dirtied one must not be
        // written in place or by a checkpoint before a newer record is durable).
        if rf_audit_on() && !seal {
            for &i in &data_idx {
                if ms.cache.unsealed.contains(&(ms.cache.meta[i].blk_no as u32)) { rf_audit_hit("fsync_rf data run", ms.cache.meta[i].blk_no); }
            }
        }
        // R2: a reservation is made; eviction cannot seal until Phase 3 re-arms.
        ms.cache.eseal.armed = false;
        if !nb.is_empty() { for &(a, _) in &nb { ms.cache.unsealed.insert(a); } }
        if seal { ms.dur.rf_seq += 1; ms.dur.rf_next += 2; }
        let pos = ms.dur.rf_next;
        ms.dur.rf_next += need;
        let first = !ms.dur.lx_flushed;
        ms.dur.lx_next += chain_n;
        if rf_high(ms) && !RF_KICK.swap(true, atomic::Ordering::Relaxed) {
            let n = RF_KICKS.fetch_add(1, atomic::Ordering::Relaxed);
            if n == 0 || n.is_power_of_two() {
                dbg_str("[F2FS] roll-forward area 75% used, background checkpoint requested (count ");
                dbg_dec((n + 1) as usize);
                dbg_str(")\n");
            }
        }
        if need > 0 { ms.dur.rf_seq += 1; }
        let at = pack_base(ms, ms.dur.durable_pack) + pos as u64;
        s.wb_inflight.store(true, atomic::Ordering::Release);
        P1 { dev: ms.dev, runs, rec, at, era: ms.dur.durable_ver, pos, chain, chain_at, chain_n, first,
             seal_rec, seal_at, nb, fl_bound, flushed_mode, tail, need, evicted: ms.cache.evicted.take() }
    };
    // Phase 2: [seal, flush], data, [flush #1 if needed], chain, record, flush #2. Every step is
    // gated on `ok`; a failed seal must never be followed by the overwrite it protects.
    let mut ok = true;
    let mut cmds = 0u32;
    let sealed = !p1.seal_rec.is_empty();
    if sealed {
        ok &= dws(p1.dev, p1.seal_at, &p1.seal_rec, &mut cmds);
        if ok { RF_FLUSH.fetch_add(1, atomic::Ordering::Relaxed); ok &= dflush(p1.dev); }
        if ok { RF_SEAL.fetch_add(1, atomic::Ordering::Relaxed); }
    }
    let dropped = ok && !p1.nb.is_empty() && rf_drop_hit(p1.dev);
    // One write batch per flush interval: data runs [+ chain + record when no flush #1 separates
    // them]. Writes between two flushes are unordered anyway; `finish` precedes every flush.
    let mut wb = WB::new(p1.dev);
    if !dropped { for (start, data) in &p1.runs { if ok { wb.add(*start, data); } } }
    let has_chain = !p1.chain.is_empty();
    // M6: the first chain write of an era is preceded by a flush, even with no data runs.
    let f1 = p1.evicted || (has_chain && p1.first) || (!p1.runs.is_empty() && p1.flushed_mode);
    if ok && f1 {
        ok &= wb.finish();
        if ok { RF_FLUSH.fetch_add(1, atomic::Ordering::Relaxed); ok &= dflush(p1.dev); }
    }
    let mut torn = false;
    if ok && wb.ok && has_chain {
        wb.add(p1.chain_at, &p1.chain);
        if lx_torn_hit(p1.dev) {
            wb.finish();
            dflush(p1.dev);
            dbg_str("[F2FS] lxtorn hit\n");
            torn = true;
            ok = false;
        }
    }
    if ok && wb.ok && !p1.rec.is_empty() {
        wb.add(p1.at, &p1.rec);
    }
    let (wok, _) = wb.done();
    ok &= wok;
    if ok && (has_chain || !p1.rec.is_empty() || (!p1.runs.is_empty() && !p1.flushed_mode)) {
        RF_FLUSH.fetch_add(1, atomic::Ordering::Relaxed);
        ok &= dflush(p1.dev);
    }
    if dropped && ok {
        // Test hook: the data runs never reached the medium; nothing more does either.
        dbg_str("[F2FS] rfdrop hit dev ");
        dbg_dec(p1.dev);
        dbg_str(" ino ");
        dbg_dec(ino as usize);
        dbg_str("\n");
        crash_kill(p1.dev);
    }
    s.wb_inflight.store(false, atomic::Ordering::Release);
    // Phase 3.
    if let Some(mut g) = lock_vol(port) {
        let ms = &mut *g;
        for (start, data) in &p1.runs {
            for q in 0..(data.len() / BLOCK_SIZE) as u64 {
                if let Some(i) = ms.cache.find(start + q) {
                    if ms.cache.meta[i].wb {
                        let d = ms.cache.meta[i].dirty || !ok;
                        ms.cache.set_flags(i, d, false);
                    }
                }
            }
        }
        if !ok && p1.evicted { ms.cache.evicted.note(); }
        if !ok && ms.dur.durable_ver == p1.era {
            // A torn record may lie at `pos`: no more records this era.
            ms.dur.rf_end = 0;
            ms.cache.eseal.armed = false;
            let _ = p1.pos;
        }
        if ok && ms.dur.durable_ver == p1.era {
            // R6: this record is durable, so the last one (and everything before it) is proven.
            if p1.need > 0 {
                for &(a, _) in &p1.nb { ms.dur.rf_bound.insert(a); }
                for &a in &p1.fl_bound { ms.dur.rf_bound.insert(a); }
                ms.cache.unsealed.clear();
                ms.cache.eseal.at = 0;
                for &(a, _) in &p1.nb { ms.cache.unsealed.insert(a); }
                ms.dur.rf_tail = p1.tail;
                eseal_arm(ms);
            } else if sealed {
                ms.cache.unsealed.clear();
                ms.cache.eseal.at = 0;
            }
            // A data-only fsync disarmed the seal: re-arm on every durable same-era exit.
            eseal_arm(ms);
            if !p1.nb.is_empty() { RF_DCRC_BLOCKS.fetch_add(p1.nb.len() as u64, atomic::Ordering::Relaxed); }
            if p1.flushed_mode && p1.need > 0 { RF_FLUSHED_MODE.fetch_add(1, atomic::Ordering::Relaxed); }
        }
        if ms.dur.durable_ver == p1.era && ms.cache.eseal_on && !ms.cache.unsealed.is_empty() && !ms.cache.eseal.armed {
            // U without an armed seal: ask the background write-back for a checkpoint (clears U)
            // before eviction needs one (`with_mount` clears cp_wanted, so use the kick).
            RF_KICK.store(true, atomic::Ordering::Relaxed);
        }
        if ms.dur.durable_ver == p1.era && has_chain {
            if ok { ms.dur.lx_flushed = true; } else { ms.dur.lx_open = false; }
        }
    }
    if torn { return Some(Err(())); }
    if ok {
        RF_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
        vfs_server::F2FS_RF_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
        if has_chain {
            LX_CHAINED.fetch_add(1, atomic::Ordering::Relaxed);
            LX_NODES.fetch_add(p1.chain_n as u64, atomic::Ordering::Relaxed);
        }
        Some(Ok(()))
    } else { None }
}

// ── Mount: roll-forward recovery ─────────────────────────────────────────────

/// One record read back at mount.
pub(crate) struct Rec { ino: u32, pino: u32, dentry: bool, nodes: Vec<(u32, u32)>, imgs: Vec<u8>,
             pos: u32, flags: u32, dents: Vec<(u32, u32)> }

/// Check the data entries of the last record `l`: the address of the first block whose content does
/// not match its CRC32c (stale or foreign content: the data never landed). A read error (EIO is not
/// stale content) keeps the record.
fn rec_data_missing(dev: usize, l: &Rec) -> Option<u32> {
    // Without memory for a long run it is read block by block.
    let mut long: Vec<u8> = Vec::new();
    let mut one = [0u8; BLOCK_SIZE];
    let max = if long.try_reserve_exact(l.dents.len().min(64) * BLOCK_SIZE).is_ok() { 64 } else { 1 };
    let mut k = 0;
    while k < l.dents.len() {
        let mut n = 1;
        while k + n < l.dents.len() && n < max && l.dents[k + n].0 == l.dents[k].0 + n as u32 { n += 1; }
        let buf: &mut [u8] = if max > 1 { long.resize(n * BLOCK_SIZE, 0); &mut long } else { &mut one };
        if !virtio_blk::read_blocks(dev, l.dents[k].0 as u64, buf) {
            dbg_str("[F2FS] roll-forward: data block read error, last record kept\n");
            return None;
        }
        for q in 0..n {
            if fscrc::crc32c_sum(&buf[q * BLOCK_SIZE..(q + 1) * BLOCK_SIZE]) != l.dents[k + q].1 { return Some(l.dents[k + q].0); }
        }
        k += n;
    }
    None
}

/// The records behind a checkpoint, the block after the last valid one and the next sequence number.
pub(crate) type Records = (Vec<Rec>, u32, u32);

/// [`read_records`] of the pack `pack` of checkpoint `ver`, whose Linux tail has `tail` blocks, for [`recover`]. Read before the
/// mount changes anything: they are what fsync promised, so a mount that cannot have them must not write.
pub(crate) fn records_of(dev: usize, sb: &SbInfo, pack: u8, ver: u64, rf_start: u32, tail: u32) -> Result<Records, JErr> {
    let blks = (sb.seg_cnt_ckpt / 2) * sb.blocks_per_seg;
    let base = (sb.cp_blkaddr + pack as u32 * blks + sb.cp_payload) as u64;
    read_records(dev, base, rf_start, blks - sb.cp_payload - tail, ver)
}

/// `n` entries of a record header from entry `from` on. None: no memory.
fn pairs(hdr: &[u8], from: usize, n: usize) -> Option<Vec<(u32, u32)>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.extend((from..from + n).map(|q| (r32(hdr, RF_HDR + 8 * q), r32(hdr, RF_HDR + 8 * q + 4))));
    Some(v)
}

/// Records of era `ver` in pack `base` from `start`. `Io`: the disk did not give a block that may hold a record, so where they
/// end is not known.
fn read_records(dev: usize, base: u64, start: u32, end: u32, ver: u64) -> Result<Records, JErr> {
    let mut out = Vec::new();
    let mut pos = start;
    let mut seq = 0u32;
    let mut hdr = [0u8; BLOCK_SIZE];
    while start != 0 && pos + 1 <= end {
        if !crate::mount_read(dev, base + pos as u64, &mut hdr) { return Err(JErr::Io); }
        if r32(&hdr, 0) != RF_MAGIC || r64(&hdr, 8) != ver || r32(&hdr, 16) != seq { break; }
        let n = r32(&hdr, 20) as usize;
        let dcnt = r16(&hdr, RF_DCNT_OFF) as usize;
        if n == 0 || n > RF_MAX_NODES || n + dcnt > RF_MAX_NODES || pos + 1 + n as u32 > end { break; }
        let mut imgs = crate::zeroed::<u8>(n * BLOCK_SIZE).ok_or(JErr::NoMem)?;
        out.try_reserve(1).map_err(|_| JErr::NoMem)?;
        if crate::meta_read_fails(dev) || !virtio_blk::read_blocks(dev, base + pos as u64 + 1, &mut imgs) { return Err(JErr::Io); }
        let want = r32(&hdr, 24);
        let mut h0 = hdr;
        w32(&mut h0, 24, 0);
        if crc32_upd(crc32_upd(0, &h0), &imgs) != want { break; }
        let nodes = pairs(&hdr, 0, n).ok_or(JErr::NoMem)?;
        let flags = r32(&hdr, 4);
        let dents = if flags & RF_FLAG_DCRC != 0 { pairs(&hdr, n, dcnt).ok_or(JErr::NoMem)? } else { Vec::new() };
        out.push(Rec { ino: r32(&hdr, 28), pino: r32(&hdr, 32), dentry: flags & RF_FLAG_DENTRY != 0,
                       nodes, imgs, pos, flags, dents });
        pos += 1 + n as u32;
        seq += 1;
    }
    Ok((out, pos, seq))
}

/// lx: make the segment of main-area block `a` a node (hot node) or data
/// (hot data) segment unless it already is one of that class.
fn lx_type_class(ms: &mut MountState, a: u32, node: bool) {
    if a < ms.sb.main_blkaddr { return; }
    let seg = (a - ms.sb.main_blkaddr) / ms.sb.blocks_per_seg;
    if seg >= ms.sb.seg_cnt_main { return; }
    let (blkno, off) = crate::sit_entry_loc(ms, seg);
    let t = r16(ms.cache.read(ms.dev, blkno), off) >> 10;
    if (3..=5).contains(&t) != node { crate::sit_set_type(ms, seg, if node { 3 } else { 0 }); }
    else { crate::ssa_set_kind(ms, seg, node); }
}

fn sit_set(ms: &mut MountState, a: u32, used: bool) {
    if a < ms.sb.main_blkaddr { return; }
    if let Some((seg, b)) = blkaddr_to_seg(ms, a) {
        if seg >= ms.sb.seg_cnt_main { return; }
        if used { sit_mark_block_used(ms, seg, b); } else { sit_mark_block_free(ms, seg, b); }
    }
}

/// Is the volume's label (UTF-16 in the superblock) exactly the ASCII `name`?
fn label_is(ms: &mut MountState, name: &[u8]) -> bool {
    let b = ms.cache.read(ms.dev, 0);
    (0..=name.len()).all(|i| crate::r16(b, 1024 + 124 + 2 * i) == name.get(i).map_or(0, |&c| c as u16))
}

/// Roll the durable pack's records forward into the cache (called at mount,
/// after the journal replay, before the mount checkpoint). Returns how many
/// records were applied. `records`: what [`records_of`] read.
pub(crate) fn recover(ms: &mut MountState, records: Records, rf_start: u32, tail: u32) -> u32 {
    // Test only (`f2fs.ownerbug=1`, lane f2fsowner): the pre-113ac8964 NAT record (owner = nid), to make damaged images.
    // =2 also gives the first replayed non-inode node a footer owner no inode has (damage ownerfix must refuse).
    // Only on the test's own volume (label `f2fsown-test`, mounted under /mnt): left on a command line it damages nothing.
    let own_bug = match drivers::nvidia_probe::cmdline_opt("f2fs.ownerbug") {
        Some(v @ (1 | 2)) if ms.mount_prefix.starts_with("/mnt/") && label_is(ms, b"f2fsown-test") => {
            dbg_str("[F2FS] ownerbug test armed: this recovery writes DAMAGED NAT owners\n");
            v
        }
        _ => 0,
    };
    let mut own_bug_foot = own_bug == 2;
    let end = pack_blocks(ms) - ms.sb.cp_payload - tail;
    let (mut recs, mut next, mut seq) = records;
    // V1: only the last record can have outrun its data (every earlier record is proven durable by
    // the valid record after it).
    if rf_verify_enabled() {
        if let Some(l) = recs.last() {
            if l.flags & RF_FLAG_DCRC != 0 && l.flags & (RF_FLAG_SEAL | RF_FLAG_FLUSHED) == 0 {
                if let Some(a) = rec_data_missing(ms.dev, l) {
                    dbg_str("[F2FS] roll-forward: last record dropped (data block ");
                    dbg_dec(a as usize);
                    dbg_str(" not on the medium)\n");
                    RF_DROP.fetch_add(1, atomic::Ordering::Relaxed);
                    next = l.pos;
                    seq -= 1;
                    recs.pop();
                }
            }
        }
    }
    // The last record's blocks stay unsealed until a newer record lands (V3), also across the mount.
    ms.cache.unsealed.clear();
    ms.dur.rf_tail = None;
    if let Some(l) = recs.last() {
        if l.flags & (RF_FLAG_SEAL | RF_FLAG_FLUSHED) == 0 && !l.dents.is_empty() {
            for &(a, _) in &l.dents { ms.cache.unsealed.insert(a); }
            let mut img = Box::new([0u8; BLOCK_SIZE]);
            img.copy_from_slice(&l.imgs[..BLOCK_SIZE]);
            ms.dur.rf_tail = Some((l.ino, l.nodes[0].0, l.nodes[0].1, img));
        }
    }
    ms.dur.rf_next = if rf_start == 0 { 0 } else { next };
    ms.dur.rf_end = if rf_start == 0 { 0 } else { end };
    ms.dur.rf_start = rf_start;
    ms.dur.rf_seq = seq;
    ms.cache.eseal.armed = false;
    ms.cache.eseal.used = false;
    eseal_arm(ms);
    if recs.is_empty() { return 0; }
    let by = crate::lxchain::grouped(recs.iter().map(|r| r.ino));
    let Some(by) = by else { ms.cache.no_slot = true; return 0 };
    let mut files = 0;
    // Three phases (lane f2fsrecov). Every record's blocks were allocated
    // after the checkpoint, so the checkpointed SIT still calls them free and
    // the logs' write pointers sit right before them. Restoring a name
    // (`recover_dentry` -> `dir_add_entry`) can allocate a dentry or node
    // block; done while a LATER file's records were not yet in the SIT, the
    // log handed out one of that file's blocks (on a near-full volume, the
    // very next one): two owners, a garbled directory block and lost names.
    // So: (1) put every record's node images and NAT entries in place,
    // (2) apply all SIT frees and then all SIT uses, (3) only then restore
    // names, which may allocate. Frees go before uses so a block one file
    // dropped and another took cannot end up free.
    let mut frees: Vec<u32> = Vec::new();
    let mut uses: Vec<u32> = Vec::new();
    let mut dentries: Vec<(u32, u32)> = Vec::new();
    // (a file whose tree is damaged is left as it is, which only a read-only mount sees: `tree`)
    for g in by.chunk_by(|a, b| a.0 == b.0) {
        files += 1;
        let ino = recs[g[0].0 as usize].ino;
        let Some(old) = tree(ms, ino) else { continue };
        let mut dentry = None;
        let mut foot = None;
        for r in g.iter().map(|&(_, i)| &recs[i as usize]) {
            for (q, &(nid, addr)) in r.nodes.iter().enumerate() {
                let img: &[u8; BLOCK_SIZE] = r.imgs[q * BLOCK_SIZE..(q + 1) * BLOCK_SIZE].try_into().unwrap();
                if addr < ms.sb.main_blkaddr || nid == 0 { continue; }
                if own_bug_foot && nid != r.ino {
                    own_bug_foot = false;
                    foot = Some(addr);
                }
                ms.cache.write(ms.dev, addr as u64, img);
                if own_bug != 0 { crate::nat_update(ms, nid, addr); } else { crate::nat_update_owned(ms, nid, Some(r.ino), addr); }
                if nid >= ms.cp.next_free_nid { ms.cp.next_free_nid = nid + 1; }
            }
            if r.dentry { dentry = Some(r.pino); }
        }
        let Some(new) = tree(ms, ino) else { continue };
        let Some(old_a) = tree_diff(ms, ino, &old, &[], &new, &mut frees, &mut uses) else { continue };
        if let Some(a) = foot { w32(ms.cache.get_mut(ms.dev, a as u64), NODE_FOOTER + 4, 0x00F0_0000); }
        // lx: the summaries and segment types of the replayed blocks. They
        // were set in the cache when the blocks were allocated and lost with
        // it; fsck.f2fs checks every valid block's SSA entry (owner nid,
        // ofs_in_node, version) and each segment's SIT type class.
        for &(nid, a) in &new.nodes {
            if old_a.binary_search(&a).is_ok() { continue; }
            lx_type_class(ms, a, true);
            crate::ssa_set(ms, a, nid, 0, None);
        }
        for &(a, nid, ofs) in &new.data {
            if old_a.binary_search(&a).is_ok() { continue; }
            lx_type_class(ms, a, false);
            crate::ssa_set(ms, a, nid, ofs, None);
        }
        if let Some(p) = dentry { dentries.push((ino, p)); }
    }
    for &a in &frees { sit_set(ms, a, false); }
    for &a in &uses { sit_set(ms, a, true); }
    for &(ino, p) in &dentries { recover_dentry(ms, ino, p); }
    dbg_str("[F2FS] roll-forward: ");
    dbg_dec(recs.len());
    dbg_str(" fsync record(s) of ");
    dbg_dec(files);
    dbg_str(" file(s) recovered (area ");
    dbg_dec(rf_start as usize);
    dbg_str("..");
    dbg_dec(next as usize);
    dbg_str(" of ");
    dbg_dec(end as usize);
    dbg_str(")\n");
    recs.len() as u32
}

/// One node block of a Linux fsync chain (see `linux_chain` in lib.rs).
#[derive(Clone, Copy)]
pub(crate) struct LxChain { pub addr: u32, pub nid: u32, pub ino: u32, pub ofs: u32, pub dent: bool }

/// Roll a Linux fsync chain forward (Linux's recover_data): each chained node
/// block already holds the file's state at its fsync, so it is adopted in
/// place (NAT -> its address) instead of being copied into a fresh node. The
/// SIT/SSA follow from the old and new trees exactly as in `recover`; a new
/// file's name is restored from its DENT-marked inode page. Returns the number
/// of node blocks adopted.
pub(crate) fn recover_linux(ms: &mut MountState, chain: &[LxChain]) -> u32 {
    let by = crate::lxchain::grouped(chain.iter().map(|e| e.ino));
    let Some(by) = by else { ms.cache.no_slot = true; return 0 };
    let mut files = 0;
    let mut frees: Vec<u32> = Vec::new();
    let mut uses: Vec<u32> = Vec::new();
    let mut dentries: Vec<(u32, u32)> = Vec::new();
    for g in by.chunk_by(|a, b| a.0 == b.0) {
        files += 1;
        let ino = chain[g[0].0 as usize].ino;
        let Some(old) = tree(ms, ino) else { continue };
        let mut dentry = None;
        for e in g.iter().map(|&(_, i)| &chain[i as usize]) {
            crate::nat_update_owned(ms, e.nid, Some(e.ino), e.addr);
            if e.nid >= ms.cp.next_free_nid { ms.cp.next_free_nid = e.nid + 1; }
            if e.dent {
                let b = ms.cache.read(ms.dev, e.addr as u64);
                dentry = Some(r32(b, 84));
            }
        }
        // Dnodes below the inode's own i_nid slots hang off indirect nodes
        // Linux never flushed (an fsync writes only the inode and dnodes):
        // build the path to each (Linux's get_dnode_of_data(ALLOC_NODE)).
        let mut pre: Vec<u32> = Vec::new();
        for e in g.iter().map(|&(_, i)| &chain[i as usize]).filter(|e| e.ofs > 2 && e.ofs != crate::NODE_OFS_XATTR) {
            if let Err(why) = lx_attach(ms, ino, e.ofs, e.nid, &mut pre) {
                dbg_str("[F2FS] roll-forward: dnode "); dbg_dec(e.nid as usize);
                dbg_str(" not linked: "); dbg_str(why); dbg_str("\n");
            }
        }
        let Some(new) = tree(ms, ino) else { continue };
        // `pre`: allocated (SIT, SSA, segment type done by the allocator) above.
        let Some(old_a) = tree_diff(ms, ino, &old, &pre, &new, &mut frees, &mut uses) else { continue };
        for &(nid, a) in &new.nodes {
            if old_a.binary_search(&a).is_ok() { continue; }
            lx_type_class(ms, a, true);
            crate::ssa_set(ms, a, nid, 0, None);
        }
        // Linux check_index_in_prev_nodes: a recovered data block the
        // checkpoint had under another slot loses that stale pointer first.
        for &(a, nid, ofs) in &new.data {
            if old_a.binary_search(&a).is_ok() { continue; }
            if crate::drop_prev_owner(ms, a, nid, ofs) {
                dbg_str("[F2FS] roll-forward: block "); dbg_dec(a as usize);
                dbg_str(" taken from its checkpoint owner\n");
            }
        }
        for &(a, nid, ofs) in &new.data {
            if old_a.binary_search(&a).is_ok() { continue; }
            lx_type_class(ms, a, false);
            crate::ssa_set(ms, a, nid, ofs, None);
        }
        if let Some(p) = dentry { dentries.push((ino, p)); }
    }
    for &a in &frees { sit_set(ms, a, false); }
    for &a in &uses { sit_set(ms, a, true); }
    for &(ino, p) in &dentries { recover_dentry(ms, ino, p); }
    dbg_str("[F2FS] Linux roll-forward: ");
    dbg_dec(chain.len());
    dbg_str(" node(s) of ");
    dbg_dec(files);
    dbg_str(" file(s) recovered\n");
    chain.len() as u32
}

/// Link dnode `nid` (node offset `ofs` > 2) into the tree of `ino`: walk from
/// the inode's i_nid slot through the indirect node(s), creating the ones
/// Linux had not flushed (their nids are already in the fsynced inode) and
/// storing the child nid at the last level. Allocated blocks go to `pre`.
fn lx_attach(ms: &mut MountState, ino: u32, ofs: u32, nid: u32, pre: &mut Vec<u32>) -> Result<(), &'static str> {
    let n = LX_N;
    // (i_nid slot, [(offset of the indirect node, child index)])
    let slot: usize;
    let lv: [(u32, usize); 2];
    let depth: usize;
    if ofs >= NODE_OFS_IND1 + 1 && ofs < NODE_OFS_IND2 {
        slot = 2; lv = [(NODE_OFS_IND1, (ofs - NODE_OFS_IND1 - 1) as usize), (0, 0)]; depth = 1;
    } else if ofs > NODE_OFS_IND2 && ofs < NODE_OFS_DIND {
        slot = 3; lv = [(NODE_OFS_IND2, (ofs - NODE_OFS_IND2 - 1) as usize), (0, 0)]; depth = 1;
    } else if ofs > NODE_OFS_DIND {
        let r = ofs - NODE_OFS_DIND - 1;
        let (j, rr) = (r / (n + 1), r % (n + 1));
        if rr == 0 || j >= n { return Err("not a dnode offset"); }
        slot = 4; lv = [(NODE_OFS_DIND, j as usize), (NODE_OFS_DIND + 1 + j * (n + 1), (rr - 1) as usize)]; depth = 2;
    } else { return Err("bad node offset"); }
    let ia = nat_lookup(ms, ino);
    if ia == 0 { return Err("inode gone"); }
    let mut cur = { let b = ms.cache.read(ms.dev, ia as u64); inode_get_nid(b, slot) };
    if cur == 0 {
        cur = take_nid(ms).ok_or("no nid")?;
        let b = ms.cache.get_mut(ms.dev, ia as u64);
        inode_set_nid(b, slot, cur);
    }
    for k in 0..depth {
        let (nofs, idx) = lv[k];
        let mut a = nat_lookup(ms, cur);
        if a == 0 {
            a = crate::alloc_node_block(ms).ok_or("no space")?;
            let mut buf = [0u8; BLOCK_SIZE];
            write_footer(&mut buf, cur, ino, nofs);
            ms.cache.write(ms.dev, a as u64, &buf);
            crate::nat_update_owned(ms, cur, Some(ino), a);
            if cur >= ms.cp.next_free_nid { ms.cp.next_free_nid = cur + 1; }
            crate::ssa_set(ms, a, cur, 0, None);
            pre.push(a);
        }
        let b = read_block_copy(ms, a);
        if !crate::own_node(ms, &b, cur, ino, nofs) { return Err("damaged node"); }
        let child = if k + 1 == depth { nid } else {
            let c = { let b = ms.cache.read(ms.dev, a as u64); dnode_get_blkaddr(b, idx) };
            if c != 0 { c } else { take_nid(ms).ok_or("no nid")? }
        };
        let b = ms.cache.get_mut(ms.dev, a as u64);
        if dnode_get_blkaddr(b, idx) != child { dnode_set_blkaddr(b, idx, child); }
        cur = child;
    }
    Ok(())
}

/// A file created after the checkpoint: put its name back in its parent.
fn recover_dentry(ms: &mut MountState, ino: u32, pino: u32) {
    if let Err(why) = recover_dentry_in(ms, ino, pino) {
        dbg_str("[F2FS] roll-forward: name of ino ");
        dbg_dec(ino as usize);
        dbg_str(" NOT restored: ");
        dbg_str(why);
        dbg_str("\n");
    }
}

fn recover_dentry_in(ms: &mut MountState, ino: u32, pino: u32) -> Result<(), &'static str> {
    let pa = nat_lookup(ms, pino);
    if pa == 0 { return Err("parent gone"); }
    if !{ let b = ms.cache.read(ms.dev, pa as u64); inode_is_dir(b) } { return Err("parent not a dir"); }
    let ia = nat_lookup(ms, ino);
    let ib = read_block_copy(ms, ia);
    let nl = (r32(&ib, INO_NAMELEN) as usize).min(NAME_MAX);
    if nl == 0 { return Err("no name"); }
    let name: Vec<u8> = ib[INO_NAME..INO_NAME + nl].to_vec();
    let cur = dir_lookup(ms, pino, &name);
    if cur == ino { return Ok(()); }
    if cur != 0 {
        // The name pointed at an older file whose removal was not durable.
        let ca = nat_lookup(ms, cur);
        let cb = read_block_copy(ms, ca);
        if inode_is_dir(&cb) { return Err("name taken by a dir"); }
        dir_remove_entry(ms, pino, &name);
        let links = inode_links(&cb);
        if links > 1 {
            let b = ms.cache.get_mut(ms.dev, ca as u64);
            w32(b, INO_LINKS, links - 1);
        } else {
            if !free_inode_data_and_nodes(ms, cur) { return Err("the older file's tree is damaged"); }
            free_block(ms, ca);
            node_freed(ms, cur);
        }
    }
    let dt = match inode_mode(&ib) & S_IFMT { 0o040000 => 4, 0o120000 => 10, 0o020000 => 2, 0o060000 => 6, 0o010000 => 1, 0o140000 => 12, _ => DT_REG };
    if !dir_add_entry(ms, pino, &name, ino, dt) { return Err("dir_add_entry failed"); }
    Ok(())
}

/// The emergency checkpoint (out of memory for the snapshot, or no free
/// segments for a journal that does not fit its pack). Lock held and no other
/// writer. Same journal/commit layout as `cp_prepare`/`cp_write`, but zero-copy:
/// blocks go to the device straight from the cache and the index lists live in
/// arrays preallocated at mount. It NEVER writes a metadata block in place
/// before the commit: if the journal cannot be placed (or a write fails) it
/// writes nothing it cannot take back, keeps every block dirty and returns false.
pub(crate) fn cp_emergency(ms: &mut MountState, umount: bool) -> bool {
    static COUNT: atomic::AtomicU64 = atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, atomic::Ordering::Relaxed);
    if n == 0 || n.is_power_of_two() {
        dbg_str("[F2FS] checkpoint: emergency (zero-copy) commit, count ");
        dbg_dec((n + 1) as usize);
        dbg_str("\n");
    }
    if CPFAIL_DEV.load(atomic::Ordering::Relaxed) == ms.dev && CPFAIL_MODE.load(atomic::Ordering::Relaxed) == 3 {
        ms.dirty_writes = ms.dirty_writes.max(1);
        return false;
    }
    settle(ms);
    let lx = lxcp::ready(ms, true);
    if lx != Ok(false) {
        let ok = lx.is_ok() && lxcp::emergency(ms, umount);
        if !ok { ms.dirty_writes = ms.dirty_writes.max(1); }
        return ok;
    }
    crate::lx_cp_prep(ms);
    let mut a = core::mem::take(&mut ms.dur.emerg_a);
    let mut b = core::mem::take(&mut ms.dur.emerg_b);
    let ok = cp_emergency_in(ms, umount, &mut a, &mut b);
    ms.dur.emerg_a = a;
    ms.dur.emerg_b = b;
    if !ok { ms.dirty_writes = ms.dirty_writes.max(1); }
    ok
}

fn cp_emergency_in(ms: &mut MountState, umount: bool, a: &mut Vec<u32>, b: &mut Vec<u32>) -> bool {
    if crate::io_err(ms.dev) { return false; }
    a.clear();
    b.clear();
    let dev = ms.dev;
    let main = ms.sb.main_blkaddr as u64;
    let cp_lo = ms.sb.cp_blkaddr as u64;
    let cp_hi = cp_lo + 2 * pack_blocks(ms) as u64;
    // Every dirty or in-write-back slot, in block order.
    for i in 0..ms.cache.meta.len() {
        let m = ms.cache.meta[i];
        if !(m.dirty || m.wb) { continue; }
        if a.len() == a.capacity() {
            dbg_str("[F2FS] checkpoint refused: more dirty blocks than the emergency index arrays hold\n");
            return false;
        }
        a.push(i as u32);
    }
    a.sort_unstable_by_key(|&i| ms.cache.meta[i as usize].blk_no);
    // Classify exactly like cp_prepare: direct (kept in `a`, compacted) and
    // journaled (`b`); blocks the checkpoint marks free are dead.
    let mut nd = 0;
    for q in 0..a.len() {
        let i = a[q] as usize;
        let m = ms.cache.meta[i];
        if m.blk_no >= cp_lo && m.blk_no < cp_hi { continue; }
        if m.blk_no >= main && !sit_valid(ms, m.blk_no) { ms.cache.set_flags(i, false, false); continue; }
        if m.blk_no >= main && (m.udata || is_fresh(ms, m.blk_no)) && !is_unsealed(ms, m.blk_no) {
            a[nd] = i as u32;
            nd += 1;
        } else {
            if b.len() == b.capacity() { return false; }
            b.push(i as u32);
        }
    }
    a.truncate(nd);
    let j = b.len();
    let h = (j + JIX_PER_BLK - 1) / JIX_PER_BLK;
    let total = (h + j) as u32;
    let pack_cap = pack_room(ms) - 1;
    let ext_n = if total > pack_cap { ((total - pack_cap) as usize + 511) / 512 } else { 0 };
    let mut ext_arr = [0u32; CPJ_EXT_MAX];
    if ext_n > CPJ_EXT_MAX || (ext_n > 0 && !pick_ext(ms, &mut ext_arr, ext_n)) {
        dbg_str("[F2FS] checkpoint refused: no journal space; volume left at the previous checkpoint\n");
        return false;
    }
    let ext_segs = &ext_arr[..ext_n];
    let logs = crate::linux_logs(ms, ext_segs);
    if crate::io_err(ms.dev) { return false; } // as in `cp_prepare`
    let mut ext = [0u64; CPJ_EXT_MAX];
    for (q, &sg) in ext_segs.iter().enumerate() {
        ext[q] = main + sg as u64 * ms.sb.blocks_per_seg as u64;
    }
    // Commit block and the snapshot bookkeeping, in cp_prepare's order.
    let pack = 1 - ms.dur.durable_pack;
    let (cp_blkno, mut cp_buf) = build_cp_block(ms, umount, pack, &logs);
    // The summaries are written from the cache at the end: read them in now, before any state changes.
    let sums = crate::lx_tail_ok(ms, &logs);
    if sums { let mut b = [0u8; BLOCK_SIZE]; for slot in 0..LINUX_TAIL as usize - 1 { crate::lx_tail_block(ms, &logs, umount, slot, &mut b); } }
    w32(&mut cp_buf, CPJ_MAGIC_OFF, CPJ_MAGIC);
    w32(&mut cp_buf, CPJ_INCOMPAT_OFF, if rf_enabled() { CPJ_INCOMPAT_RF } else { 0 });
    put_orphans(ms, &mut cp_buf);
    w32(&mut cp_buf, CPJ_BLOCKS_OFF, total);
    w32(&mut cp_buf, CPJ_COUNT_OFF, j as u32);
    w32(&mut cp_buf, CPJ_NEXT_OFF, ext_n as u32);
    for (q, &sg) in ext_segs.iter().enumerate() { w32(&mut cp_buf, CPJ_EXT_OFF + 4 * q, sg); }
    let rf_start = if ext_n == 0 && 1 + total < pack_room(ms) { 1 + total } else { 0 };
    prot_snapshot(ms);
    for &sg in ext_segs {
        let e = ms.prot_pending.entry(sg).or_insert([0; 8]);
        *e = [u64::MAX; 8];
    }
    ms.dur.fresh_inflight = core::mem::take(&mut ms.dur.fresh_pending);
    let pend = core::mem::take(&mut ms.dur.nid_pending);
    for n in pend {
        if nat_lookup(ms, n) == 0 { ms.dur.nid_inflight.push(n); }
    }
    let ver = ms.cp.ver;
    ms.dur.inflight_ver = ver;
    ms.dur.inflight_pack = pack;
    ms.dur.inflight_rf_start = rf_start;
    ms.dur.inflight_logs = logs;
    ms.dur.inflight_umount = umount;
    ms.cache.jh.prepared_unknown();
    let fr = core::mem::take(&mut ms.dur.lx_freed_pending);
    ms.dur.lx_freed_inflight.extend(fr);
    let pbase = pack_base(ms, pack);
    if ms.dur.commit_unknown && !clear_tried(dev, cp_blkno) {
        settle(ms);
        ms.dur.lx_open = false;
        return false;
    }
    // Phase 1: direct blocks, then the journal (index blocks, then images).
    let mut ok = true;
    for &i in a.iter() {
        ok &= dw(dev, ms.cache.meta[i as usize].blk_no, ms.cache.data(i as usize));
    }
    let mut crc = 0u32;
    if j > 0 {
        let mut ix = [0u8; BLOCK_SIZE];
        let mut k = 0u32;
        for chunk in b.chunks(JIX_PER_BLK) {
            ix.fill(0);
            w32(&mut ix, 0, JIX_MAGIC);
            w32(&mut ix, 4, chunk.len() as u32);
            w64(&mut ix, 8, ver);
            for (q, &i) in chunk.iter().enumerate() {
                w32(&mut ix, JIX_HDR + 4 * q, ms.cache.meta[i as usize].blk_no as u32);
            }
            crc = crc32_upd(crc, &ix);
            ok &= dw(dev, jaddr_raw(pbase, pack_cap, &ext, k), &ix);
            k += 1;
        }
        for &i in b.iter() {
            let d = ms.cache.data(i as usize);
            crc = crc32_upd(crc, d);
            ok &= dw(dev, jaddr_raw(pbase, pack_cap, &ext, k), d);
            k += 1;
        }
    }
    let zero = ok && core::mem::replace(&mut ms.dur.tail_dirty[pack as usize], false);
    let mut cmds = 0;
    let (big, payload, tail_at) = (ms.sb.big_cp(), ms.sb.cp_payload, pbase + pack_room(ms) as u64);
    w32(&mut cp_buf, CPJ_CRC_OFF, crc);
    cp_seal(&mut cp_buf);
    // (A big_cp volume writes its own tail inside `commit_pack`.)
    let pre_t = ok && (big || write_tail_emerg(ms, tail_at, &cp_buf, zero, sums, &logs, umount, &mut cmds));
    ok &= pre_t; // Linux drops a pack with a stale footer: a tail that did not reach the disk stops the commit
    ok &= dflush(dev);
    if !ok && zero { ms.dur.tail_dirty[pack as usize] = true; }
    let mut sent = false;
    if ok {
        // Phase 2: the commit block.
        sent = true;
        let (c_ok, t_ok) = commit_pack(dev, big, cp_blkno, payload, &cp_buf, pre_t, &mut cmds,
                                       |cp, cmds| write_tail_emerg(ms, tail_at, cp, zero, sums, &logs, umount, cmds));
        ok &= c_ok;
        if !t_ok { ms.dur.tail_dirty[pack as usize] = true; }
        ok &= dflush(dev);
        if cpunk_hit(dev) { ok = false; }
    }
    if ok {
        committed_lx_set(ms.port, ver, &cp_buf, ms.sb.big_cp());
        if let Some(c) = committed_slot(ms.port) { c.fetch_max(ver, atomic::Ordering::SeqCst); }
        // Direct blocks are on the medium: clean. Journaled blocks go home.
        for &i in a.iter() { ms.cache.set_flags(i as usize, false, false); }
        let mut home_ok = true;
        for &i in b.iter() {
            home_ok &= dw(dev, ms.cache.meta[i as usize].blk_no, ms.cache.data(i as usize));
        }
        home_ok &= dflush(dev);
        if home_ok { for &i in b.iter() { ms.cache.set_flags(i as usize, false, false); } }
    }
    // Same rule as `cp_finish`: a commit block sent whose outcome is unknown.
    if sent && !ok { ms.dur.commit_unknown = true; ms.dur.rf_end = 0; ms.cache.eseal.armed = false; }
    settle(ms);
    if !ok { ms.dur.lx_open = false; }
    ok
}
