//! Log writer (lane xfstrans): transactions with reservations, buffer and inode log items, the
//! CIL (committed item list), the iclog writer with its flush/FUA ordering, the AIL (active item
//! list) with tail pushing, log covering, the unmount record and shutdown on error.
//!
//! Written from the public XFS book (journaling_log chapter) and from what the Linux tools show
//! about logs Linux itself wrote (`xfs_logprint`, hex dumps; the constants marked "derived" were
//! read off such dumps). No Linux or xfsprogs source was read. The test oracle is Linux: it must
//! replay what is written here (tests/xfs/xfstrans-test.sh).
//!
//! Model, simplified against Linux:
//! * Transactions only reserve and collect items; nothing reaches the log before the CIL is
//!   pushed. A push writes the whole CIL as ONE checkpoint transaction (type 40): START op,
//!   transaction header, every item region, COMMIT op. A checkpoint that fits one iclog is a
//!   single record.
//! * Ordering on the device (`LogDev`): the first record of a checkpoint carries PREFLUSH, the
//!   record holding the COMMIT op carries PREFLUSH|FUA, so a commit never becomes durable before
//!   the records and the earlier checkpoints it follows.
//! * A checkpoint's items enter the AIL at the LSN of the record holding its START op. The AIL
//!   writes pinned-free items home (block LSN and CRC stamped as the write verifier does), then
//!   issues a FLUSH, and only then moves the tail that the NEXT record header carries.
//! * Any failure (device error, buffer failing verification before its home write, impossible
//!   state) is a shutdown: no further metadata write happens and every call returns
//!   `LogError::Shutdown`; the log already on disk stays recoverable.
//!
//! Limits (noted for the in-kernel port): one iclog size (32 KiB, so no extended headers),
//! v3 inodes with the CORE region only (fork data is not re-logged by this crate yet), no
//! intents, no concurrency, no log stripe unit, internal log only.
use crate::items::*;
use crate::log::*;
use crate::replay::{crc_off, id_offs, lsn_off};
use crate::*;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use alloc::sync::Arc;
use core::ops::Bound;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering as AtOrd};
use xfs_core::crc::{cksum, cksum_parts, update_cksum};
use xfs_core::inode::{DINODE_CORE_SIZE, DINODE_CRC_OFF, DINODE_MAGIC};
use xfs_core::ag::{AGF_MAGIC, AGFL_MAGIC, AGI_MAGIC};
use xfs_core::attr::{ATTR_RMT_MAGIC, SYMLINK_RMT_MAGIC};
use xfs_core::dir::{ATTR3_LEAF_MAGIC, DA3_NODE_MAGIC, DIR3_BLOCK_MAGIC, DIR3_DATA_MAGIC, DIR3_FREE_MAGIC, DIR3_LEAF1_MAGIC, DIR3_LEAFN_MAGIC};
use crate::attr::BLFT_ATTR_RMT;
use xfs_core::allocfmt::{Tree, H_BLKNO, H_LEVEL, H_NUMRECS};
use xfs_core::sb::{Superblock, SB_MAGIC};
use xfs_core::util::{be32, be64};

/// Client ids of op headers. derived: logprint shows 105 on transaction ops, 170 on unmount.
/// Regions up to this size are never split across records (see `pack`).
pub const UNSPLIT_BYTES: usize = 512;
/// Items of the AIL written home per round of `ail_push` (bounds the list the push builds: 12 KiB).
pub const AIL_BATCH: usize = 512;
/// Committed busy extents above which `trans_alloc` forces the log (12 bytes each: the list stays below 32 KiB).
pub const BUSY_FORCE: usize = 1024;
pub const CLIENT_TRANS: u8 = 0x69;
pub const CLIENT_LOG: u8 = 0xaa;
/// th_type of a CIL checkpoint. derived: type 40 in every checkpoint's transaction header.
pub const TRANS_CHECKPOINT: u32 = 40;
/// Unmount record payload magic (host order). derived: bytes 6e 55 after the unmount op header.
pub const UNMOUNT_MAGIC: u16 = 0x556e;
/// Data bytes per record (iclog size, h_size). 32 KiB: the 64 cycle slots of the main header
/// are enough, so no extended headers are ever needed.
pub const ICLOG_BYTES: usize = 32768;
/// Buffer type tags in blf_flags bits 11.. . derived from the flags logprint prints on SB (0x9000
/// = 18 << 11) and inode cluster buffers (0x4000 = 8 << 11).
pub const BLFT_SB: u16 = 18;
pub const BLFT_DINO: u16 = 8;
/// Directory buffer type tags (lane xfsdir): single-block dir, data block, free-index block, leaf1 block.
pub const BLFT_DIR_BLOCK: u16 = 10;
pub const BLFT_DIR_DATA: u16 = 11;
pub const BLFT_DIR_LEAF1: u16 = 13;
pub const BLFT_SYMLINK: u16 = 9;
pub const BLFT_DIR_FREE: u16 = 12;
/// A leaf of a node-form directory, and a node block above the leaves.
pub const BLFT_DIR_LEAFN: u16 = 14;
pub const BLFT_DA_NODE: u16 = 15;
pub const BLFT_ATTR_LEAF: u16 = 16;
/// AGF sector tag (flags 0x2800 on the AGF buffer items of a Linux log).
pub const BLFT_AGF: u16 = 5;
/// AGI sector tag (flags 0x3800 on the AGI buffer items of a Linux log).
pub const BLFT_AGI: u16 = 7;
pub const BLF_TYPE_SHIFT: u16 = 11;
/// Inode cluster buffer size in bytes the cluster is aligned to (Linux default, derived from the
/// ilf_len of inode items in logs of 4 KiB-block filesystems: 16 basic blocks).
pub const CLUSTER_BYTES: u32 = 8192;

/// Blocks of an inode cluster buffer (the length of the cluster's buffer and of the inode items'
/// buffer). derived: Linux initialises the cluster buffers of a new chunk in 16 KiB pieces on an
/// image with 1 KiB blocks and spino_align 16 (trace of its recovery of our ICREATE item); with
/// sparse inodes the cluster is at least the sparse alignment.
pub fn cluster_blocks(sb: &Superblock) -> u32 {
    let mut bytes = CLUSTER_BYTES;
    if sb.features_incompat & xfs_core::feature::INCOMPAT_SPINODES != 0 {
        bytes = bytes.max(sb.spino_align * sb.blocksize);
    }
    (bytes / sb.blocksize).max(1)
}

/// Block device with the ordering model of a volatile write cache.
///
/// `write` may complete in any order relative to other writes and may be torn (sector prefix or
/// subset) until a later `flush` returned, or unless `fua` is set (durable when the call
/// returns). `preflush` makes every write that completed before this call durable first.
///
/// Completion: both calls are synchronous. `write` returns only when the write has COMPLETED (it
/// is in the device cache, or on the media with `fua`), and `flush` / `preflush` cover exactly the
/// writes whose calls have returned. The writer therefore never issues a flush while a write it
/// wants covered is still in flight; an asynchronous port must keep that rule (wait for the home
/// writes of an AIL push before the flush that precedes the tail move, and for every earlier
/// record before the PREFLUSH of a later one).
pub trait LogDev: BlockDev {
    fn write(&mut self, daddr: u64, data: &[u8], preflush: bool, fua: bool) -> Result<()>;
    /// Cache flush: every earlier write is durable when it returns.
    fn flush(&mut self) -> Result<()>;
    /// Test hook: the caller just issued the data writes of a new extent (no-op for devices).
    fn mark(&mut self) {}
}

/// What a log item is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    /// An inode chunk creation (ICREATE item) by its id: logged once, first in its checkpoint
    /// (before every buffer and inode item that depends on the new chunk), never in the AIL.
    Icreate(u64),
    /// Buffer at this daddr.
    Buf(u64),
    /// Inode number.
    Inode(u64),
    /// An intent item (EFI, RUI, ...) by its id: in the AIL until its done item is logged.
    Intent(u64),
    /// A done item naming the intent with this id: logged once, never in the AIL.
    Done(u64),
}

/// Longest cached buffer, in basic blocks (an inode cluster is far below it).
const MAX_BUF_BB: u64 = 1024;

struct Buf {
    len_bb: u32,
    data: Vec<u8>,
    /// blf_flags: type tag, INODE_BUF.
    flags: u16,
    /// Dirty 128-byte chunks since the item entered the CIL.
    map: Vec<u32>,
    /// Invalidated (block freed): the next checkpoint carries a cancel item and the buffer is
    /// never written home.
    cancelled: bool,
    /// Initialised in core by a chunk creation: the contents are not logged (the ICREATE item
    /// recreates them at recovery), the buffer only has to go home. Its AIL position stays at the
    /// first checkpoint until then, so the tail cannot pass the ICREATE item.
    ordered: bool,
    /// Tick of the last use (`XLog::touch`).
    used: AtomicU32,
}

/// An inode in core: its disk-form bytes.
struct CInode {
    raw: Vec<u8>,
    /// Tick of the last use (`XLog::touch`).
    used: AtomicU32,
}
impl core::ops::Deref for CInode {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.raw
    }
}

/// Age classes `evict_clean` tells apart.
const AGES: usize = 64;

struct CilEntry {
    /// Formatted regions, the item's format region first.
    regions: Vec<Vec<u8>>,
    bytes: usize,
}

/// Which free blocks a block promise may count on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resv {
    /// Free blocks minus the reserve pool.
    Normal,
    /// Also the reserve pool: the conversion of data that is written already.
    Pool,
    /// Operations that give space back (unlink, rmdir, truncate, punch, inactivation, attribute
    /// removal) must work on a full disk, even one with less free than the per-AG floors: they may
    /// use those too.
    Free,
}

/// A running transaction: a reservation plus the items it dirtied.
#[derive(Debug)]
pub struct Txn {
    res_bb: u64,
    /// Free blocks promised to this transaction (see `trans_alloc_blocks`), given back by `close_tx`.
    blocks: u64,
    /// What the promise was made from (`Resv::Free`: allocations may go below the AG floors).
    pub(crate) kind: Resv,
    bufs: BTreeMap<u64, Vec<(usize, usize)>>,
    inodes: BTreeSet<u64>,
    /// Key of this transaction in the log's table of open ones (0: none). The items it holds
    /// (modified in core, not yet committed: the AIL must not write them home) are listed there.
    id: u64,
    /// Set by `Drop` of a clean transaction (shared with `OpenTx::gone`).
    gone: Option<Arc<AtomicBool>>,
    /// Intent and done items (key, regions) to put into the CIL at commit.
    raw: Vec<(Key, Vec<Vec<u8>>)>,
    /// Inodes whose data fork (extent list) is logged too.
    forks: BTreeSet<u64>,
    /// Buffers freed by this transaction: logged as cancel items at commit.
    invals: BTreeSet<u64>,
    /// Buffers created in core (see `buf_init`): in the CIL without contents.
    ordered: BTreeSet<u64>,
    /// Inodes whose chunk this transaction frees: their committed changes leave the CIL only when
    /// it commits (a log force before that must still write them: they belong to other, finished
    /// transactions).
    forgot: BTreeSet<u64>,
    /// AGs whose AGF lock this transaction holds.
    ag_locked: BTreeSet<u32>,
    /// Extents this transaction freed: busy until a checkpoint holding the free is durable.
    busy: Vec<BusyExt>,
    /// Shared with the log: a transaction dropped without commit or cancel poisons it when it is
    /// dirty and is handed back (reservation, AG locks, holds) when it is clean.
    poison: Option<Arc<LogState>>,
    /// Tests: the `WR_BREAK_*` bits of the log when the transaction started.
    brk: u32,
    done: bool,
}

/// What an open transaction holds, kept by the log. `Drop` of a `Txn` has no access to the log
/// (another thread may have it behind the server's tx mutex), so it only sets `gone`; the log takes
/// everything back at its next call, whatever the transaction held.
struct OpenTx {
    gone: Arc<AtomicBool>,
    res_bb: u64,
    blocks: u64,
    held: BTreeSet<Key>,
    ags: BTreeSet<u32>,
    /// Inodes as they were when the transaction first took them: a transaction that logged nothing
    /// may still have changed them in core (an error between the change and `log_inode`), and that
    /// change must not stay in the cache.
    snaps: BTreeMap<u64, Vec<u8>>,
}

/// State of a log shared with its transactions and with any thread that wants to ask whether the
/// mount is shut down without taking the transaction mutex. `Send + Sync`.
pub struct LogState {
    poison: AtomicBool,
    shut: AtomicBool,
    /// Some clean transaction was dropped since the log last looked.
    dropped: AtomicBool,
}

impl core::fmt::Debug for LogState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "LogState(shutdown={})", self.is_shutdown())
    }
}

impl LogState {
    fn new() -> Arc<LogState> {
        Arc::new(LogState {
            poison: AtomicBool::new(false),
            shut: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
        })
    }
    /// The log shut down (a failed write, a dirty transaction cancelled or dropped, ...).
    pub fn is_shutdown(&self) -> bool {
        self.shut.load(AtOrd::Acquire) || self.poison.load(AtOrd::Acquire)
    }
}

/// A freed extent whose free is not durable yet: it must not be handed out again for file data
/// (the data could overwrite a file that a crash brings back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusyExt {
    pub agno: u32,
    pub start: u32,
    pub len: u32,
}

impl Drop for Txn {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Some(p) = self.poison.clone() {
            if self.brk & WR_BREAK_CLEANDROP != 0 || (self.is_dirty() && self.brk & WR_BREAK_DIRTYDROP == 0) {
                // a half-applied transaction cannot be undone: the log shuts down
                p.poison.store(true, AtOrd::Release);
            } else if let Some(g) = &self.gone {
                g.store(true, AtOrd::Release);
                p.dropped.store(true, AtOrd::Release);
            }
        }
    }
}

impl Txn {
    /// A transaction that holds nothing: the placeholder left behind while a transaction is rolled.
    pub fn null() -> Txn {
        Txn {
            res_bb: 0,
            blocks: 0,
            kind: Resv::Normal,
            bufs: BTreeMap::new(),
            inodes: BTreeSet::new(),
            id: 0,
            gone: None,
            raw: Vec::new(),
            forks: BTreeSet::new(),
            invals: BTreeSet::new(),
            ordered: BTreeSet::new(),
            forgot: BTreeSet::new(),
            ag_locked: BTreeSet::new(),
            busy: Vec::new(),
            poison: None,
            brk: 0,
            done: true,
        }
    }
    /// Whether the transaction logged anything (its changes cannot be taken back).
    pub fn is_dirty(&self) -> bool {
        !self.bufs.is_empty() || !self.inodes.is_empty() || !self.invals.is_empty() || !self.raw.is_empty() || !self.ordered.is_empty() || !self.forgot.is_empty()
    }
    /// Whether this transaction has locked `agno`.
    pub fn has_ag(&self, agno: u32) -> bool {
        self.ag_locked.contains(&agno)
    }
    /// AGs this transaction has locked.
    pub fn locked_ags(&self) -> Vec<u32> {
        self.ag_locked.iter().copied().collect()
    }
}

#[derive(Debug, Default, Clone)]
pub struct WStats {
    pub commits: u64,
    pub checkpoints: u64,
    pub records: u64,
    pub flushes: u64,
    pub fua_writes: u64,
    pub home_writes: u64,
    pub ail_pushes: u64,
    pub covers: u64,
}

pub struct XLog<D: LogDev> {
    pub dev: D,
    pub sb: Superblock,
    log_start: u64,
    log_bb: u32,
    uuid: [u8; 16],
    cycle: u32,
    blk: u32,
    prev_blk: u32,
    /// Tail LSN the next record header carries (moves only after a FLUSH covered the home writes).
    tail: u64,
    /// LSN of the newest record written (the tail when the AIL is empty).
    last_sync: u64,
    reserved_bb: u64,
    /// Free blocks promised to open transactions and not given back yet.
    reserved_blocks: u64,
    /// Blocks that conversions of data already accepted can still need (`ops_data`, design 3.5 item 3):
    /// `Resv::Normal` leaves them free when they are more than the reserve pool.
    pub set_aside: u64,
    cil: BTreeMap<Key, CilEntry>,
    cil_bytes: usize,
    ail: BTreeMap<Key, u64>,
    /// Hold counts of items modified by open transactions.
    held: BTreeMap<Key, u32>,
    open: BTreeMap<u64, OpenTx>,
    tx_seq: u64,
    /// Inodes whose data fork changed and is not home yet: every relog carries the extent list.
    fork_dirty: BTreeSet<u64>,
    /// Inodes whose attribute fork changed and is not home yet (lane xfsattr1): every relog carries it.
    afork_dirty: BTreeSet<u64>,
    intent_seq: u64,
    /// AGF locks (agno): at most one open transaction holds an AG.
    ag_locks: BTreeSet<u32>,
    /// Extents freed by committed transactions, not yet durable (cleared by `log_force`).
    busy: Vec<BusyExt>,
    /// The one record buffer of the log writer (header block + `ICLOG_BYTES` of data), made when the log is opened.
    recbuf: Vec<u8>,
    /// Poison and shutdown flags, and the note that a clean transaction was dropped.
    sh: Arc<LogState>,
    /// Tests: the n-th next `trans_alloc` fails with `LogFull` (0 = the very next one).
    pub fault_trans_alloc: Option<u32>,
    bufs: BTreeMap<u64, Buf>,
    inodes: BTreeMap<u64, CInode>,
    /// The clock of the cache: goes on as entries come in (`new_entry`).
    tick: u32,
    /// Entries that came in since the last tick.
    fresh: usize,
    rng: u64,
    /// Cached buffers and inodes above which clean ones are evicted (0 = never).
    pub cache_max: usize,
    next_sweep: usize,
    unmounted: bool,
    pub stats: WStats,
    /// Data bytes per record actually used (<= ICLOG_BYTES; h_size still says ICLOG_BYTES, like a
    /// short record of a big iclog). Tests shrink it to force checkpoints over several records.
    pub iclog_bytes: usize,
    /// Blocks of the log the space accounting may use (<= the log size). Tests shrink it so the
    /// tail has to be pushed constantly; the on-disk geometry (wrap point) is unchanged.
    pub space_limit_bb: u32,
    /// Keep an eighth of the log free for covering and the unmount record (default). Tests turn
    /// it off to drive the head up to the tail of the previous record.
    pub unmount_reserve: bool,
    /// Tests: a deliberately broken variant of the inode allocator (0 = none), see `ialloc.rs`.
    pub ino_break: u32,
    /// Tests: a deliberately broken variant of the directory writer (0 = none), see `dir.rs`:
    /// 1 no best-free table in data blocks, 2 leaf table unsorted, 3 (unused), 4 mkdir does not raise the parent's link count, 5 ".." not updated by a move,
    /// 6 ftype 0 in new entries, 7 the node form's parent hashes are not kept, 8 its free index is not kept, 9 a split
    /// leaf's sibling pointer is not set. 10 is no fault: a root keeps its only child, as Linux can leave it.
    pub dir_break: u32,
    /// Tests: deliberately broken variants of the write-path fixes (`WR_BREAK_*` bits).
    pub wr_break: u32,
    /// Tests: deliberately broken variants of the attribute writer (`ATTR_BREAK_*` bits), see `attr.rs`.
    pub attr_brk: u32,
    /// Write volumes with parent pointers (`attr.rs`). Off: every change of a name or an attribute is refused there.
    pub parent: bool,
    /// The recovery finishes what Linux began: a bigger attribute fork than this writer makes itself is no reason to refuse.
    pub(crate) finishing: bool,
    /// An unlinked inode that a failed creation could not free again: whoever called takes it from here and frees it later.
    pub unfreed: Option<u64>,
}

/// `attr_brk`: the attribute fork of an inode is never logged (only the core).
pub const ATTR_BREAK_NO_AFORK: u32 = 1;
/// `attr_brk`: leaf entries are not sorted by hash.
pub const ATTR_BREAK_UNSORTED: u32 = 2;
/// `attr_brk`: the leaf's usedbytes is one entry too big.
pub const ATTR_BREAK_BAD_USED: u32 = 4;
/// `attr_brk`: di_nblocks does not follow the attribute fork's blocks.
pub const ATTR_BREAK_NO_NBLOCKS: u32 = 8;
/// `attr_brk`: the offset field of every remote value block is 0.
pub const ATTR_BREAK_RMT_OFFSET: u32 = 16;

/// `wr_break`: the buffer cache keeps dead overlapping buffers (a reused cluster start aliases).
pub const WR_BREAK_EVICT: u32 = 1;
/// `wr_break`: the bmbt is rebuilt and relogged whole against the old fixed reservation.
pub const WR_BREAK_REBUILD: u32 = 2;
/// `wr_break`: AG locks are not taken up front (a lower AG after a higher one fails the order).
pub const WR_BREAK_LOCKS: u32 = 4;
/// `wr_break`: no space check or reserve for inode btree growth.
pub const WR_BREAK_INOSPACE: u32 = 8;
/// `wr_break`: a clean transaction dropped without cancel poisons the log (the old behaviour).
pub const WR_BREAK_CLEANDROP: u32 = 16;
/// `wr_break`: clean cache entries are never evicted.
pub const WR_BREAK_NOEVICT: u32 = 32;
/// `wr_break`: `verify_home` accepts AGI, directory, attribute and symlink buffers unchecked.
pub const WR_BREAK_NOVERIFY: u32 = 64;
/// `wr_break`: an in-core inode change of a transaction that logged nothing stays in the cache.
pub const WR_BREAK_NORESTORE: u32 = 128;
/// `wr_break`: the cache is swept while the AIL push folds inodes into their cluster buffers.
pub const WR_BREAK_PUSHSWEEP: u32 = 256;
/// `wr_break`: a dirty transaction dropped without commit does not shut the log down.
pub const WR_BREAK_DIRTYDROP: u32 = 512;
/// `wr_break`: what a dropped clean transaction held is never taken back.
pub const WR_BREAK_NOHANDBACK: u32 = 1024;
/// `wr_break`: `trans_alloc_blocks` promises nothing and checks nothing (the reservation is off).
pub const WR_BREAK_NORESV: u32 = 2048;
/// `wr_break`: no per-AG floor (the old reserve of the free-inode btree only).
pub const WR_BREAK_NOFLOOR: u32 = 4096;
/// `wr_break`: blocks read from the device are not verified (the old behaviour: damage is written back valid).
pub const WR_BREAK_NOREADVERIFY: u32 = 8192;
/// `wr_break`: the cache does not note when an entry is used (clean entries go in address order).
pub const WR_BREAK_EVICTADDR: u32 = 16384;

/// Default `cache_max`: buffers plus inodes kept in core (about 64 MiB of 8 KiB clusters).
pub const DEFAULT_CACHE_MAX: usize = 8192;

/// An inode the writer may use: magic, version, own number, and a fork offset inside the inode (the
/// fork geometry later indexes it).
fn check_dinode(raw: &[u8], ino: u64) -> Result<()> {
    if raw.len() < DINODE_CORE_SIZE + 8 || be16(raw, 0) != DINODE_MAGIC || raw[4] != 3 || be64(raw, 152) != ino {
        return Err(LogError::Corrupt("inode: bad magic/version/number"));
    }
    if raw[82] as usize * 8 > raw.len() - DINODE_CORE_SIZE {
        return Err(LogError::Corrupt("inode: attribute fork offset beyond the inode"));
    }
    Ok(())
}

/// `check_dinode` for an inode that comes from its cluster (device or buffer, not the in-core copy): its checksum must
/// hold. The in-core copy's is recomputed when it goes home, so damage taken in here would be written back as valid.
fn check_dinode_home(raw: &[u8], ino: u64, uuid: &[u8; 16]) -> Result<()> {
    check_dinode(raw, ino)?;
    if raw.get(160..176) != Some(&uuid[..]) {
        return Err(LogError::Corrupt("inode: not of this filesystem (uuid)"));
    }
    if !xfs_core::crc::verify_cksum(raw, DINODE_CRC_OFF) {
        return Err(LogError::Corrupt("inode: bad checksum"));
    }
    Ok(())
}

/// The first sector of a buffer, by value.
fn copy_sector(b: &Buf) -> [u8; BB] {
    let mut s = [0u8; BB];
    s.copy_from_slice(&b.data[..BB]);
    s
}

fn round_up(v: usize, to: usize) -> usize {
    (v + to - 1) / to * to
}

fn put_op(out: &mut Vec<u8>, tid: u32, len: u32, client: u8, flags: u8) {
    out.extend_from_slice(&tid.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&[client, flags, 0, 0]);
}

/// Disk (big endian) v3 inode core to the logged (host little endian) form: the exact inverse of
/// `log_core_to_disk`, CRC and LSN zero (the replay stamps them).
pub fn disk_core_to_log(src: &[u8], dst: &mut [u8]) {
    fn sw(src: &[u8], dst: &mut [u8], o: usize, w: usize) {
        for k in 0..w {
            dst[o + k] = src[o + w - 1 - k];
        }
    }
    dst[..DINODE_CORE_SIZE].fill(0);
    let flags2 = be64(src, 120);
    let nr64 = flags2 & xfs_core::inode::DIFLAG2_NREXT64 != 0;
    let big = flags2 & xfs_core::inode::DIFLAG2_BIGTIME != 0;
    for (o, w) in [(0, 2), (2, 2), (6, 2), (8, 4), (12, 4), (16, 4), (20, 2), (22, 2)] {
        sw(src, dst, o, w);
    }
    dst[4] = src[4];
    dst[5] = src[5];
    if nr64 {
        sw(src, dst, 24, 8);
    } else {
        dst[24..30].copy_from_slice(&src[24..30]);
        sw(src, dst, 30, 2);
    }
    for base in [32usize, 40, 48] {
        if big {
            sw(src, dst, base, 8);
        } else {
            sw(src, dst, base, 4);
            sw(src, dst, base + 4, 4);
        }
    }
    for (o, w) in [(56, 8), (64, 8), (72, 4), (76, 4), (80, 2)] {
        sw(src, dst, o, w);
    }
    dst[82] = src[82];
    dst[83] = src[83];
    for (o, w) in [(84, 4), (88, 2), (90, 2), (92, 4), (96, 4), (104, 8), (120, 8), (128, 4)] {
        sw(src, dst, o, w);
    }
    dst[132..144].copy_from_slice(&src[132..144]);
    if big {
        sw(src, dst, 144, 8);
    } else {
        sw(src, dst, 144, 4);
        sw(src, dst, 148, 4);
    }
    sw(src, dst, 152, 8);
    dst[160..176].copy_from_slice(&src[160..176]);
}

/// The btree root of an inode fork `fk` as an inode item carries it: an in-core block (long-format header with null sibling and
/// block fields, then keys and pointers packed for the record count). None: the fork does not hold what it says.
fn bmbt_root_to_log(fk: &[u8], ino: u64, uuid: &[u8; 16]) -> Result<Option<Vec<u8>>> {
    if fk.len() < 4 {
        return Ok(None);
    }
    let (nr, maxr) = (be16(fk, 2) as usize, (fk.len() - 4) / 16);
    if nr > maxr {
        return Ok(None);
    }
    let mut fb = try_zeroed(72 + nr * 16)?;
    fb[0..4].copy_from_slice(&xfs_core::btree::MAGIC_BMBT.to_be_bytes());
    fb[4..8].copy_from_slice(&fk[..4]);
    fb[8..32].fill(0xff);
    fb[40..56].copy_from_slice(uuid);
    fb[56..64].copy_from_slice(&ino.to_be_bytes());
    fb[72..72 + nr * 8].copy_from_slice(&fk[4..4 + nr * 8]);
    fb[72 + nr * 8..].copy_from_slice(&fk[4 + maxr * 8..4 + maxr * 8 + nr * 8]);
    Ok(Some(fb))
}

impl<D: LogDev> XLog<D> {
    /// Open the log of a filesystem whose log is clean (unmounted or empty). A dirty log must be
    /// replayed to the device first (recovery is the mount path's job, not this crate's).
    pub fn open(dev: D, sb: Superblock) -> Result<Self> {
        Self::open_inner(dev, sb, None)
    }

    /// Open a dirty log whose changes are all home (`recover.rs`), to write at its `head`. The old records count until the next
    /// one is written: that one must hold whatever is still open in them.
    pub(crate) fn open_at(dev: D, sb: Superblock, head: Pos) -> Result<Self> {
        Self::open_inner(dev, sb, Some(head))
    }

    /// After `open_at`, with nothing left open: an unmount record, which makes the log clean.
    pub(crate) fn end_old_log(&mut self) -> Result<()> {
        self.write_unmount_record()?;
        self.last_sync = self.head().lsn();
        self.tail = self.last_sync;
        Ok(())
    }

    fn open_inner(dev: D, sb: Superblock, dirty_at: Option<Pos>) -> Result<Self> {
        let (loc, log_start, log_bb, uuid) = {
            let log = Log::new(&dev, &sb)?;
            let loc = log.locate()?;
            (loc, log.start, log.blocks, log.uuid)
        };
        if sb.sectsize != 512 || !(sb.logsectsize == 0 || sb.logsectsize == 512) {
            return Err(LogError::Unsupported("sector size other than 512"));
        }
        if !loc.is_clean() && dirty_at != Some(loc.head) {
            return Err(LogError::Unsupported("dirty log: replay it before writing"));
        }
        let (head, prev) = match &loc.last {
            Some(r) => (loc.head, r.blk),
            None => (Pos { cycle: 1, blk: 0 }, 0),
        };
        let mut recbuf: Vec<u8> = Vec::new();
        recbuf.try_reserve_exact(BB + ICLOG_BYTES).map_err(|_| LogError::NoMemory)?;
        recbuf.resize(BB + ICLOG_BYTES, 0);
        Ok(XLog {
            dev,
            sb,
            log_start,
            log_bb,
            uuid,
            cycle: head.cycle,
            blk: head.blk,
            prev_blk: prev,
            tail: head.lsn(),
            last_sync: head.lsn(),
            reserved_bb: 0,
            reserved_blocks: 0,
            set_aside: 0,
            cil: BTreeMap::new(),
            cil_bytes: 0,
            ail: BTreeMap::new(),
            held: BTreeMap::new(),
            open: BTreeMap::new(),
            tx_seq: 0,
            intent_seq: 0,
            ag_locks: BTreeSet::new(),
            busy: Vec::new(),
            recbuf,
            sh: LogState::new(),
            cache_max: DEFAULT_CACHE_MAX,
            next_sweep: 0,
            fault_trans_alloc: None,
            fork_dirty: BTreeSet::new(),
            afork_dirty: BTreeSet::new(),
            bufs: BTreeMap::new(),
            inodes: BTreeMap::new(),
            tick: 0,
            fresh: 0,
            rng: 0x9e37_79b9_7f4a_7c15 ^ u64::from_le_bytes([uuid[0], uuid[1], uuid[2], uuid[3], uuid[4], uuid[5], uuid[6], uuid[7]]),
            unmounted: false,
            stats: WStats::default(),
            iclog_bytes: ICLOG_BYTES,
            space_limit_bb: log_bb,
            unmount_reserve: true,
            ino_break: 0,
            dir_break: 0,
            wr_break: 0,
            attr_brk: 0,
            parent: false,
            finishing: false,
            unfreed: None,
        })
    }

    /// Transactions started since the log was opened (0: the mount changed nothing).
    pub fn tx_count(&self) -> u64 {
        self.tx_seq
    }
    pub fn head(&self) -> Pos {
        Pos { cycle: self.cycle, blk: self.blk }
    }
    pub fn tail(&self) -> Pos {
        Pos::from_lsn(self.tail)
    }
    pub fn is_shutdown(&self) -> bool {
        self.sh.is_shutdown()
    }
    /// A handle to the shutdown/poison state that other threads can read without the log.
    pub fn state(&self) -> Arc<LogState> {
        self.sh.clone()
    }
    /// (reserved log blocks, AG locks held, held items): all zero when no transaction is open.
    pub fn leak_stats(&mut self) -> (u64, usize, usize) {
        self.reclaim();
        (self.reserved_bb, self.ag_locks.len(), self.held.len())
    }
    /// Cached buffers + inodes (tests, statistics).
    pub fn cache_len(&self) -> usize {
        self.bufs.len() + self.inodes.len()
    }
    pub fn log_blocks(&self) -> u32 {
        self.log_bb
    }
    pub fn ail_len(&self) -> usize {
        self.ail.len()
    }
    pub fn cil_len(&self) -> usize {
        self.cil.len()
    }

    /// Stop all metadata writes for good (fail-stop). Returns the error to propagate.
    pub fn shutdown(&mut self, why: &'static str) -> LogError {
        self.sh.shut.store(true, AtOrd::Release);
        LogError::Shutdown(why)
    }
    /// Take back what clean transactions dropped without commit or cancel held.
    fn reclaim(&mut self) {
        // the note is cleared before the table is read: a drop after that sets it again
        if !self.sh.dropped.load(AtOrd::Acquire) || self.wr_break & WR_BREAK_NOHANDBACK != 0 {
            return;
        }
        self.sh.dropped.swap(false, AtOrd::AcqRel);
        // one at a time: this runs at the start of every call, so it must not need memory
        while let Some(id) = self.open.iter().find(|(_, o)| o.gone.load(AtOrd::Acquire)).map(|(id, _)| *id) {
            self.close_tx(id, true);
        }
    }

    /// Forget open transaction `id`: its reservation, AG locks and holds. With `undo` (it logged
    /// nothing) the inodes it took get back the contents they had.
    fn close_tx(&mut self, id: u64, undo: bool) {
        let Some(o) = self.open.remove(&id) else { return };
        self.reserved_bb = self.reserved_bb.saturating_sub(o.res_bb);
        self.reserved_blocks = self.reserved_blocks.saturating_sub(o.blocks);
        for a in &o.ags {
            self.ag_locks.remove(a);
        }
        for k in &o.held {
            self.unhold(k);
        }
        if !undo || self.wr_break & WR_BREAK_NORESTORE != 0 {
            return;
        }
        for (ino, old) in o.snaps {
            match self.inodes.get_mut(&ino) {
                Some(cur) if cur.raw != old => {
                    if self.held.contains_key(&Key::Inode(ino)) {
                        // another open transaction works on the same inode: whose change it is
                        // cannot be told
                        self.sh.shut.store(true, AtOrd::Release);
                    } else {
                        cur.raw = old;
                    }
                }
                _ => {}
            }
        }
    }

    fn unhold(&mut self, k: &Key) {
        if let Some(n) = self.held.get_mut(k) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.held.remove(k);
            }
        }
    }

    fn check(&mut self) -> Result<()> {
        if self.sh.poison.load(AtOrd::Acquire) {
            self.sh.shut.store(true, AtOrd::Release);
            return Err(LogError::Shutdown("transaction dropped without commit or cancel"));
        }
        self.reclaim();
        if self.sh.shut.load(AtOrd::Acquire) {
            return Err(LogError::Shutdown("already shut down"));
        }
        if self.unmounted {
            return Err(LogError::Unsupported("unmounted"));
        }
        Ok(())
    }
    fn io<T>(&mut self, r: Result<T>) -> Result<T> {
        match r {
            Ok(v) => Ok(v),
            Err(e) => {
                self.sh.shut.store(true, AtOrd::Release);
                Err(e)
            }
        }
    }

    fn next_rand(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 16) as u32
    }

    // ---- space ----

    fn used_bb(&self) -> u64 {
        let t = Pos::from_lsn(self.tail);
        let n = self.log_bb as u64;
        if t.cycle == self.cycle {
            (self.blk as u64).saturating_sub(t.blk as u64)
        } else {
            n - t.blk as u64 + self.blk as u64
        }
    }

    /// Blocks of log a transaction of `bytes` of item payload can occupy: payload plus op
    /// headers (one per ~64 bytes worst case), record headers and the START/COMMIT/header ops.
    pub fn res_blocks(bytes: u32) -> u64 {
        let b = bytes as u64 + bytes as u64 / 4 + 256;
        b.div_ceil(512) + 1 + b / ICLOG_BYTES as u64
    }

    fn cil_bb(&self) -> u64 {
        Self::res_blocks(self.cil_bytes as u32)
    }

    /// Reserve log space for a transaction needing up to `bytes` of logged payload and no free
    /// blocks (it only changes what exists). Pushes the CIL and the AIL when the log is short, fails
    /// with `LogFull` when that does not help.
    pub fn trans_alloc(&mut self, bytes: u32) -> Result<Txn> {
        self.trans_alloc_inner(bytes, 0, Resv::Normal, false)
    }

    /// Like `trans_alloc`, and promise the transaction up to `blocks` free blocks of the filesystem
    /// (worst case, see `resv.rs`). Not enough free space is `NoSpace` here, before anything is
    /// dirty. The promise is given back when the transaction commits, cancels or is dropped
    /// (`close_tx`). See `Resv` for what each kind may count on.
    pub fn trans_alloc_blocks(&mut self, bytes: u32, blocks: u64, kind: Resv) -> Result<Txn> {
        self.trans_alloc_inner(bytes, blocks, kind, false)
    }

    /// The next transaction of a chain: takes over the `blocks` of the one before without checking
    /// them again (they were checked when the chain began and the one before has just been
    /// committed or is about to be; taking the log mutex serialises the two).
    pub fn trans_alloc_carry(&mut self, bytes: u32, blocks: u64, kind: Resv) -> Result<Txn> {
        self.trans_alloc_inner(bytes, blocks, kind, true)
    }

    /// Blocks promised to the open transactions and not given back yet.
    pub fn reserved_blocks(&self) -> u64 {
        self.reserved_blocks
    }
    /// Blocks `tp` was promised, and from what.
    pub fn txn_blocks(tp: &Txn) -> (u64, Resv) {
        (tp.blocks, tp.kind)
    }

    fn trans_alloc_inner(&mut self, bytes: u32, blocks: u64, kind: Resv, carry: bool) -> Result<Txn> {
        self.check()?;
        // Frees since the last checkpoint stay busy in a list that grows with them: a checkpoint (which makes them
        // reusable and empties the list) bounds it, here, before this transaction has changed anything.
        if self.busy.len() > BUSY_FORCE {
            self.log_force()?;
        }
        let blocks = if self.wr_break & WR_BREAK_NORESV != 0 { 0 } else { blocks };
        if blocks > 0 && !carry {
            if self.sb.features_ro_compat & xfs_core::feature::RO_COMPAT_RMAPBT == 0 {
                // the allocator always keeps the reverse-map tree: refused here, while nothing is dirty
                return Err(LogError::Unsupported("block allocation without the reverse-map btree"));
            }
            if !self.avail_at_least(kind, self.reserved_blocks.saturating_add(blocks))? {
                return Err(LogError::NoSpace);
            }
        }
        if let Some(n) = self.fault_trans_alloc {
            if n == 0 {
                self.fault_trans_alloc = None;
                return Err(LogError::LogFull);
            }
            self.fault_trans_alloc = Some(n - 1);
        }
        let need = Self::res_blocks(bytes);
        let lim = self.space_limit_bb as u64;
        let reserve = if self.unmount_reserve { need + lim / 8 + 8 } else { need }; // an eighth stays free for unmount/cover
        if need * 2 >= lim {
            return Err(LogError::LogFull);
        }
        for pass in 0..3 {
            if self.used_bb() + self.reserved_bb + self.cil_bb() + reserve <= lim {
                self.reserved_bb += need;
                self.reserved_blocks += blocks;
                self.tx_seq += 1;
                let gone = Arc::new(AtomicBool::new(false));
                let mut t = Txn::null();
                t.id = self.tx_seq;
                t.gone = Some(gone.clone());
                t.res_bb = need;
                t.blocks = blocks;
                t.kind = kind;
                t.poison = Some(self.sh.clone());
                t.brk = self.wr_break;
                self.open.insert(t.id, OpenTx { gone, res_bb: need, blocks, held: BTreeSet::new(), ags: BTreeSet::new(), snaps: BTreeMap::new() });
                t.done = false;
                return Ok(t);
            }
            match pass {
                0 => self.ail_push_all()?,
                _ => {
                    self.log_force()?;
                    self.ail_push_all()?;
                }
            }
        }
        Err(LogError::LogFull)
    }

    // ---- busy extents ----

    /// Note that `tp` freed `len` blocks at `start`: they stay busy until a checkpoint holding the
    /// free is durable.
    pub fn busy_add(&mut self, tp: &mut Txn, agno: u32, start: u32, len: u32) -> Result<()> {
        try_push(&mut tp.busy, BusyExt { agno, start, len })
    }

    /// Busy ranges (start, end) of an AG, sorted: this transaction's and the committed ones.
    pub fn busy_ranges(&self, tp: &Txn, agno: u32) -> Vec<(u32, u32)> {
        let mut v: Vec<(u32, u32)> =
            self.busy.iter().chain(tp.busy.iter()).filter(|b| b.agno == agno).map(|b| (b.start, b.start + b.len)).collect();
        v.sort();
        v
    }

    /// Whether committed transactions left busy extents in the AG (a log force clears them).
    pub fn has_committed_busy(&self, agno: u32) -> bool {
        self.busy.iter().any(|b| b.agno == agno)
    }

    /// Extents freed and not yet durable, all AGs (tests).
    pub fn busy_len(&self) -> usize {
        self.busy.len()
    }

    // ---- buffer cache ----

    fn hold(&mut self, tp: &mut Txn, k: Key) -> Result<()> {
        let o = self.open.get_mut(&tp.id).ok_or(LogError::Corrupt("the transaction is not open"))?;
        if !o.held.contains(&k) {
            // the copy first: without memory for it nothing is held
            if let Key::Inode(ino) = k {
                if let Some(ip) = self.inodes.get(&ino) {
                    o.snaps.insert(ino, try_bytes(ip)?);
                }
            }
            o.held.insert(k);
            *self.held.entry(k).or_insert(0) += 1;
        }
        Ok(())
    }

    /// Make room in the cache for the buffer (`daddr`, `len_bb`). The cache is keyed by start
    /// address, but blocks change their use: a freed inode cluster stays cached (cancelled) until
    /// its AIL entry is pushed, and its first block may meanwhile become a btree block of another
    /// length, or a block inside the cluster one. A cancelled entry that overlaps the range
    /// without being the same buffer is dead and is dropped (the push tolerates its missing
    /// buffer); a live one overlapping is a bug of the caller.
    fn buf_evict(&mut self, daddr: u64, len_bb: u32) -> Result<()> {
        if self.wr_break & WR_BREAK_EVICT != 0 {
            return Ok(());
        }
        let end = daddr + len_bb as u64;
        let mut dead: Vec<u64> = Vec::new();
        for (d, b) in self.bufs.range(daddr.saturating_sub(MAX_BUF_BB)..end) {
            if *d + b.len_bb as u64 <= daddr || (*d == daddr && b.len_bb == len_bb) {
                continue;
            }
            if !b.cancelled {
                return Err(LogError::Corrupt("buffer overlaps a live cached buffer of another extent"));
            }
            try_push(&mut dead, *d)?;
        }
        for d in dead {
            self.bufs.remove(&d);
        }
        Ok(())
    }

    /// Drop every cached buffer and inode that holds nothing the device lacks: not in the CIL (a
    /// committed change not yet logged), not in the AIL (logged, not home yet), not held by an
    /// open transaction, no logged chunks pending. Returns how many entries went. Reads go to the
    /// device again afterwards; the device is current for exactly these entries because the AIL
    /// push writes home and FLUSHes before it drops an item. Entries a later transaction needs
    /// are loaded again on use.
    /// The entries used longest ago go first, down to `keep` entries.
    pub fn evict_clean(&mut self, keep: usize) -> usize {
        self.reclaim();
        let mut need = self.cache_len().saturating_sub(keep);
        if need == 0 {
            return 0;
        }
        // entries that can go, by age in ticks (the last class: that old or older)
        let mut ages = [0usize; AGES];
        for (ino, i) in &self.inodes {
            if self.idle_inode(*ino) {
                ages[self.age(&i.used)] += 1;
            }
        }
        for (d, b) in &self.bufs {
            if self.idle_buf(*d, b) {
                ages[self.age(&b.used)] += 1;
            }
        }
        // every class older than `edge` goes, and `need` entries of `edge` itself
        let mut edge = AGES - 1;
        while edge > 0 && ages[edge] < need {
            need -= ages[edge];
            edge -= 1;
        }
        let mut gone = 0;
        // cursors over the maps, no list of all the keys (it grew with the cache: 64 KiB at the default limit)
        let mut cur: Option<u64> = None;
        while let Some((ino, age)) = self.inodes.range((cur.map_or(Bound::Unbounded, Bound::Excluded), Bound::Unbounded)).next().map(|(k, i)| (*k, self.age(&i.used))) {
            cur = Some(ino);
            if age < edge || (age == edge && need == 0) || !self.idle_inode(ino) {
                continue;
            }
            need -= (age == edge) as usize;
            self.inodes.remove(&ino);
            gone += 1;
        }
        let mut cur: Option<u64> = None;
        while let Some((d, age, idle)) =
            self.bufs.range((cur.map_or(Bound::Unbounded, Bound::Excluded), Bound::Unbounded)).next().map(|(k, b)| (*k, self.age(&b.used), self.idle_buf(*k, b)))
        {
            cur = Some(d);
            if age < edge || (age == edge && need == 0) || !idle {
                continue;
            }
            need -= (age == edge) as usize;
            self.bufs.remove(&d);
            gone += 1;
        }
        gone
    }

    fn idle_inode(&self, ino: u64) -> bool {
        let k = Key::Inode(ino);
        !(self.cil.contains_key(&k) || self.ail.contains_key(&k) || self.held.contains_key(&k) || self.fork_dirty.contains(&ino) || self.afork_dirty.contains(&ino))
    }
    fn idle_buf(&self, d: u64, b: &Buf) -> bool {
        let k = Key::Buf(d);
        !(b.ordered || b.map.iter().any(|w| *w != 0) || self.cil.contains_key(&k) || self.ail.contains_key(&k) || self.held.contains_key(&k))
    }
    /// Age class of an entry last used at tick `used`.
    fn age(&self, used: &AtomicU32) -> usize {
        (self.tick.wrapping_sub(used.load(AtOrd::Relaxed)) as usize).min(AGES - 1)
    }
    /// Note a use of a cached entry. Many readers do this at once: the shared line is written once per tick only.
    fn touch(&self, used: &AtomicU32) {
        if used.load(AtOrd::Relaxed) != self.tick && self.wr_break & WR_BREAK_EVICTADDR == 0 {
            used.store(self.tick, AtOrd::Relaxed);
        }
    }
    /// An entry comes into the cache. The clock goes on after every 32nd part of the cache's limit, so that the ages tell
    /// apart what was used within the last two fillings of the cache.
    fn new_entry(&mut self) -> AtomicU32 {
        self.fresh += 1;
        if self.fresh > self.cache_max / 32 {
            self.fresh = 0;
            self.tick = self.tick.wrapping_add(1);
        }
        AtomicU32::new(self.now())
    }
    fn now(&self) -> u32 {
        if self.wr_break & WR_BREAK_EVICTADDR == 0 { self.tick } else { 0 }
    }

    /// Keep the cache bounded: above `cache_max` entries evict clean ones down to three quarters.
    /// Dirty entries are bounded by the log size, so the limit is soft when everything is dirty;
    /// the next sweep then waits until the cache grew by a quarter.
    fn sweep_cache(&mut self) {
        if self.cache_max == 0 || self.wr_break & WR_BREAK_NOEVICT != 0 {
            return;
        }
        let n = self.cache_len();
        if n < self.cache_max.max(self.next_sweep) {
            return;
        }
        self.evict_clean(self.cache_max / 4 * 3);
        self.next_sweep = self.cache_len() + self.cache_max / 4;
    }

    /// Load the buffer at `daddr` into the cache (read on first use). `tag` is the blf type tag.
    fn buf_load(&mut self, daddr: u64, len_bb: u32, tag: u16) -> Result<&mut Buf> {
        self.buf_load_opt(daddr, len_bb, tag, true)
    }

    /// `buf_load`; without `sweep` nothing else leaves the cache (the AIL push has changes folded
    /// into buffers that look clean).
    fn buf_load_opt(&mut self, daddr: u64, len_bb: u32, tag: u16, sweep: bool) -> Result<&mut Buf> {
        self.buf_load_ex(daddr, len_bb, tag, sweep, true)
    }

    /// `buf_load_opt`; `verify` false for a block this transaction creates or frees: its contents on
    /// the device are dead, so what does not verify is no error, but it enters the cache as zeros
    /// (an entry can outlive a transaction that gave up; nothing unverified is ever cached, and
    /// zeros neither parse nor go home).
    fn buf_load_ex(&mut self, daddr: u64, len_bb: u32, tag: u16, sweep: bool, verify: bool) -> Result<&mut Buf> {
        self.check()?;
        self.buf_evict(daddr, len_bb)?;
        if !self.bufs.contains_key(&daddr) {
            if len_bb == 0 || len_bb as u64 > MAX_BUF_BB {
                return Err(LogError::Corrupt("buffer length out of range"));
            }
            if sweep {
                self.sweep_cache();
            }
            let mut d: Vec<u8> = Vec::new();
            d.try_reserve_exact(len_bb as usize * BB).map_err(|_| LogError::NoMemory)?;
            d.resize(len_bb as usize * BB, 0);
            // a failed read changed nothing: the transaction gives up (a dirty one shuts down)
            self.dev.read(daddr, &mut d)?;
            match self.verify_read(daddr, tag, &d) {
                Err(e) if verify => return Err(e),
                Err(_) => d.fill(0),
                Ok(()) => {}
            }
            let flags = tag << BLF_TYPE_SHIFT;
            let words = (len_bb as usize * BB / BLF_CHUNK + 31) / 32;
            let map = try_words(words)?;
            let used = self.new_entry();
            self.bufs.insert(daddr, Buf { len_bb, data: d, flags, map, cancelled: false, ordered: false, used });
        }
        let now = self.now();
        let b = self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("buffer cache"))?;
        *b.used.get_mut() = now;
        if b.len_bb != len_bb {
            return Err(LogError::Corrupt("buffer length mismatch"));
        }
        Ok(b)
    }

    /// Have the AGF and the AGI of an AG in the cache (nothing is held).
    pub(crate) fn load_ag_headers(&mut self, agno: u32) -> Result<()> {
        let d = self.sb.agb_daddr(agno, 0);
        self.buf_load_opt(d + 1, 1, BLFT_AGF, false)?;
        self.buf_load_opt(d + 2, 1, BLFT_AGI, false)?;
        Ok(())
    }

    /// Bytes of the cached buffer at `daddr` (read on first use) for modification under `tp`: the
    /// buffer is held by `tp` until it commits or cancels, so the AIL cannot write the in-core
    /// change home before the transaction's checkpoint is durable. `tag` is the blf type tag.
    pub fn buf_get(&mut self, tp: &mut Txn, daddr: u64, len_bb: u32, tag: u16) -> Result<&mut [u8]> {
        self.buf_get_ex(tp, daddr, len_bb, tag, true)
    }

    /// `buf_get` for a block that `tp` takes into use and overwrites whole: what the device holds
    /// is dead, so it is not verified (every other block is verified when it is read).
    pub fn buf_get_new(&mut self, tp: &mut Txn, daddr: u64, len_bb: u32, tag: u16) -> Result<&mut [u8]> {
        self.buf_get_ex(tp, daddr, len_bb, tag, false)
    }

    fn buf_get_ex(&mut self, tp: &mut Txn, daddr: u64, len_bb: u32, tag: u16, verify: bool) -> Result<&mut [u8]> {
        self.buf_load_ex(daddr, len_bb, tag, true, verify)?;
        self.hold(tp, Key::Buf(daddr))?;
        let revived = {
            let b = self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("buffer cache"))?;
            // the buffer type bits describe the use of the block now (a revived block, a directory
            // block that changed between the block and the data form)
            b.flags = (b.flags & !(0x1f << BLF_TYPE_SHIFT)) | (tag << BLF_TYPE_SHIFT);
            let was = b.cancelled;
            b.cancelled = false;
            was
        };
        if revived {
            // A freed block taken into use again: log the whole block, so nothing older replays
            // into it.
            let n = self.bufs.get(&daddr).map_or(0, |b| b.data.len());
            try_push(tp.bufs.entry(daddr).or_default(), (0, n))?;
        }
        if tp.invals.remove(&daddr) && !revived {
            // freed and taken again by this transaction: what it logged before the free was
            // forgotten (`buf_inval`), so the whole block is logged
            let n = self.bufs.get(&daddr).map_or(0, |b| b.data.len());
            try_push(tp.bufs.entry(daddr).or_default(), (0, n))?;
        }
        Ok(&mut self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("buffer cache"))?.data[..])
    }

    /// Free the buffer at `daddr` (its block was freed): the transaction logs a cancel item, so
    /// recovery skips every earlier logged change of the block, and the buffer is never written
    /// home. The block's contents are dead; a later `buf_get` revives it with a full image.
    pub fn buf_inval(&mut self, tp: &mut Txn, daddr: u64, len_bb: u32, tag: u16) -> Result<()> {
        self.buf_load_ex(daddr, len_bb, tag, true, false)?;
        self.hold(tp, Key::Buf(daddr))?;
        tp.bufs.remove(&daddr);
        tp.invals.insert(daddr);
        Ok(())
    }

    /// Take the AGF lock of `agno` for `tp` without waiting: false when another transaction holds
    /// it. Always succeeds when `tp` already holds it.
    pub fn try_lock_ag(&mut self, tp: &mut Txn, agno: u32) -> bool {
        if tp.ag_locked.contains(&agno) {
            return true;
        }
        self.reclaim();
        if self.ag_locks.contains(&agno) {
            return false;
        }
        let Some(o) = self.open.get_mut(&tp.id) else { return false };
        o.ags.insert(agno);
        self.ag_locks.insert(agno);
        tp.ag_locked.insert(agno);
        true
    }

    /// Drop an AG lock `tp` holds early (the AG was not modified).
    pub fn unlock_ag(&mut self, tp: &mut Txn, agno: u32) {
        if tp.ag_locked.remove(&agno) {
            if let Some(o) = self.open.get_mut(&tp.id) {
                o.ags.remove(&agno);
            }
            self.ag_locks.remove(&agno);
        }
    }

    /// Lock an AG in lock order: a transaction never takes a lower AG than one it holds (it would
    /// have to wait, and two transactions doing so deadlock). `Busy` means "would block".
    pub fn lock_ag(&mut self, tp: &mut Txn, agno: u32) -> Result<()> {
        if tp.ag_locked.contains(&agno) {
            return Ok(());
        }
        if tp.ag_locked.iter().any(|a| *a > agno) {
            return Err(LogError::LockOrder);
        }
        if !self.try_lock_ag(tp, agno) {
            return Err(LogError::Busy);
        }
        Ok(())
    }

    /// Log an intent or done item: `regions` start with its format region. Intents stay in the
    /// AIL until the done item with the same id is logged.
    pub fn log_raw(&mut self, tp: &mut Txn, key: Key, regions: Vec<Vec<u8>>) -> Result<()> {
        try_push(&mut tp.raw, (key, regions))
    }

    /// A fresh id for an intent item.
    pub fn new_intent_id(&mut self) -> u64 {
        // Increasing: the CIL orders items by key, so intents reach the log, and recovery meets
        // them, in the order they were created (a base from the rng keeps ids of different mounts
        // apart).
        if self.intent_seq == 0 {
            self.intent_seq = ((self.next_rand() as u64) << 24) | 1;
        }
        self.intent_seq += 1;
        self.intent_seq
    }

    /// Read `buf` at `daddr` as the buffer cache sees it (uncommitted and unpushed changes
    /// included), falling back to the device for blocks not cached.
    pub fn read_cached(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        // one live buffer covers the range (the usual hit): the device is not asked
        if let Some((d, b)) = self.bufs.range(..=daddr).next_back() {
            let o = (daddr - *d) as usize * BB;
            if !b.cancelled && o < b.data.len() {
                if let Some(s) = b.data.get(o..o + buf.len()) {
                    buf.copy_from_slice(s);
                    self.touch(&b.used);
                    return Ok(());
                }
            }
        }
        self.dev.read(daddr, buf)?;
        // what the device holds is verified; a block the cache covers was verified when it was
        // read (or made in core, its CRC not yet stamped)
        let n = (buf.len() / BB) as u64;
        let cached = self.bufs.range(daddr.saturating_sub(MAX_BUF_BB)..daddr.saturating_add(n)).any(|(d, b)| !b.cancelled && d + b.len_bb as u64 > daddr);
        if !cached && self.wr_break & WR_BREAK_NOREADVERIFY == 0 {
            self.check_meta(daddr, buf, false)?;
        }
        for (i, c) in buf.chunks_mut(BB).enumerate() {
            let s = daddr + i as u64;
            // every cached buffer that covers the sector (a cancelled one is dead: the device
            // holds what the block is now)
            for (d, b) in self.bufs.range(s.saturating_sub(MAX_BUF_BB)..=s) {
                if !b.cancelled && s < *d + b.len_bb as u64 {
                    let o = (s - *d) as usize * BB;
                    c.copy_from_slice(&b.data[o..o + c.len()]);
                }
            }
        }
        Ok(())
    }

    /// The sector at `daddr` from the cache when a live one-sector buffer holds it (the AG headers).
    pub(crate) fn cached_sector(&self, daddr: u64, out: &mut [u8; BB]) -> bool {
        match self.bufs.get(&daddr) {
            Some(b) if !b.cancelled && b.len_bb == 1 => {
                out.copy_from_slice(&b.data[..BB]);
                true
            }
            _ => false,
        }
    }

    /// Record that `off..off+len` of the buffer was modified by `tp`.
    pub fn log_buf(&mut self, tp: &mut Txn, daddr: u64, off: usize, len: usize) -> Result<()> {
        self.check()?;
        let b = self.bufs.get(&daddr).ok_or(LogError::Corrupt("log_buf: not read"))?;
        if off + len > b.data.len() || len == 0 {
            return Err(LogError::Corrupt("log_buf range"));
        }
        try_push(tp.bufs.entry(daddr).or_default(), (off, len))
    }

    /// (daddr, len in basic blocks, byte offset) of the inode cluster buffer holding `ino`.
    pub fn inode_cluster(&self, ino: u64) -> (u64, u32, u32) {
        let sb = &self.sb;
        let cl_blocks = cluster_blocks(sb);
        let agno = sb.ino_agno(ino);
        let agbno = sb.ino_agbno(ino);
        let base = agbno - agbno % cl_blocks;
        let daddr = sb.agb_daddr(agno, base);
        let off = (agbno - base) * sb.blocksize + sb.ino_slot(ino) * sb.inodesize as u32;
        (daddr, cl_blocks * sb.blocksize / BB as u32, off)
    }

    /// The in-core copy of inode `ino` in its disk (big endian) form, held by `tp` until it
    /// commits or cancels (see `buf_get`).
    pub fn inode_mut(&mut self, tp: &mut Txn, ino: u64) -> Result<&mut [u8]> {
        self.check()?;
        if !self.inodes.contains_key(&ino) {
            let (daddr, len, off) = self.inode_cluster(ino);
            let isz = self.sb.inodesize as usize;
            let raw = {
                let b = self.buf_load(daddr, len, BLFT_DINO)?;
                let src = b.data.get(off as usize..off as usize + isz).ok_or(LogError::Corrupt("inode: outside its cluster"))?;
                let mut v: Vec<u8> = Vec::new();
                v.try_reserve_exact(isz).map_err(|_| LogError::NoMemory)?;
                v.extend_from_slice(src);
                v
            };
            check_dinode_home(&raw, ino, &self.sb.block_uuid())?;
            self.sweep_cache();
            let used = self.new_entry();
            self.inodes.insert(ino, CInode { raw, used });
        }
        self.hold(tp, Key::Inode(ino))?;
        let now = self.now();
        let i = self.inodes.get_mut(&ino).ok_or(LogError::Corrupt("inode cache"))?;
        *i.used.get_mut() = now;
        Ok(&mut i.raw[..])
    }

    /// The inode as the cache sees it now (a copy of its disk-form bytes), without holding it.
    pub fn inode_view(&self, ino: u64) -> Result<Vec<u8>> {
        // a clean transaction was dropped and the log has not undone its in-core change yet
        if self.sh.dropped.load(AtOrd::Acquire) && self.wr_break & (WR_BREAK_NORESTORE | WR_BREAK_NOHANDBACK) == 0 {
            if let Some(s) = self.open.values().filter(|o| o.gone.load(AtOrd::Acquire)).find_map(|o| o.snaps.get(&ino)) {
                return try_bytes(s);
            }
        }
        if let Some(i) = self.inodes.get(&ino) {
            self.touch(&i.used);
            return try_bytes(i);
        }
        let (daddr, len, off) = self.inode_cluster(ino);
        let mut b: Vec<u8> = Vec::new();
        b.try_reserve_exact(len as usize * BB).map_err(|_| LogError::NoMemory)?;
        b.resize(len as usize * BB, 0);
        self.read_cached(daddr, &mut b)?;
        let isz = self.sb.inodesize as usize;
        let v = try_bytes(b.get(off as usize..off as usize + isz).ok_or(LogError::Corrupt("inode: outside its cluster"))?)?;
        check_dinode_home(&v, ino, &self.sb.block_uuid())?;
        Ok(v)
    }

    /// Like `log_inode`, and also log the data fork's extent list (format must be extents).
    pub fn log_inode_fork(&mut self, tp: &mut Txn, ino: u64) -> Result<()> {
        self.log_inode(tp, ino)?;
        let fmt = self.inodes.get(&ino).map_or(0, |i| i[5]);
        if fmt != 2 && fmt != 3 {
            return Err(LogError::Unsupported("fork logging needs the extents or btree format"));
        }
        tp.forks.insert(ino);
        self.fork_dirty.insert(ino);
        Ok(())
    }

    /// Like `log_inode`, and also log the data fork bytes of a local-format inode (a short-form
    /// directory; di_size bytes of the fork).
    pub fn log_inode_local(&mut self, tp: &mut Txn, ino: u64) -> Result<()> {
        self.log_inode(tp, ino)?;
        // format 0 (a device number, logged in the item header) is accepted too (lane xfsw6)
        if !matches!(self.inodes.get(&ino).map_or(9, |i| i[5]), 0 | 1) {
            return Err(LogError::Unsupported("local fork logging needs the local format"));
        }
        tp.forks.insert(ino);
        self.fork_dirty.insert(ino);
        Ok(())
    }

    /// Like `log_inode`, and also log the attribute fork (short form bytes or extent list; lane
    /// xfsattr1). With no attribute fork (forkoff 0) only the core is logged.
    pub fn log_inode_afork(&mut self, tp: &mut Txn, ino: u64) -> Result<()> {
        self.log_inode(tp, ino)?;
        if self.attr_brk & ATTR_BREAK_NO_AFORK == 0 {
            self.afork_dirty.insert(ino);
        }
        Ok(())
    }

    pub fn log_inode(&mut self, tp: &mut Txn, ino: u64) -> Result<()> {
        self.check()?;
        if !self.inodes.contains_key(&ino) {
            return Err(LogError::Corrupt("log_inode: not read"));
        }
        tp.inodes.insert(ino);
        Ok(())
    }

    // ---- inode chunks and unlinked lists (lane xfsinode) ----

    /// A random 32 bit value (the generation of a new inode chunk).
    pub fn rand32(&mut self) -> u32 {
        self.next_rand()
    }

    /// Put a buffer into the cache with contents made in core (a new inode cluster): held by `tp`,
    /// in the CIL at commit without contents, so it only has to reach the disk (see `Buf::ordered`).
    pub fn buf_init(&mut self, tp: &mut Txn, daddr: u64, len_bb: u32, tag: u16, data: Vec<u8>) -> Result<()> {
        self.check()?;
        if data.len() != len_bb as usize * BB {
            return Err(LogError::Corrupt("buf_init length"));
        }
        self.buf_evict(daddr, len_bb)?;
        self.sweep_cache();
        let words = (data.len() / BLF_CHUNK + 31) / 32;
        let map = try_words(words)?;
        let used = self.new_entry();
        self.bufs.insert(daddr, Buf { len_bb, data, flags: tag << BLF_TYPE_SHIFT, map, cancelled: false, ordered: true, used });
        self.hold(tp, Key::Buf(daddr))?;
        tp.bufs.remove(&daddr);
        tp.invals.remove(&daddr);
        tp.ordered.insert(daddr);
        Ok(())
    }

    /// Log the creation of `count` inodes of `isize` bytes in `length` blocks at (`agno`, `agbno`)
    /// with generation `gen` (the ICREATE item).
    pub fn log_icreate(&mut self, tp: &mut Txn, agno: u32, agbno: u32, count: u32, length: u32, gen: u32) -> Result<()> {
        let mut r = try_zeroed(28)?;
        r[0..2].copy_from_slice(&LI_ICREATE.to_le_bytes());
        r[2..4].copy_from_slice(&1u16.to_le_bytes());
        r[4..8].copy_from_slice(&agno.to_be_bytes());
        r[8..12].copy_from_slice(&agbno.to_be_bytes());
        r[12..16].copy_from_slice(&count.to_be_bytes());
        r[16..20].copy_from_slice(&(self.sb.inodesize as u32).to_be_bytes());
        r[20..24].copy_from_slice(&length.to_be_bytes());
        r[24..28].copy_from_slice(&gen.to_be_bytes());
        let id = self.new_intent_id();
        self.log_raw(tp, Key::Icreate(id), try_one(r)?)
    }

    /// Set the unlinked-list pointer (di_next_unlinked) of `ino` to `val`: in the in-core inode
    /// (logged with the inode) and in the cluster buffer, whose dirty chunk is logged as an inode
    /// buffer item (recovery copies only the pointer fields out of those).
    pub fn log_inode_unlinked(&mut self, tp: &mut Txn, ino: u64, val: u32) -> Result<()> {
        let (daddr, len, off) = self.inode_cluster(ino);
        let isz = self.sb.inodesize as usize;
        self.inode_mut(tp, ino)?[96..100].copy_from_slice(&val.to_be_bytes());
        self.log_inode(tp, ino)?;
        if self.ino_break == 3 {
            return Ok(());
        }
        let b = self.buf_get(tp, daddr, len, BLFT_DINO)?;
        b.get_mut(off as usize + 96..off as usize + 100).ok_or(LogError::Corrupt("inode: outside its cluster"))?.copy_from_slice(&val.to_be_bytes());
        // the buffer can go home before the inode does (the inode changed again meanwhile): the
        // inode inside it must verify on its own, as Linux leaves it
        if let Some(i) = b.get_mut(off as usize..off as usize + isz) {
            update_cksum(i, DINODE_CRC_OFF);
        }
        self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("buffer cache"))?.flags |= BLF_INODE_BUF;
        self.log_buf(tp, daddr, off as usize + 96, 4)
    }

    /// The unlinked-list pointer of `ino` as the cache sees it.
    pub fn inode_next_unlinked(&mut self, ino: u64) -> Result<u32> {
        self.check()?;
        if let Some(ip) = self.inodes.get(&ino) {
            return Ok(be32(ip, 96));
        }
        let (daddr, len, off) = self.inode_cluster(ino);
        let (isz, uuid) = (self.sb.inodesize as usize, self.sb.block_uuid());
        let b = self.buf_load(daddr, len, BLFT_DINO)?;
        let ip = b.data.get(off as usize..off as usize + isz).ok_or(LogError::Corrupt("inode: outside its cluster"))?;
        check_dinode_home(ip, ino, &uuid)?;
        Ok(be32(ip, 96))
    }

    /// Drop the in-core state of an inode whose chunk `tp` frees: no log item for it any more.
    /// (Its AIL entry stays until the free is durable; the push then writes nothing.)
    pub fn inode_forget(&mut self, tp: &mut Txn, ino: u64) {
        let k = Key::Inode(ino);
        tp.inodes.remove(&ino);
        tp.forks.remove(&ino);
        if let Some(o) = self.open.get_mut(&tp.id) {
            o.snaps.remove(&ino);
        }
        if self.cil.contains_key(&k) {
            tp.forgot.insert(ino);
        }
        self.inodes.remove(&ino);
        self.fork_dirty.remove(&ino);
        self.afork_dirty.remove(&ino);
    }

    // ---- commit ----

    fn format_buf(&self, daddr: u64) -> Result<CilEntry> {
        let b = self.bufs.get(&daddr).ok_or(LogError::Corrupt("format_buf: not cached"))?;
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let total = b.map.len() * 32;
        let mut i = 0;
        while i < total {
            if b.map[i / 32] >> (i % 32) & 1 == 1 {
                let s = i;
                while i < total && b.map[i / 32] >> (i % 32) & 1 == 1 {
                    i += 1;
                }
                try_push(&mut runs, (s, i - s))?;
            } else {
                i += 1;
            }
        }
        let mut f = try_with_cap(20 + 4 * b.map.len())?;
        f.extend_from_slice(&LI_BUF.to_le_bytes());
        f.extend_from_slice(&((1 + runs.len()) as u16).to_le_bytes());
        f.extend_from_slice(&b.flags.to_le_bytes());
        f.extend_from_slice(&(b.len_bb as u16).to_le_bytes());
        f.extend_from_slice(&daddr.to_le_bytes());
        f.extend_from_slice(&(b.map.len() as u32).to_le_bytes());
        for w in &b.map {
            f.extend_from_slice(&w.to_le_bytes());
        }
        let mut bytes = f.len();
        let mut regions = try_with_cap(1 + runs.len())?;
        regions.push(f);
        for (s, n) in runs {
            let lo = s * BLF_CHUNK;
            let hi = ((s + n) * BLF_CHUNK).min(b.data.len());
            bytes += hi.saturating_sub(lo);
            regions.push(try_bytes(b.data.get(lo..hi).ok_or(LogError::Corrupt("format_buf: dirty range"))?)?);
        }
        Ok(CilEntry { regions, bytes })
    }

    /// Cancel item of a freed buffer: the format region with BLF_CANCEL and an empty dirty map.
    fn format_cancel(&mut self, daddr: u64) -> Result<CilEntry> {
        let b = self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("format_cancel: not cached"))?;
        b.cancelled = true;
        b.map.iter_mut().for_each(|w| *w = 0);
        let mut f = try_with_cap(20 + 4 * b.map.len())?;
        f.extend_from_slice(&LI_BUF.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&(b.flags | BLF_CANCEL).to_le_bytes());
        f.extend_from_slice(&(b.len_bb as u16).to_le_bytes());
        f.extend_from_slice(&daddr.to_le_bytes());
        f.extend_from_slice(&(b.map.len() as u32).to_le_bytes());
        for w in &b.map {
            f.extend_from_slice(&w.to_le_bytes());
        }
        let bytes = f.len();
        let mut regions = try_with_cap(1)?;
        regions.push(f);
        Ok(CilEntry { bytes, regions })
    }

    fn format_inode(&self, ino: u64, fork: bool, afork: bool) -> Result<CilEntry> {
        let bad = LogError::Corrupt("inode: fork geometry does not fit");
        let (daddr, len, off) = self.inode_cluster(ino);
        let mut f = try_zeroed(56)?;
        f[0..2].copy_from_slice(&LI_INODE.to_le_bytes());
        f[2..4].copy_from_slice(&2u16.to_le_bytes());
        f[4..8].copy_from_slice(&ILOG_CORE.to_le_bytes());
        f[16..24].copy_from_slice(&ino.to_le_bytes());
        f[40..48].copy_from_slice(&daddr.to_le_bytes());
        f[48..52].copy_from_slice(&len.to_le_bytes());
        f[52..56].copy_from_slice(&off.to_le_bytes());
        let mut core = try_zeroed(DINODE_CORE_SIZE)?;
        let ip = self.inodes.get(&ino).ok_or(LogError::Corrupt("format_inode: not cached"))?;
        disk_core_to_log(ip, &mut core);
        let nr64 = be64(ip, 120) & xfs_core::inode::DIFLAG2_NREXT64 != 0;
        let n = if nr64 { be64(ip, 24) } else { be32(ip, 76) as u64 } as usize;
        let mut fields = ILOG_CORE;
        let mut dreg: Option<Vec<u8>> = None;
        let mut devno: Option<u32> = None;
        if fork && ip[5] == 3 {
            let forkoff = ip[82] as usize;
            let dsize = if forkoff != 0 { forkoff * 8 } else { ip.len() - DINODE_CORE_SIZE };
            let fk = ip.get(DINODE_CORE_SIZE..DINODE_CORE_SIZE + dsize).ok_or(bad.clone())?;
            let fb = bmbt_root_to_log(fk, ino, &self.sb.block_uuid())?.ok_or(bad.clone())?;
            fields |= ILOG_DBROOT;
            dreg = Some(fb);
        } else if fork && ip[5] == 1 {
            // local format (a short-form directory): the fork bytes in use (di_size of them)
            // padded to 4 bytes (the bytes after di_size are zero; the fork region of Linux's inode
            // item is rounded up as well)
            let forkoff = ip[82] as usize;
            let cap = if forkoff != 0 { forkoff * 8 } else { ip.len() - DINODE_CORE_SIZE };
            let sz = (be64(ip, 56) as usize).min(cap);
            dreg = Some(try_bytes(ip.get(DINODE_CORE_SIZE..DINODE_CORE_SIZE + ((sz + 3) & !3).min(cap)).ok_or(bad.clone())?)?);
            fields |= ILOG_DDATA;
        } else if fork && ip[5] == 0 {
            // device node: the number travels in the item header (ilfu_rdev, host order)
            devno = Some(be32(ip, DINODE_CORE_SIZE));
            fields |= ILOG_DEV;
        } else if fork && n > 0 {
            dreg = Some(try_bytes(ip.get(DINODE_CORE_SIZE..DINODE_CORE_SIZE.saturating_add(n.saturating_mul(16))).ok_or(bad.clone())?)?);
            fields |= ILOG_DEXT;
        }
        let mut areg: Option<Vec<u8>> = None;
        if afork && ip[82] != 0 {
            let a0 = DINODE_CORE_SIZE + ip[82] as usize * 8;
            let acap = ip.len().checked_sub(a0).ok_or(bad.clone())?;
            let an = if nr64 { be32(ip, 76) } else { be16(ip, 80) as u32 } as usize;
            match ip[83] {
                1 => {
                    // short form attributes: totsize bytes padded to 4
                    if acap < 2 {
                        return Err(bad);
                    }
                    let sz = (be16(ip, a0) as usize).min(acap);
                    areg = Some(try_bytes(ip.get(a0..a0 + ((sz + 3) & !3).min(acap)).ok_or(bad.clone())?)?);
                    fields |= ILOG_ADATA;
                }
                2 if an > 0 && an * 16 <= acap => {
                    areg = Some(try_bytes(ip.get(a0..a0 + 16 * an).ok_or(bad.clone())?)?);
                    fields |= ILOG_AEXT;
                }
                3 => {
                    areg = Some(bmbt_root_to_log(&ip[a0..], ino, &self.sb.block_uuid())?.ok_or(bad)?);
                    fields |= ILOG_ABROOT;
                }
                _ => {}
            }
        }
        let mut regions = try_with_cap(4)?;
        regions.push(f);
        regions.push(core);
        let mut size = 2u16;
        let mut asize = 0u16;
        let mut dsize = 0u16;
        if let Some(r) = dreg {
            dsize = r.len() as u16;
            regions.push(r);
            size += 1;
        }
        if let Some(r) = areg {
            asize = r.len() as u16;
            regions.push(r);
            size += 1;
        }
        regions[0][2..4].copy_from_slice(&size.to_le_bytes());
        regions[0][4..8].copy_from_slice(&fields.to_le_bytes());
        if let Some(d) = devno {
            regions[0][24..28].copy_from_slice(&d.to_le_bytes());
        }
        regions[0][8..10].copy_from_slice(&asize.to_le_bytes());
        regions[0][10..12].copy_from_slice(&dsize.to_le_bytes());
        Ok(CilEntry { bytes: regions.iter().map(|r| r.len()).sum(), regions })
    }

    fn cil_put(&mut self, key: Key, e: CilEntry) {
        if let Some(old) = self.cil.insert(key, CilEntry { regions: Vec::new(), bytes: 0 }) {
            self.cil_bytes -= old.bytes;
        }
        self.cil_bytes += e.bytes;
        self.cil.insert(key, e);
    }

    /// Move the transaction's items into the CIL (formatting the current contents), release the
    /// reservation. May push the CIL when it grows past an eighth of the log.
    pub fn trans_commit(&mut self, mut tp: Txn) -> Result<()> {
        self.check()?;
        tp.done = true;
        let cil_before = self.cil_bytes;
        // Phase 1 formats every item and can fail: nothing of the CIL has changed yet, so a
        // failure leaves no half-committed transaction (the transaction is dirty, the log shuts down).
        let mut items: Vec<(Key, CilEntry)> = Vec::new();
        let mut r = self.format_items(&mut tp, &mut items);
        if self.busy.try_reserve(tp.busy.len()).is_err() {
            r = Err(LogError::NoMemory);
        }
        if r.is_err() {
            self.close_tx(tp.id, false);
            return Err(self.shutdown("commit: an item failed to format"));
        }
        // Phase 2 cannot fail: no list grows past what was reserved. The map nodes (at most a few hundred bytes each)
        // are the only memory it takes; the kernel's nofail scope serves those (design orch/designs/xfslog-mem.md).
        self.busy.append(&mut tp.busy);
        for ino in core::mem::take(&mut tp.forgot) {
            if let Some(e) = self.cil.remove(&Key::Inode(ino)) {
                self.cil_bytes -= e.bytes;
            }
        }
        for (k, e) in items {
            if let Key::Inode(ino) = k {
                // committed: another open transaction that gives up must not bring back older contents
                if let Some(ip) = self.inodes.get(&ino) {
                    for (id, o) in self.open.iter_mut() {
                        if *id != tp.id {
                            if let Some(s) = o.snaps.get_mut(&ino) {
                                s.clone_from(ip);
                            }
                        }
                    }
                }
            }
            self.cil_put(k, e);
        }
        self.close_tx(tp.id, false);
        self.stats.commits += 1;
        // the reservation is a promise: a transaction that logged more than it reserved could
        // squeeze the log out of space for the unmount record
        if self.cil_bytes.saturating_sub(cil_before) as u64 > tp.res_bb * BB as u64 {
            return Err(self.shutdown("transaction exceeded its log reservation"));
        }
        if self.cil_bytes as u64 > self.space_limit_bb as u64 * BB as u64 / 8 {
            self.log_force()?;
        }
        Ok(())
    }

    fn format_items(&mut self, tp: &mut Txn, items: &mut Vec<(Key, CilEntry)>) -> Result<()> {
        for daddr in core::mem::take(&mut tp.ordered) {
            try_push(items, (Key::Buf(daddr), CilEntry { regions: Vec::new(), bytes: 0 }))?;
        }
        for (daddr, ranges) in core::mem::take(&mut tp.bufs) {
            let b = self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("commit: buffer not cached"))?;
            for (off, len) in ranges {
                for c in off / BLF_CHUNK..(off + len + BLF_CHUNK - 1) / BLF_CHUNK {
                    if let Some(w) = b.map.get_mut(c / 32) {
                        *w |= 1 << (c % 32);
                    }
                }
            }
            try_push(items, (Key::Buf(daddr), self.format_buf(daddr)?))?;
        }
        for daddr in core::mem::take(&mut tp.invals) {
            try_push(items, (Key::Buf(daddr), self.format_cancel(daddr)?))?;
        }
        for ino in core::mem::take(&mut tp.inodes) {
            try_push(items, (Key::Inode(ino), self.format_inode(ino, self.fork_dirty.contains(&ino), self.afork_dirty.contains(&ino))?))?;
        }
        for (k, regions) in core::mem::take(&mut tp.raw) {
            let bytes = regions.iter().map(|r| r.len()).sum();
            try_push(items, (k, CilEntry { regions, bytes }))?;
        }
        Ok(())
    }

    /// Cancel a transaction. A transaction that dirtied anything cannot be undone: shutdown.
    pub fn trans_cancel(&mut self, mut tp: Txn) -> Result<()> {
        tp.done = true;
        self.close_tx(tp.id, !tp.is_dirty());
        if tp.is_dirty() {
            return Err(self.shutdown("cancelled dirty transaction"));
        }
        Ok(())
    }

    // ---- iclog writer ----

    /// Split an op stream into records and hand each one to `emit(raw, data_len, nops)` as soon as it is full. The
    /// record is built in place in `raw` (the data starts at `BB`, the first block is the header's), so nothing
    /// but the one record buffer is needed whatever the size of the checkpoint (lane xfslogstream). `dry` only
    /// measures: nothing is copied, `emit` still sees every record's length. The cut points are exactly those of
    /// the old whole-checkpoint packer (the byte-identity test in tests/logbytes.rs holds this).
    fn pack_stream<'a>(
        ops: impl Iterator<Item = (u32, u8, u8, &'a [u8])>,
        cap: usize,
        raw: &mut [u8],
        dry: bool,
        emit: &mut dyn FnMut(&mut [u8], usize, u32) -> Result<()>,
    ) -> Result<()> {
        let mut len = 0usize;
        let mut n = 0u32;
        macro_rules! flush {
            () => {{
                emit(raw, len, n)?;
                len = 0;
                n = 0;
            }};
        }
        macro_rules! put {
            ($tid:expr, $l:expr, $client:expr, $flags:expr, $data:expr) => {{
                if !dry {
                    let o = BB + len;
                    raw[o..o + 4].copy_from_slice(&($tid as u32).to_be_bytes());
                    raw[o + 4..o + 8].copy_from_slice(&($l as u32).to_be_bytes());
                    raw[o + 8..o + 12].copy_from_slice(&[$client, $flags, 0, 0]);
                    raw[o + OP_HDR_LEN..o + OP_HDR_LEN + $data.len()].copy_from_slice($data);
                }
                len += OP_HDR_LEN + $data.len();
            }};
        }
        for (tid, client, flags, data) in ops {
            let mut rest = data;
            let mut first = true;
            loop {
                let room = cap - len;
                if room < OP_HDR_LEN + 1 && !(rest.is_empty() && room >= OP_HDR_LEN) {
                    flush!();
                    continue;
                }
                let avail = room - OP_HDR_LEN;
                let was = if first { 0 } else { OP_WAS_CONT };
                if rest.len() <= avail {
                    put!(tid, rest.len(), client, flags | was, rest);
                    n += 1;
                    break;
                }
                // A small region is never split across records: it may be the first region of a log
                // item, whose header Linux's recovery reads when it meets the item (a fragment of 1
                // byte there makes it read past the region: "bad number of regions"). Found by lane
                // xfsdir (4 KiB directory blocks over a 2 KiB iclog); Linux's own writer keeps item
                // headers whole.
                // The first region of an item can be long (an EFI with many extents) and its format
                // header must not start in a fragment of a few bytes either: below 32 bytes of room
                // a new record starts, whatever the region's size.
                if first && (data.len() <= UNSPLIT_BYTES || avail < 32) && len != 0 {
                    flush!();
                    continue;
                }
                // fill this record: the rest continues in the next
                put!(tid, avail, client, (flags & !(OP_START | OP_COMMIT)) | was | OP_CONTINUE, &rest[..avail]);
                n += 1;
                rest = &rest[avail..];
                first = false;
                flush!();
            }
        }
        if n > 0 {
            emit(raw, len, n)?;
        }
        Ok(())
    }

    /// Write one record at the head. Returns its LSN.
    fn write_record(&mut self, data: &[u8], nops: u32, preflush: bool, fua: bool) -> Result<u64> {
        let mut raw = core::mem::take(&mut self.recbuf);
        raw[BB..BB + data.len()].copy_from_slice(data);
        let r = self.write_raw(&mut raw, data.len(), nops, preflush, fua);
        self.recbuf = raw;
        r
    }

    /// Write the record whose data (`dlen` bytes) already lies in `raw[BB..]`; `raw` holds the header block and
    /// is rewritten here (header fields, cycle stamping, CRC), the padding is zeroed.
    fn write_raw(&mut self, raw: &mut [u8], dlen: usize, nops: u32, preflush: bool, fua: bool) -> Result<u64> {
        let len = round_up(dlen.max(1), BB);
        let nblk = len / BB;
        let total = 1 + nblk as u64;
        if total + self.used_bb() >= self.log_bb as u64 || total + self.used_bb() > self.space_limit_bb as u64 {
            return Err(self.shutdown("log overrun"));
        }
        let n = self.log_bb;
        let lsn = Pos { cycle: self.cycle, blk: self.blk }.lsn();
        raw[..BB].fill(0);
        raw[BB + dlen..(1 + nblk) * BB].fill(0);
        let raw = &mut raw[..(1 + nblk) * BB];
        // Header fields. derived layout: see RecHdr::parse.
        raw[0..4].copy_from_slice(&REC_MAGIC.to_be_bytes());
        raw[4..8].copy_from_slice(&self.cycle.to_be_bytes());
        raw[8..12].copy_from_slice(&2u32.to_be_bytes());
        raw[12..16].copy_from_slice(&(len as u32).to_be_bytes());
        raw[16..24].copy_from_slice(&lsn.to_be_bytes());
        raw[24..32].copy_from_slice(&self.tail.to_be_bytes());
        raw[36..40].copy_from_slice(&self.prev_blk.to_be_bytes());
        raw[40..44].copy_from_slice(&nops.to_be_bytes());
        raw[300..304].copy_from_slice(&FMT_LINUX_LE.to_be_bytes());
        raw[304..320].copy_from_slice(&self.uuid);
        raw[320..324].copy_from_slice(&(ICLOG_BYTES as u32).to_be_bytes());
        // Cycle stamping: the first word of every data block moves to h_cycle_data; the block
        // carries the cycle of where it lands (blocks that wrapped belong to the next cycle).
        for i in 0..nblk {
            let w = be32(&raw, BB + i * BB);
            raw[44 + 4 * i..48 + 4 * i].copy_from_slice(&w.to_be_bytes());
            let c = if self.blk as usize + 1 + i >= n as usize { self.cycle + 1 } else { self.cycle };
            raw[BB + i * BB..BB + i * BB + 4].copy_from_slice(&c.to_be_bytes());
        }
        let crc = cksum_parts(&raw[..REC_HDR_CRC_LEN], &raw[BB..], REC_CRC_OFF);
        raw[REC_CRC_OFF..REC_CRC_OFF + 4].copy_from_slice(&crc.to_le_bytes());
        // Device writes: split where the log wraps.
        let first = (n - self.blk) as usize;
        let r = if (total as usize) <= first {
            self.dev.write(self.log_start + self.blk as u64, raw, preflush, fua)
        } else {
            let a = self.dev.write(self.log_start + self.blk as u64, &raw[..first * BB], preflush, fua);
            match a {
                Ok(()) => self.dev.write(self.log_start, &raw[first * BB..], false, fua),
                e => e,
            }
        };
        self.io(r)?;
        if fua {
            self.stats.fua_writes += 1;
        }
        self.stats.records += 1;
        self.prev_blk = self.blk;
        let end = self.blk + total as u32;
        if end >= n {
            self.cycle += 1;
            self.blk = end - n;
        } else {
            self.blk = end;
        }
        self.last_sync = lsn;
        Ok(lsn)
    }

    /// Push the whole CIL as one checkpoint and make it durable. After it returns every item
    /// that was in the CIL is in the AIL at the checkpoint's LSN.
    pub fn log_force(&mut self) -> Result<()> {
        self.check()?;
        if self.cil.is_empty() {
            self.busy.clear();
            return Ok(());
        }
        let cil = core::mem::take(&mut self.cil);
        self.cil_bytes = 0;
        let tid = self.next_rand();
        let nregs: usize = cil.values().map(|e| e.regions.len()).sum();
        let mut th = [0u8; 16];
        th[0..4].copy_from_slice(&TRANS_MAGIC.to_le_bytes());
        th[4..8].copy_from_slice(&TRANS_CHECKPOINT.to_le_bytes());
        th[8..12].copy_from_slice(&tid.to_le_bytes());
        th[12..16].copy_from_slice(&(nregs as u32).to_le_bytes());
        // The checkpoint is streamed: a first, dry pass measures the records (the log must have room for all of
        // them before the first is written), the second builds and writes them one at a time in the one record
        // buffer. No allocation depends on the size of the CIL.
        let ops = || {
            core::iter::once((tid, CLIENT_TRANS, OP_START, &[][..]))
                .chain(core::iter::once((tid, CLIENT_TRANS, 0u8, &th[..])))
                .chain(cil.values().flat_map(|e| e.regions.iter().map(|r| (tid, CLIENT_TRANS, 0u8, &r[..]))))
                .chain(core::iter::once((tid, CLIENT_TRANS, OP_COMMIT, &[][..])))
        };
        let cap = self.iclog_bytes.clamp(64, ICLOG_BYTES);
        let mut raw = core::mem::take(&mut self.recbuf);
        let (mut need, mut nrecs) = (0u64, 0usize);
        let r = Self::pack_stream(ops(), cap, &mut raw, true, &mut |_, l, _| {
            need += 1 + round_up(l.max(1), BB) as u64 / BB as u64;
            nrecs += 1;
            Ok(())
        });
        if let Err(e) = r {
            self.recbuf = raw;
            return Err(e);
        }
        if need + self.used_bb() >= self.log_bb as u64 || need + self.used_bb() > self.space_limit_bb as u64 {
            self.recbuf = raw;
            return Err(self.shutdown("checkpoint does not fit the log"));
        }
        let last = nrecs - 1;
        let mut start_lsn = 0;
        let mut i = 0usize;
        let r = Self::pack_stream(ops(), cap, &mut raw, false, &mut |buf, l, n| {
            // First record: flush what the checkpoint depends on. Commit record: flush the
            // preceding records and itself FUA, so the commit is never durable before them.
            // Every 8th record also flushes: a volatile cache can then drop records only inside
            // the last 8 written, which is what the head search looks back over.
            let lsn = self.write_raw(buf, l, n, i == 0 || i == last || i % 8 == 0, i == last)?;
            if i == 0 {
                start_lsn = lsn;
            }
            i += 1;
            Ok(())
        });
        self.recbuf = raw;
        r?;
        self.stats.checkpoints += 1;
        // the checkpoint is durable (its last record is FUA, the first flushed): every free
        // committed before it can be handed out again
        self.busy.clear();
        for k in cil.keys().copied() {
            if matches!(k, Key::Done(_) | Key::Icreate(_)) {
                continue;
            }
            if let Key::Buf(d) = k {
                if self.ail.contains_key(&k) && self.bufs.get(&d).map_or(false, |b| b.ordered) {
                    // not home yet: keep the position of the checkpoint with the ICREATE item
                    continue;
                }
            }
            // The dirty-chunk map of a buffer item stays until its home write is flushed (AIL
            // push): a relog carries every chunk that is not on disk, so the tail may pass the
            // older checkpoint that held the earlier chunks.
            // Relogged items keep their place in the order by moving to the new LSN.
            self.ail.insert(k, start_lsn);
        }
        // A done item releases its intent from the AIL (the intent no longer pins the tail).
        for k in cil.keys() {
            if let Key::Done(id) = k {
                self.ail.remove(&Key::Intent(*id));
            }
        }
        Ok(())
    }

    // ---- AIL ----

    /// Verifier run before a buffer goes home: false = refuse (shutdown, nothing written).
    fn verify_home(&self, daddr: u64, b: &Buf) -> bool {
        self.verify_block(daddr, b.flags >> BLF_TYPE_SHIFT, &b.data)
    }

    /// The type check of a metadata block of buffer type `tag` at `daddr`.
    fn verify_block(&self, daddr: u64, tag: u16, data: &[u8]) -> bool {
        match tag {
            BLFT_SB => be32(&data, 0) == SB_MAGIC,
            BLFT_DINO => {
                let isz = self.sb.inodesize as usize;
                data.chunks(isz).all(|i| i.len() == isz && be16(i, 0) == DINODE_MAGIC)
            }
            BLFT_AGF => be32(&data, 0) == AGF_MAGIC && be32(&data, 4) == 1 && self.crc_ok(data),
            BLFT_AGFL => be32(&data, 0) == AGFL_MAGIC && self.crc_ok(data),
            BLFT_BTREE => {
                let d = data;
                let m = be32(d, 0);
                let t = [Tree::Bno, Tree::Cnt, Tree::Rmap].into_iter().find(|t| t.magic() == m);
                let t = match t {
                    Some(t) => t,
                    None if m == Tree::Ino.magic() || m == Tree::Fino.magic() || m == Tree::Refc.magic() => {
                        let bs = self.sb.blocksize as usize;
                        let (lvl, n) = (be16(d, H_LEVEL) as usize, be16(d, H_NUMRECS) as usize);
                        let t = [Tree::Ino, Tree::Fino].into_iter().find(|t| t.magic() == m).unwrap_or(Tree::Refc);
                        let max = if lvl == 0 { t.max_leaf(bs) } else { t.max_node(bs) };
                        return lvl < 12 && n <= max && d.len() == bs && be64(d, H_BLKNO) == daddr && self.crc_ok(data);
                    }
                    // a file's extent btree block (long format header): magic and CRC only
                    None => return m == xfs_core::btree::MAGIC_BMBT && self.crc_ok(data),
                };
                let bs = self.sb.blocksize as usize;
                let (lvl, n) = (be16(d, H_LEVEL) as usize, be16(d, H_NUMRECS) as usize);
                let max = if lvl == 0 { t.max_leaf(bs) } else { t.max_node(bs) };
                lvl < 12 && n <= max && d.len() == bs && be64(d, H_BLKNO) == daddr && self.crc_ok(data)
            }
            _ if self.wr_break & WR_BREAK_NOVERIFY != 0 => true,
            // AGI sector: magic, version 1, its own AG number, CRC
            BLFT_AGI => {
                let d = data;
                d.len() == 512
                    && be32(d, 0) == AGI_MAGIC
                    && be32(d, 4) == 1
                    && be32(d, 8) < self.sb.agcount
                    && self.sb.agb_daddr(be32(d, 8), 0) + 2 == daddr
                    && self.crc_ok_strict(data)
            }
            // directory blocks: one filesystem block; data, block and free blocks carry their
            // address at 8 (short header), leaf and node blocks after the 12-byte sibling/magic
            // area at 16; CRC in both
            BLFT_DIR_BLOCK | BLFT_DIR_DATA | BLFT_DIR_FREE | BLFT_DIR_LEAF1 | BLFT_DIR_LEAFN | BLFT_DA_NODE => {
                let d = data;
                if d.len() != self.sb.blocksize as usize || d.len() < 64 {
                    return false;
                }
                let m = be32(d, 0);
                let lm = be16(d, 8);
                let ok = match m {
                    DIR3_BLOCK_MAGIC | DIR3_DATA_MAGIC | DIR3_FREE_MAGIC => be64(d, 8) == daddr,
                    _ => matches!(lm, DIR3_LEAF1_MAGIC | DIR3_LEAFN_MAGIC | DA3_NODE_MAGIC) && be64(d, 16) == daddr,
                };
                ok && self.crc_ok_strict(data)
            }
            // attribute leaf block
            BLFT_ATTR_LEAF => {
                let d = data;
                d.len() == self.sb.blocksize as usize
                    && d.len() >= 64
                    && be16(d, 8) == ATTR3_LEAF_MAGIC
                    && be64(d, 16) == daddr
                    && self.crc_ok_strict(data)
            }
            // remote attribute value and remote symlink blocks: header magic, CRC; the address
            // field of both sits at 40 of the 56-byte header
            BLFT_ATTR_RMT | BLFT_SYMLINK => {
                let d = data;
                d.len() >= 56 && d.len() % BB == 0 && {
                    let m = be32(d, 0);
                    let magic_ok = if tag == BLFT_ATTR_RMT { m == ATTR_RMT_MAGIC } else { m == SYMLINK_RMT_MAGIC };
                    magic_ok && be64(d, 40) == daddr && self.crc_ok_strict(data)
                }
            }
            _ => true,
        }
    }

    /// Linux's read verifiers: a block that comes from the device must be what its type says
    /// (magic, CRC, own address, filesystem uuid), else EUCLEAN and nothing is written: the home
    /// write recomputes the checksum, so damage taken in unverified would be written back valid.
    fn verify_read(&self, daddr: u64, tag: u16, d: &[u8]) -> Result<()> {
        if self.wr_break & WR_BREAK_NOREADVERIFY != 0 {
            return Ok(());
        }
        if tag == BLFT_DINO {
            // as Linux's cluster verifier: every slot is a v3 inode. The checksum is per inode and
            // checked where an inode is taken out (`check_dinode_home`): one damaged inode must not
            // take its neighbours down, and a cluster goes home with the bytes it was read with.
            let isz = self.sb.inodesize as usize;
            let ok = isz != 0 && d.len() % isz == 0 && d.chunks(isz).all(|i| be16(i, 0) == DINODE_MAGIC && i[4] == 3);
            return if ok { Ok(()) } else { Err(LogError::Corrupt("inode cluster failed verification on read")) };
        }
        let typed = matches!(
            tag,
            BLFT_SB | BLFT_AGF | BLFT_AGFL | BLFT_AGI | BLFT_BTREE | BLFT_DIR_BLOCK | BLFT_DIR_DATA | BLFT_DIR_FREE | BLFT_DIR_LEAF1 | BLFT_DIR_LEAFN | BLFT_DA_NODE
                | BLFT_ATTR_LEAF | BLFT_ATTR_RMT | BLFT_SYMLINK
        );
        if !typed {
            // no verifier, no read
            return Err(LogError::Corrupt("read of a buffer of unknown type"));
        }
        if tag == BLFT_SB {
            return if be32(d, 0) == SB_MAGIC && self.crc_ok_strict(d) { Ok(()) } else { Err(LogError::Corrupt("superblock failed verification on read")) };
        }
        if !self.verify_block(daddr, tag, d) {
            return Err(LogError::Corrupt("block failed verification on read"));
        }
        self.check_meta(daddr, d, true)
    }

    /// A metadata block recognised by its magic: CRC, own block address and filesystem uuid.
    /// An unrecognised block passes when `strict` is false (the caller's parser refuses it).
    fn check_meta(&self, daddr: u64, d: &[u8], strict: bool) -> Result<()> {
        let bad = || LogError::Corrupt("block failed verification on read");
        let (Some(co), Some((bo, uo))) = (crc_off(d), id_offs(d, false)) else {
            return if strict { Err(bad()) } else { Ok(()) };
        };
        // the superblock's uuid is the mount gate's business
        let uo = (be32(d, 0) != SB_MAGIC).then_some(uo);
        if let m @ (AGF_MAGIC | AGI_MAGIC | AGFL_MAGIC) = be32(d, 0) {
            // an AG header names its AG, not its address
            let (seq, sec) = match m {
                AGF_MAGIC => (8, 1),
                AGI_MAGIC => (8, 2),
                _ => (4, 3),
            };
            let ag = be32(d, seq);
            if ag >= self.sb.agcount || self.sb.agb_daddr(ag, 0) + sec != daddr {
                return Err(bad());
            }
        }
        if !xfs_core::crc::verify_cksum(d, co) {
            return Err(bad());
        }
        if let Some(o) = bo {
            if d.len() < o + 8 || be64(d, o) != daddr {
                return Err(bad());
            }
        }
        if let Some(o) = uo {
            if d.len() < o + 16 || d[o..o + 16] != self.sb.block_uuid()[..] {
                return Err(bad());
            }
        }
        // A block stamped ahead of the log would win every comparison at
        // recovery, and the changes logged now would be dropped (Linux refuses it too). All ones: written outside the log.
        if let Some(o) = lsn_off(d).filter(|_| be32(d, 0) != SB_MAGIC) {
            let l = be64(d, o);
            if l != u64::MAX && l > (Pos { cycle: self.cycle, blk: self.blk }).lsn() {
                return Err(LogError::Corrupt("block is stamped ahead of the log"));
            }
        }
        Ok(())
    }

    /// The CRC of a self-describing block verifies; a block with no known CRC field is refused.
    fn crc_ok_strict(&self, data: &[u8]) -> bool {
        crc_off(data).map_or(false, |o| xfs_core::crc::verify_cksum(data, o))
    }

    fn crc_ok(&self, data: &[u8]) -> bool {
        crc_off(data).map_or(true, |o| xfs_core::crc::verify_cksum(data, o))
    }

    /// An item may go home when no running transaction holds it and the CIL does not carry a
    /// newer committed state of it (an inode also needs its cluster buffer free of both).
    fn pushable(&self, k: &Key) -> bool {
        let free = |k: &Key| !self.cil.contains_key(k) && !self.held.contains_key(k);
        match k {
            Key::Inode(ino) => free(k) && free(&Key::Buf(self.inode_cluster(*ino).0)),
            Key::Buf(_) => free(k),
            Key::Intent(_) | Key::Done(_) | Key::Icreate(_) => false,
        }
    }

    fn tail_target(&self) -> u64 {
        self.ail.values().copied().min().unwrap_or(self.last_sync)
    }

    /// Write home every AIL item with LSN <= `upto` that is not pinned by the CIL, FLUSH, then
    /// drop them from the AIL and move the tail.
    pub fn ail_push(&mut self, upto: u64) -> Result<()> {
        self.check()?;
        // In batches: a list of every pushable item grew with the AIL (24 bytes each). Each batch is the AIL_BATCH items
        // with the lowest (LSN, key) that are not pinned, written home and flushed before they leave the AIL, so the
        // order and the guarantees are those of one big push; with at most AIL_BATCH items there is exactly one batch.
        let mut items: Vec<(u64, Key)> = Vec::new();
        items.try_reserve_exact(AIL_BATCH).map_err(|_| LogError::NoMemory)?;
        let mut pushed = false;
        loop {
            items.clear();
            for (k, l) in self.ail.iter() {
                if *l <= upto && self.pushable(k) {
                    let at = items.partition_point(|x| *x < (*l, *k));
                    if at < AIL_BATCH {
                        if items.len() == AIL_BATCH {
                            items.pop();
                        }
                        items.insert(at, (*l, *k));
                    }
                }
            }
            if items.is_empty() {
                return Ok(());
            }
            self.ail_push_batch(&items)?;
            if !pushed {
                pushed = true;
                self.stats.ail_pushes += 1;
            }
            if items.len() < AIL_BATCH {
                return Ok(());
            }
        }
    }

    fn ail_push_batch(&mut self, items: &[(u64, Key)]) -> Result<()> {
        // Inodes first: fold each into its cluster buffer, which then needs a write.
        let mut dirty_bufs: BTreeMap<u64, u64> = BTreeMap::new(); // daddr -> lsn to stamp
        for &(ref lsn, ref k) in items {
            match *k {
                Key::Inode(ino) => {
                    if !self.inodes.contains_key(&ino) {
                        // the inode was freed with its chunk: nothing to write home
                        continue;
                    }
                    let (daddr, len, off) = self.inode_cluster(ino);
                    let isz = self.sb.inodesize as usize;
                    if !self.inodes.get(&ino).is_some_and(|ip| be16(ip, 0) == DINODE_MAGIC && ip.len() == isz) {
                        return Err(self.shutdown("inode failed verification before home write"));
                    }
                    let sweep = self.wr_break & WR_BREAK_PUSHSWEEP != 0;
                    self.buf_load_opt(daddr, len, BLFT_DINO, sweep)?;
                    let b = self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("buffer cache"))?;
                    let ip = self.inodes.get(&ino).ok_or(LogError::Corrupt("ail: inode not cached"))?;
                    let slot = b.data.get_mut(off as usize..off as usize + isz).ok_or(LogError::Corrupt("inode: outside its cluster"))?;
                    slot.copy_from_slice(ip);
                    slot[112..120].copy_from_slice(&lsn.to_be_bytes());
                    update_cksum(slot, DINODE_CRC_OFF);
                    dirty_bufs.entry(daddr).or_insert(0);
                }
                Key::Buf(d) => {
                    // a cancelled buffer, or one dropped when its blocks were reused, goes nowhere
                    if self.bufs.get(&d).map_or(true, |b| b.cancelled) {
                        continue;
                    }
                    let e = dirty_bufs.entry(d).or_insert(0);
                    *e = (*e).max(*lsn);
                }
                Key::Intent(_) | Key::Done(_) | Key::Icreate(_) => {}
            }
        }
        for (daddr, lsn) in dirty_bufs {
            let b = self.bufs.get_mut(&daddr).ok_or(LogError::Corrupt("ail: buffer not cached"))?;
            if lsn != 0 {
                if let Some(o) = lsn_off(&b.data) {
                    b.data[o..o + 8].copy_from_slice(&lsn.to_be_bytes());
                }
                if let Some(o) = crc_off(&b.data) {
                    update_cksum(&mut b.data, o);
                }
            }
            let b = self.bufs.get(&daddr).ok_or(LogError::Corrupt("ail: buffer not cached"))?;
            if !self.verify_home(daddr, b) {
                return Err(self.shutdown("buffer failed verification before home write"));
            }
            let r = self.dev.write(daddr, &b.data, false, false);
            self.io(r)?;
            self.stats.home_writes += 1;
        }
        let r = self.dev.flush();
        self.io(r)?;
        self.stats.flushes += 1;
        for (_, k) in items {
            self.ail.remove(k);
            if let Key::Inode(i) = k {
                self.fork_dirty.remove(i);
                self.afork_dirty.remove(i);
            }
            if let Key::Buf(d) = k {
                if self.bufs.get(d).map_or(false, |b| b.cancelled) {
                    self.bufs.remove(d);
                    continue;
                }
            }
            // Home and flushed: the buffer's logged chunks no longer need to ride along.
            if let Key::Buf(d) = k {
                if let Some(b) = self.bufs.get_mut(d) {
                    b.map.iter_mut().for_each(|w| *w = 0);
                    b.ordered = false;
                }
            }
        }
        let t = self.tail_target();
        if t > self.tail {
            self.tail = t;
        }
        Ok(())
    }

    pub fn ail_push_all(&mut self) -> Result<()> {
        self.ail_push(u64::MAX)
    }

    // ---- covering and unmount ----

    /// Log covering: with everything pushed home, log the superblock twice more (with the AIL
    /// drained after each), so the only records at and after the tail are dummy ones.
    pub fn cover(&mut self) -> Result<()> {
        self.check()?;
        self.log_force()?;
        self.refuse_intents()?;
        self.ail_push_all()?;
        for _ in 0..2 {
            let mut tp = self.trans_alloc(512)?;
            self.buf_get(&mut tp, 0, 1, BLFT_SB)?;
            self.log_buf(&mut tp, 0, 0, 3 * BLF_CHUNK)?;
            self.trans_commit(tp)?;
            self.log_force()?;
            self.ail_push_all()?;
        }
        self.stats.covers += 1;
        Ok(())
    }

    /// An intent without its done item must reach recovery: a clean log would hide it.
    fn refuse_intents(&mut self) -> Result<()> {
        if self.ail.keys().any(|k| matches!(k, Key::Intent(_))) || self.cil.keys().any(|k| matches!(k, Key::Intent(_))) {
            return Err(self.shutdown("unfinished intents at unmount"));
        }
        Ok(())
    }

    fn write_unmount_record(&mut self) -> Result<()> {
        let tid = self.next_rand();
        let mut d = try_with_cap(20)?;
        put_op(&mut d, tid, 0, CLIENT_LOG, OP_UNMOUNT);
        d.extend_from_slice(&UNMOUNT_MAGIC.to_le_bytes());
        d.extend_from_slice(&[0u8; 6]);
        self.write_record(&d, 1, true, true)?;
        Ok(())
    }

    /// Bring the lazy superblock counters (icount, ifree, fdblocks) in line with the AG headers,
    /// which carry the exact values: with lazy-count Linux trusts the superblock counters after a
    /// clean unmount. Logs the superblock when a counter changes.
    pub fn sync_sb_counters(&mut self) -> Result<()> {
        self.check()?;
        let (mut icount, mut ifree, mut fdblocks) = (0u64, 0u64, 0u64);
        for ag in 0..self.sb.agcount {
            let base = self.sb.agb_daddr(ag, 0);
            let agf = copy_sector(self.buf_load(base + 1, 1, BLFT_AGF)?);
            let agi = copy_sector(self.buf_load(base + 2, 1, BLFT_AGI)?);
            if be32(&agf, 0) != AGF_MAGIC || be32(&agi, 0) != AGI_MAGIC {
                return Err(self.shutdown("AG header magic at unmount"));
            }
            icount += be32(&agi, 16) as u64;
            ifree += be32(&agi, 28) as u64;
            fdblocks += be32(&agf, 52) as u64 + be32(&agf, 48) as u64 + be32(&agf, 60) as u64;
        }
        let cur = {
            let b = self.buf_load(0, 1, BLFT_SB)?;
            [be64(&b.data, 128), be64(&b.data, 136), be64(&b.data, 144)]
        };
        if cur == [icount, ifree, fdblocks] {
            return Ok(());
        }
        let mut tp = self.trans_alloc(512)?;
        let sbuf = self.buf_get(&mut tp, 0, 1, BLFT_SB)?;
        for (i, v) in [icount, ifree, fdblocks].iter().enumerate() {
            sbuf[128 + 8 * i..136 + 8 * i].copy_from_slice(&v.to_be_bytes());
        }
        self.log_buf(&mut tp, 0, 128, 24)?;
        self.trans_commit(tp)
    }

    /// Clean unmount: push, drain, cover, write the unmount record. The log is clean afterwards.
    pub fn unmount(&mut self) -> Result<()> {
        self.check()?;
        if self.reserved_bb != 0 {
            return Err(LogError::Corrupt("unmount with open transactions"));
        }
        self.log_force()?;
        self.refuse_intents()?;
        self.ail_push_all()?;
        self.sync_sb_counters()?;
        self.cover()?;
        self.write_unmount_record()?;
        self.unmounted = true;
        Ok(())
    }
}

/// Format a clean log for tests: every log block stamped (cycle `c` below `blk + 2`, `c - 1`
/// above, as a wrapped log looks) and one unmount record at `blk`. Used to start a run close
/// to the end of the log. `c` must be >= 2.
pub fn format_clean_log<D: LogDev>(dev: &mut D, sb: &Superblock, c: u32, blk: u32) -> Result<()> {
    let log = Log::new(&*dev, sb)?;
    let (start, n, uuid) = (log.start, log.blocks, log.uuid);
    if c < 2 || blk + 2 > n {
        return Err(LogError::BadRecord("format_clean_log args"));
    }
    let mut chunk = vec![0u8; BB * 256];
    let mut b = 0u32;
    while b < n {
        let cnt = (n - b).min(256);
        for i in 0..cnt {
            let cy = if b + i < blk + 2 { c } else { c - 1 };
            chunk[i as usize * BB..i as usize * BB + 4].copy_from_slice(&cy.to_be_bytes());
            chunk[i as usize * BB + 4..(i as usize + 1) * BB].fill(0);
        }
        dev.write(start + b as u64, &chunk[..cnt as usize * BB], false, false)?;
        b += cnt;
    }
    dev.flush()?;
    // Unmount record at blk (same bytes XLog::write_unmount_record produces).
    let lsn = Pos { cycle: c, blk }.lsn();
    let mut raw = vec![0u8; 2 * BB];
    let mut d = Vec::new();
    put_op(&mut d, 0x5a5a_0001, 0, CLIENT_LOG, OP_UNMOUNT);
    d.extend_from_slice(&UNMOUNT_MAGIC.to_le_bytes());
    d.extend_from_slice(&[0u8; 6]);
    raw[BB..BB + d.len()].copy_from_slice(&d);
    raw[0..4].copy_from_slice(&REC_MAGIC.to_be_bytes());
    raw[4..8].copy_from_slice(&c.to_be_bytes());
    raw[8..12].copy_from_slice(&2u32.to_be_bytes());
    raw[12..16].copy_from_slice(&(BB as u32).to_be_bytes());
    raw[16..24].copy_from_slice(&lsn.to_be_bytes());
    raw[24..32].copy_from_slice(&lsn.to_be_bytes());
    raw[36..40].copy_from_slice(&blk.to_be_bytes());
    raw[40..44].copy_from_slice(&1u32.to_be_bytes());
    raw[300..304].copy_from_slice(&FMT_LINUX_LE.to_be_bytes());
    raw[304..320].copy_from_slice(&uuid);
    raw[320..324].copy_from_slice(&(ICLOG_BYTES as u32).to_be_bytes());
    let w = be32(&raw, BB);
    raw[44..48].copy_from_slice(&w.to_be_bytes());
    raw[BB..BB + 4].copy_from_slice(&c.to_be_bytes());
    let mut cov = raw[..REC_HDR_CRC_LEN].to_vec();
    cov.extend_from_slice(&raw[BB..]);
    let crc = cksum(&cov, REC_CRC_OFF);
    raw[REC_CRC_OFF..REC_CRC_OFF + 4].copy_from_slice(&crc.to_le_bytes());
    dev.write(start + blk as u64, &raw, true, true)
}

fn be16(b: &[u8], o: usize) -> u16 {
    xfs_core::util::be16(b, o)
}

#[cfg(test)]
mod pack_tests {
    use super::*;

    struct Nul;
    impl BlockDev for Nul {
        fn read(&self, _daddr: u64, buf: &mut [u8]) -> Result<()> {
            buf.fill(0);
            Ok(())
        }
    }
    impl LogDev for Nul {
        fn write(&mut self, _d: u64, _b: &[u8], _p: bool, _f: bool) -> Result<()> {
            Ok(())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// The first region of a log item (its format header, which can be longer than UNSPLIT_BYTES for
    /// an EFI with many extents) must not be left as a fragment of a few bytes at the end of a
    /// record: recovery reads the header of the item from the first fragment.
    #[test]
    fn long_first_region_does_not_start_in_a_tiny_fragment() {
        let cap = 2048;
        for gap in 1..40usize {
            // a region that leaves `gap` bytes after its op header for the next op's data
            let a = vec![1u8; cap - OP_HDR_LEN - OP_HDR_LEN - gap];
            let big = vec![2u8; UNSPLIT_BYTES + 16 * 40];
            let ops: Vec<(u32, u8, u8, &[u8])> = vec![(7, CLIENT_TRANS, 0, &a), (7, CLIENT_TRANS, 0, &big)];
            let mut raw = vec![0u8; BB + cap];
            let mut recs: Vec<usize> = Vec::new();
            XLog::<Nul>::pack_stream(ops.iter().copied(), cap, &mut raw, false, &mut |_, l, _| {
                recs.push(l);
                Ok(())
            })
            .unwrap();
            // the second op's first piece is whole in the next record or at least 32 bytes in this one
            let tail = recs[0] - (OP_HDR_LEN + a.len());
            assert!(tail == 0 || tail >= OP_HDR_LEN + 32, "gap {}: the first region of an item starts with a fragment of {} bytes", gap, tail.saturating_sub(OP_HDR_LEN));
        }
    }
}
