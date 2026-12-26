//! The read-write mount gate (lane xfsw7a, design xfsrw-wiring.md 2.1 and the addenda of 2026-12-20) and the end of a
//! read-write mount (unmount, shutdown).
//!
//! `rw_gate` only reads. Every rule that fails names itself (`Refusal::rule`) and says why in one line; the caller
//! (the kernel's xfs server) then falls back to what the volume got before: a read-only mount, or EROFS for a caller
//! that asked for read-write. The gate never writes a byte: it takes the read-only `BlockDev` only.
use crate::{BlockDev, LogError, Log};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use xfs_core::ag::{Agf, Agfl, Agi, AGI_UNLINKED_BUCKETS};
use xfs_core::btree::{BtKind, SBlock};
use xfs_core::feature::*;
use xfs_core::sb::{Superblock, NULLFSINO};

/// Why a volume stays read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Short stable name of the rule that failed (the tests name them).
    pub rule: &'static str,
    pub detail: String,
}

impl Refusal {
    pub(crate) fn new(rule: &'static str, detail: impl Into<String>) -> Refusal {
        Refusal { rule, detail: detail.into() }
    }
    /// The kernel log line (no newline).
    pub fn message(&self) -> String {
        format!("[XFS] read-write mount refused, rule {}: {}", self.rule, self.detail)
    }
}

/// Negative-control switch of the host tests (0 in production): bit 0 skips the rmapbt rule.
static GATE_BREAK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub const GATE_BREAK_NO_RMAPBT: u32 = 1;
pub fn set_gate_break(v: u32) {
    GATE_BREAK.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// Every rule name `rw_gate` can fail with (the host tests check that each one has an image).
pub const RULES: &[&str] = &[
    "superblock", "v5", "blocksize", "sectsize", "external-log", "stripe-unit", "dirblklog", "ftype", "finobt", "rmapbt",
    "lazycount", "parent", "ascii-ci", "realtime", "metadir", "needsrepair", "quota", "unknown-ro-compat", "unknown-incompat",
    "unknown-log-incompat", "inode-size", "reflink-shared", "ag-metadata", "unlinked", "log-unreadable", "log-dirty", "lsn-ahead",
];

fn rd<D: BlockDev>(dev: &D, daddr: u64, len: usize) -> Result<alloc::vec::Vec<u8>, Refusal> {
    let mut b = vec![0u8; len];
    dev.read(daddr, &mut b).map_err(|_| Refusal::new("ag-metadata", format!("read error at sector {daddr}")))?;
    Ok(b)
}

/// Volumes that pass the gate only when the caller asks for it. Default: none of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Allow {
    /// Parent pointers (the caller sets `XLog::parent`).
    pub parent: bool,
    /// Shared blocks: the refcount btree may have records. The caller writes files through `reflink::unshare` and calls
    /// `reflink::free_staging` before the first change.
    pub reflink: bool,
}

/// Check the volume on `dev` for a read-write mount. On success the parsed superblock. Reads only.
pub fn rw_gate<D: BlockDev>(dev: &D) -> Result<Superblock, Refusal> {
    gate(dev, false, Allow::default())
}

/// `rw_gate`; it also passes what `allow` names.
pub fn rw_gate_with<D: BlockDev>(dev: &D, allow: Allow) -> Result<Superblock, Refusal> {
    gate(dev, false, allow)
}

/// `rw_gate` for a volume as the replay of its log leaves it (`recover.rs`): the log is dirty, and inodes may wait on the unlinked
/// lists. Everything else holds as for a clean one.
pub(crate) fn rw_gate_recovering<D: BlockDev>(dev: &D, allow: Allow) -> Result<Superblock, Refusal> {
    gate(dev, true, allow)
}

fn gate<D: BlockDev>(dev: &D, recovering: bool, allow: Allow) -> Result<Superblock, Refusal> {
    let mut b = vec![0u8; 4096];
    dev.read(0, &mut b).map_err(|_| Refusal::new("superblock", "read error"))?;
    if b.get(0..4) == Some(b"XFSB") && b[101] & 0xf != 5 {
        return Err(Refusal::new("v5", "not a V5 (CRC) filesystem"));
    }
    // parse without the read gate: each rule below names its own reason
    let sb = Superblock::parse(&b).map_err(|e| Refusal::new("superblock", format!("{e:?}")))?;
    let f2 = sb.features2;
    if sb.inprogress != 0 {
        return Err(Refusal::new("superblock", "mkfs did not finish on this volume"));
    }
    if sb.versionnum & 0xf != 5 {
        return Err(Refusal::new("v5", "not a V5 (CRC) filesystem"));
    }
    if sb.blocksize != 4096 {
        return Err(Refusal::new("blocksize", format!("block size {} is not 4096", sb.blocksize)));
    }
    if sb.sectsize != 512 || !(sb.logsectsize == 0 || sb.logsectsize == 512) {
        return Err(Refusal::new("sectsize", format!("sector size {} / log sector size {} is not 512", sb.sectsize, sb.logsectsize)));
    }
    let inc = sb.features_incompat;
    if inc & INCOMPAT_NEEDSREPAIR != 0 {
        return Err(Refusal::new("needsrepair", "the needs-repair flag is set: run xfs_repair"));
    }
    if inc & (INCOMPAT_METADIR | INCOMPAT_ZONED | INCOMPAT_ZONE_GAPS) != 0 {
        return Err(Refusal::new("metadir", "metadata directory or zoned feature"));
    }
    if inc & !(INCOMPAT_SUPPORTED | INCOMPAT_KNOWN_UNSUPPORTED) != 0 {
        return Err(Refusal::new("unknown-incompat", format!("incompat bits {:#x}", inc & !(INCOMPAT_SUPPORTED | INCOMPAT_KNOWN_UNSUPPORTED))));
    }
    if sb.features_log_incompat & !LOG_INCOMPAT_KNOWN != 0 {
        return Err(Refusal::new("unknown-log-incompat", format!("log incompat bits {:#x}", sb.features_log_incompat & !LOG_INCOMPAT_KNOWN)));
    }
    if sb.features_ro_compat & !RO_COMPAT_KNOWN != 0 {
        return Err(Refusal::new("unknown-ro-compat", format!("ro_compat bits {:#x}", sb.features_ro_compat & !RO_COMPAT_KNOWN)));
    }
    if sb.rblocks != 0 || sb.rextents != 0 || sb.rbmblocks != 0 {
        return Err(Refusal::new("realtime", "a realtime section"));
    }
    if sb.logstart == 0 || sb.logblocks == 0 {
        return Err(Refusal::new("external-log", "the log is not inside the data device"));
    }
    if sb.unit != 0 || sb.width != 0 || sb.logsunit > 1 {
        return Err(Refusal::new("stripe-unit", "a data or log stripe unit"));
    }
    if sb.dirblklog != 0 {
        return Err(Refusal::new("dirblklog", "directory blocks larger than one filesystem block"));
    }
    if inc & INCOMPAT_FTYPE == 0 {
        return Err(Refusal::new("ftype", "directory entries without a file type"));
    }
    if sb.features_ro_compat & RO_COMPAT_FINOBT == 0 {
        return Err(Refusal::new("finobt", "no free-inode btree (the writer allocates inodes through it)"));
    }
    if sb.features_ro_compat & RO_COMPAT_RMAPBT == 0 && GATE_BREAK.load(core::sync::atomic::Ordering::Relaxed) & GATE_BREAK_NO_RMAPBT == 0 {
        return Err(Refusal::new("rmapbt", "no reverse-mapping btree (the writer maintains it)"));
    }
    if f2 & VERSION2_LAZYSBCOUNTBIT == 0 {
        return Err(Refusal::new("lazycount", "the superblock keeps exact counters (no lazy counters)"));
    }
    if (inc & INCOMPAT_PARENT != 0 && !allow.parent) || f2 & VERSION2_PARENTBIT != 0 {
        return Err(Refusal::new("parent", "parent pointers (mkfs.xfs -n parent=0 makes a volume without them)"));
    }
    if sb.versionnum & 0x4000 != 0 {
        return Err(Refusal::new("ascii-ci", "case-insensitive names"));
    }
    let q = |i: u64| i != 0 && i != NULLFSINO;
    if sb.qflags != 0 || sb.versionnum & VERSION_QUOTABIT != 0 || q(sb.uquotino) || q(sb.gquotino) || q(sb.pquotino) {
        return Err(Refusal::new("quota", "quota accounting or quota inodes"));
    }
    if sb.inodesize > 1024 && inc & INCOMPAT_SPINODES == 0 {
        return Err(Refusal::new("inode-size", format!("{}-byte inodes need sparse inode chunks", sb.inodesize)));
    }
    // the rest of the read gate (what Log::new and the reader insist on)
    sb.gate().map_err(|e| Refusal::new("superblock", format!("{e:?}")))?;

    // the whole volume is there (a truncated image or a shrunken partition fails here, not at the first write past the end)
    let last = sb.dblocks.checked_mul(8).and_then(|n| n.checked_sub(8)).ok_or_else(|| Refusal::new("superblock", "volume size"))?;
    dev.read(last, &mut b).map_err(|_| Refusal::new("superblock", format!("the device ends before the volume ({} blocks)", sb.dblocks)))?;

    // every AG: headers verify, roots verify, no inode on an unlinked list, no shared blocks (unless allowed)
    for ag in 0..sb.agcount {
        let base = sb.agb_daddr(ag, 0);
        let agf = Agf::parse(&sb, ag, &rd(dev, base + 1, 512)?).map_err(|e| Refusal::new("ag-metadata", format!("AG {ag} AGF: {e:?}")))?;
        let agi = Agi::parse(&sb, ag, &rd(dev, base + 2, 512)?).map_err(|e| Refusal::new("ag-metadata", format!("AG {ag} AGI: {e:?}")))?;
        Agfl::parse(&sb, ag, &rd(dev, base + 3, 512)?).map_err(|e| Refusal::new("ag-metadata", format!("AG {ag} AGFL: {e:?}")))?;
        let root = |kind: BtKind, bno: u32, level: u32, what: &str| -> Result<(), Refusal> {
            if level == 0 || level > 8 || bno == 0 || bno >= sb.ag_blocks(ag) {
                return Err(Refusal::new("ag-metadata", format!("AG {ag} {what} root {bno} level {level}")));
            }
            let blk = rd(dev, sb.agb_daddr(ag, bno), 4096)?;
            let r = SBlock::parse(&sb, kind, ag, bno, &blk).map_err(|e| Refusal::new("ag-metadata", format!("AG {ag} {what} root: {e:?}")))?;
            if r.hdr.level as u32 + 1 != level {
                return Err(Refusal::new("ag-metadata", format!("AG {ag} {what} root level")));
            }
            Ok(())
        };
        root(BtKind::Bno, agf.roots[0], agf.levels[0], "bnobt")?;
        root(BtKind::Cnt, agf.roots[1], agf.levels[1], "cntbt")?;
        if sb.features_ro_compat & RO_COMPAT_RMAPBT != 0 {
            root(BtKind::Rmap, agf.roots[2], agf.levels[2], "rmapbt")?;
        }
        root(BtKind::Ino, agi.root, agi.level, "inobt")?;
        root(BtKind::Fino, agi.free_root, agi.free_level, "finobt")?;
        for k in 0..AGI_UNLINKED_BUCKETS {
            if agi.unlinked[k] != u32::MAX && !recovering {
                return Err(Refusal::new("unlinked", format!("AG {ag} unlinked bucket {k} holds inode {}: boot Linux to recover it", agi.unlinked[k])));
            }
        }
        if sb.features_ro_compat & RO_COMPAT_REFLINK != 0 && allow.reflink {
            root(BtKind::Refc, agf.refcount_root, agf.refcount_level, "refcountbt")?;
        } else if sb.features_ro_compat & RO_COMPAT_REFLINK != 0 {
            // an empty refcount tree: one level, no records (a leaf root). Anything else may mean shared blocks.
            let (rb, rl) = (agf.refcount_root, agf.refcount_level);
            let empty = rl == 1 && rb != 0 && rb < sb.ag_blocks(ag) && {
                let blk = rd(dev, sb.agb_daddr(ag, rb), 4096)?;
                SBlock::parse(&sb, BtKind::Refc, ag, rb, &blk).map(|r| r.numrecs() == 0 && r.hdr.level == 0).unwrap_or(false)
            };
            if !empty {
                return Err(Refusal::new("reflink-shared", format!("AG {ag}: files share blocks: only xfs.rw_reflink=1 (with xfs.rw=1 xfs.rw_data=1) mounts this read-write")));
            }
        }
    }
    // the log: readable and clean (valid unmount record, or head == tail)
    match Log::new(dev, &sb).and_then(|l| l.locate()) {
        Ok(loc) if loc.is_clean() || recovering => {
            // metadata stamped ahead of the log (a log that was zeroed or replaced): recovery after the next crash
            // would take it for newer than what we log and drop our changes; Linux refuses it too
            let head = loc.head.lsn();
            let ahead = |b: &[u8], o: usize| be64(b, o) != u64::MAX && be64(b, o) > head;
            dev.read(0, &mut b).map_err(|_| Refusal::new("superblock", "read error"))?;
            if ahead(&b, 240) {
                return Err(Refusal::new("lsn-ahead", format!("the superblock is stamped {:#x}, the log is at {head:#x}: run xfs_repair", be64(&b, 240))));
            }
            for ag in 0..sb.agcount {
                let base = sb.agb_daddr(ag, 0);
                for (sec, o, what) in [(1, 208, "AGF"), (2, 320, "AGI"), (3, 24, "AGFL")] {
                    let h = rd(dev, base + sec, 512)?;
                    if ahead(&h, o) {
                        return Err(Refusal::new("lsn-ahead", format!("AG {ag} {what} is stamped {:#x}, the log is at {head:#x}: run xfs_repair", be64(&h, o))));
                    }
                }
            }
        }
        Ok(_) => return Err(Refusal::new("log-dirty", "the log is not clean: boot Linux to replay it (or mount read-only: replayed in memory)")),
        Err(e) => return Err(Refusal::new("log-unreadable", format!("{e:?}"))),
    }
    Ok(sb)
}

/// How a read-write mount ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The unmount record is written: the log is clean.
    Clean,
    /// The log was left as it is (the mount was shut down, or a step of the unmount failed): a mount replays it.
    Dirty,
}

/// End a read-write mount: after a shutdown nothing is written (the log on disk is what the mount left, which any
/// replay can use); otherwise push everything, write the counters and the unmount record. A failed step leaves the
/// log dirty and says so.
pub fn end_mount<D: crate::LogDev>(xl: &mut crate::XLog<D>) -> Ended {
    if xl.is_shutdown() {
        return Ended::Dirty;
    }
    match xl.unmount() {
        Ok(()) => Ended::Clean,
        Err(_) => Ended::Dirty,
    }
}

/// (icount, ifree, fdblocks) summed from the AG headers as the write side sees them now (lazy counters: the
/// superblock's own are stale while mounted).
pub fn live_counters<D: crate::LogDev>(xl: &crate::XLog<D>) -> crate::Result<(u64, u64, u64)> {
    let (mut icount, mut ifree, mut fdblocks) = (0u64, 0u64, 0u64);
    let mut b = [0u8; 512];
    for ag in 0..xl.sb.agcount {
        let base = xl.sb.agb_daddr(ag, 0);
        xl.read_cached(base + 1, &mut b)?;
        fdblocks += be32(&b, 52) as u64 + be32(&b, 48) as u64 + be32(&b, 60) as u64;
        xl.read_cached(base + 2, &mut b)?;
        icount += be32(&b, 16) as u64;
        ifree += be32(&b, 28) as u64;
    }
    Ok((icount, ifree, fdblocks))
}

fn be64(b: &[u8], o: usize) -> u64 {
    (be32(b, o) as u64) << 32 | be32(b, o + 4) as u64
}
fn be32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

impl From<Refusal> for LogError {
    fn from(r: Refusal) -> LogError {
        LogError::Unsupported(r.rule)
    }
}
