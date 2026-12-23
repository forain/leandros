//! The writer: a mounted FAT12/16/32 or exFAT volume that can be changed, at the level of inodes.
//!
//! ORDER OF WRITES. There is no journal, so the order protects the volume when the stick is pulled or the power goes. Changes
//! collect in memory; a commit writes them in phases with a cache flush between two that are not empty:
//!   1. the dirty flag; chains and bitmap bits of new clusters. Nothing points at them yet. File data was written before.
//!   2. the link from the old last cluster of a grown file to the new ones; the source name of a rename that replaces a file.
//!   3. directory entries: new names, sizes, start clusters.
//!   4. removed names; after them the new end of a chain that was cut.
//!   5. freed clusters, FSInfo.
//! A cut leaves lost clusters, or a chain longer than its file, never a file that uses another one's clusters. The one exception
//! is a plain move to a name in another sector: the new name is written first, as Linux does, so for a moment both exist.
//! An entry with a long name that does not fit into one sector (more than 195 characters, or a full root directory) can lose the
//! long name in a cut; the file stays under its 8.3 name.
//! (FAT12 only: one entry in 341 lies in two sectors. They go out in one request, but a device that tears it leaves a wrong link.)
//! What a commit frees (clusters, directory slots, names) is not used again before it is through: an operation that needs it is
//! undone, the batch is committed, and it runs again (`NeedCommit`). Only file clusters that never were on the device are free
//! at once: no staged sector lies in them.
//!
//! DATA goes from the caller straight to the device (`map` tells where); only sizes and chains pass through here. `valid` is the
//! length up to which the device holds the file's own bytes; what lies between it and the size reads as zeros. exFAT stores
//! both. FAT cannot: until the gap is filled (`fill_gap`) or written, the entry on the device keeps the shorter length.
//!
//! The caller serialises everything (`&mut self`) and never holds user memory across a call.
use crate::dev::{BlockDev, BlockDevMut};
use crate::dirmap::{self, DEnt, DirMap, FreeSlots};
use crate::entry::*;
use crate::error::{Error, Result};
use crate::exfat::{set_checksum, ExfatVolume, EXFAT_DIR_CAP};
use crate::fat::{decode_short, short_checksum, FatType, FatVolume, FAT_DIR_CAP, FAT_MAX_FILE};
use crate::freemap::FreeMap;
use crate::shortname;
use crate::stage::*;
use crate::stream::*;
use crate::table::*;
use crate::time::{encode, exfat_time, fat_time, FatTime};
use crate::util::*;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

pub const ROOT: u64 = 1;
/// Inode numbers from here on are handed out by a counter: the number of the entry's position is taken by a file that moved.
const COUNTER_BASE: u64 = 1 << 39;
/// Entries of one directory, of all directories kept in memory, and the number of those.
const DIR_ENTS_MAX: usize = 1 << 20;
const DIRS_ENTS_TOTAL: usize = 200_000;
const DIRS_MAX: usize = 64;
/// Inodes kept.
const NODES_MAX: usize = 65_536;
/// Pieces of 12 bytes in the cluster maps of all inodes before maps are dropped (48 MiB), and in the map of one.
const RUNS_MAX: usize = 4 << 20;
const RUNS_FILE: usize = 4 << 20;
/// Smaller maps are not worth dropping: with NODES_MAX of them there is room for others.
const RUNS_FEW: usize = 16;
/// Clusters a FAT chain may be longer than its file before it counts as a loop.
const SURPLUS_MAX: u64 = 65_536;
const IO_BYTES: usize = 65_536;
const MAX_DEPTH: usize = 1024;

pub enum Vol<D: BlockDevMut> {
    Fat(FatVolume<Staged<D>>),
    Exfat(ExfatVolume<Staged<D>>),
}

macro_rules! vol {
    ($s:expr, $v:ident => $e:expr) => {
        match &$s.v {
            Vol::Fat($v) => $e,
            Vol::Exfat($v) => $e,
        }
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Show {
    /// 8.3-only names as their case bits say.
    #[default]
    Bits,
    Lower,
    Upper,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Config {
    /// Minutes the times stored on a FAT volume are east of UTC.
    pub time_offset: i32,
    pub show: Show,
    /// A new name that is all lower case per part is stored with case bits instead of long-name slots.
    pub case_bits: bool,
}

/// What the caller has to do after an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The entry shown as this name in that directory is gone or means another file now.
    Name(u64, Vec<u16>),
    /// The inode is gone; its number may be given to a new file.
    Gone(u64),
    /// Inodes were dropped from memory: forget all cached names and numbers.
    Forget,
}

struct Node {
    parent: u64,
    /// Device offset of the 8.3 entry (FAT) or File entry (exFAT); 0: the root, or an unlinked file.
    pos: u64,
    /// First slot in the parent and number of slots.
    slot: u32,
    n: u32,
    is_dir: bool,
    attr: u16,
    size: u64,
    valid: u64,
    /// The clusters; `None` until they are needed.
    ext: Option<ExtMap>,
    /// Start cluster and NoFatChain flag as the entry on the device has them.
    first: u32,
    nfc: bool,
    /// Clusters of `ext` (also when it was dropped, `drop_maps`) that the chain on the device has too. The rest was allocated since the last commit.
    dc: u32,
    /// The chain on the device goes on after cluster `dc`; its end is written with the next commit.
    cut: bool,
    short: Option<[u8; 11]>,
    /// Creation, modification, access time: ns since the epoch, rounded as the format stores them.
    ct: i64,
    mt: i64,
    at: i64,
    /// Open files and mappings.
    users: u32,
    dead: bool,
    /// (valid, size) at the last `next_gap`.
    seen: (u64, u64),
}

/// Attributes of an inode.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub is_dir: bool,
    pub attr: u16,
    pub size: u64,
    /// Clusters allocated, in bytes.
    pub alloc: u64,
    pub short: Option<[u8; 11]>,
    pub ct: i64,
    pub mt: i64,
    pub at: i64,
    pub nlink: u32,
    pub parent: u64,
}

/// One piece of a file: `len` bytes at device offset `dev`, or zeros.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seg {
    pub dev: Option<u64>,
    pub len: u64,
}

/// What a commit does for one inode.
struct Plan {
    ino: u64,
    /// Clusters `from..nc` get their FAT entries, `dc..nc` their bitmap bits.
    from: u32,
    nc: u32,
    dc: u32,
    chained: bool,
    link: bool,
    cut: bool,
    first: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Del {
    /// After the new entries.
    After,
    /// Before them.
    Before,
    /// In the same sector write as the new entry.
    With,
}

/// Fields of a new entry.
struct Tmpl {
    attr: u16,
    ct: i64,
    mt: i64,
    at: i64,
}

struct Placed {
    slot: u32,
    n: u32,
    pos: u64,
    short: Option<[u8; 11]>,
}

pub struct RwFs<D: BlockDevMut> {
    v: Vol<D>,
    cfg: Config,
    exfat: bool,
    cs: u64,
    count: u32,
    ss: usize,
    map: Option<FreeMap>,
    nodes: BTreeMap<u64, Node>,
    /// Entries whose inode number is not their position / 32, and those numbers.
    by_pos: BTreeMap<u64, u64>,
    moved: BTreeSet<u64>,
    next_no: u64,
    /// Drop unused inodes when there are more than this.
    node_cap: usize,
    /// Pieces read into cluster maps since they were last counted, on top of those counted, and the number to count again at.
    runs: usize,
    runs_max: usize,
    runs_cap: usize,
    dirs: BTreeMap<u64, DirMap>,
    stamp: u64,
    /// Unlinked files still in use.
    orphans: BTreeSet<u64>,
    /// FAT files whose size is above `valid`.
    gaps: BTreeSet<u64>,

    // the batch
    dirty: BTreeSet<u64>,
    /// Clusters freed on the device by the next commit (start, len) and their number; a removed directory's may be free there already.
    frees: Vec<(u32, u32)>,
    freed: u64,
    /// Clusters allocated in memory only.
    mem_only: u64,
    /// Entries (device offset) that were never on the device.
    fresh: BTreeSet<u64>,
    /// Slots (device offset) and names (folded, with their directory) whose removal is not on the device.
    del_slots: BTreeSet<u64>,
    del_names: BTreeSet<(u64, Vec<u16>)>,
    /// Slots to give to the directory maps after the commit. Like `del_names` by inode number, so without those of removed
    /// directories: the number may be another directory's before the commit.
    give: Vec<(u64, u32, u32)>,
    /// The batch moves a directory to another parent.
    dir_moved: bool,
    /// Something was written since the last flush.
    unflushed: bool,

    // the operation under way, for undoing it
    op_alloc: Vec<(u32, u32)>,
    op_grow: Vec<(u64, u32)>,
    op_dirs: Vec<u64>,

    io: Vec<u8>,
    /// The bitmap (exFAT) or the FAT copies.
    bitmap: Option<Region>,
    fat: Region,
    /// The volume was marked dirty when it was mounted: it stays so.
    was_dirty: bool,
    flag_set: bool,
    /// No more writes: the device failed or the volume is damaged.
    dead: bool,
    activity: u64,
    seen_activity: u64,
    events: Vec<Event>,
    /// Counts the moments at which clusters became free for other files.
    free_gen: u64,
}

const NS: i64 = 1_000_000_000;

impl<D: BlockDevMut> RwFs<D> {
    /// Open a volume for writing. `device_sector` as in the readers. Nothing is written before the first change.
    pub fn open(dev: D, device_sector: u32, exfat: bool, cfg: Config) -> Result<Self> {
        let mut st = Staged::new(dev);
        let mut b = [0u8; 512];
        if st.len_bytes() < 512 {
            return Err(Error::Short);
        }
        st.read_at(0, &mut b)?;
        // the unit of the copies is the volume's own sector; the volume parser checks the field again
        let bps = if exfat { 1u32.checked_shl(byte(&b, 108) as u32).unwrap_or(0) } else { u16le(&b, 11) as u32 };
        if !matches!(bps, 512 | 1024 | 2048 | 4096) {
            return Err(Error::BadField("bytes per sector"));
        }
        st.set_sector(bps);
        let (v, cs, count, bitmap, fat, was_dirty, root_first);
        if exfat {
            let x = ExfatVolume::open_on(st, device_sector)?;
            let g = x.geometry().clone();
            if g.num_fats != 1 {
                return Err(Error::Unsupported("writing with two FATs (TexFAT)"));
            }
            let bs = *x.bitmap();
            let Storage::Chain { start, nfc } = bs.storage else { return Err(Error::BadField("bitmap")) };
            let need = (g.cluster_count as u64).div_ceil(8);
            let n = need.div_ceil(g.cluster_size);
            if !nfc {
                // it is written as one piece
                let mut w = Walker::new(&x, start, false)?;
                while w.idx + 1 < n {
                    let c = w.cur;
                    if !w.advance(&x)? || w.cur != c + 1 {
                        return Err(Error::Unsupported("writing with a fragmented allocation bitmap"));
                    }
                }
            }
            check_cluster(&x, start)?;
            check_cluster(&x, u32::try_from(start as u64 + n - 1).map_err(|_| Error::BadField("bitmap"))?)?;
            bitmap = Some(Region { off: x.cluster_off(start)?, len: need.next_multiple_of(bps as u64), mirror: None });
            fat = Region { off: g.fat_off, len: g.fat_bytes, mirror: None };
            (cs, count, root_first, was_dirty) = (g.cluster_size, g.cluster_count, g.root_cluster, g.flags & 2 != 0);
            v = Vol::Exfat(x);
        } else {
            let x = FatVolume::open_on(st, device_sector)?;
            let g = x.geometry().clone();
            bitmap = None;
            fat = fat_region(&g, g.mirrored);
            was_dirty = byte(&b, if g.fat_type == FatType::Fat32 { 65 } else { 37 }) & 1 != 0;
            (cs, count, root_first) = (g.cluster_bytes(), g.cluster_count, g.root_cluster);
            v = Vol::Fat(x);
        }
        let mut s = RwFs {
            v,
            cfg,
            exfat,
            cs,
            count,
            ss: bps as usize,
            map: None,
            nodes: BTreeMap::new(),
            by_pos: BTreeMap::new(),
            moved: BTreeSet::new(),
            next_no: COUNTER_BASE,
            runs: 0,
            runs_max: RUNS_MAX,
            runs_cap: RUNS_MAX,
            node_cap: NODES_MAX,
            dirs: BTreeMap::new(),
            stamp: 0,
            orphans: BTreeSet::new(),
            gaps: BTreeSet::new(),
            dirty: BTreeSet::new(),
            frees: Vec::new(),
            freed: 0,
            mem_only: 0,
            fresh: BTreeSet::new(),
            del_slots: BTreeSet::new(),
            del_names: BTreeSet::new(),
            give: Vec::new(),
            dir_moved: false,
            unflushed: false,
            op_alloc: Vec::new(),
            op_grow: Vec::new(),
            op_dirs: Vec::new(),
            io: zeroed(IO_BYTES, IO_BYTES)?,
            bitmap,
            fat,
            was_dirty,
            flag_set: false,
            dead: false,
            activity: 0,
            seen_activity: 0,
            events: Vec::new(),
            free_gen: 0,
        };
        // Linux shows a FAT root at the epoch; exFAT's has no times either.
        let t = if exfat { 315_532_800 * NS } else { 0 };
        let root = Node {
            parent: ROOT,
            pos: 0,
            slot: 0,
            n: 0,
            is_dir: true,
            attr: ATTR_DIR,
            size: 0,
            valid: 0,
            ext: None,
            first: root_first,
            nfc: false,
            dc: 0,
            cut: false,
            short: None,
            ct: t,
            mt: t,
            at: t,
            users: 1,
            dead: false,
            seen: (0, 0),
        };
        s.nodes.insert(ROOT, root);
        s.load_ext(ROOT)?;
        Ok(s)
    }

    fn st(&self) -> &Staged<D> {
        vol!(self, v => v.dev())
    }
    /// The device.
    pub fn dev(&self) -> &D {
        self.st().raw()
    }
    pub fn cluster_size(&self) -> u64 {
        self.cs
    }
    pub fn cluster_count(&self) -> u32 {
        self.count
    }
    pub fn max_file(&self) -> u64 {
        if self.exfat { i64::MAX as u64 } else { FAT_MAX_FILE }
    }
    pub fn fat_type(&self) -> Option<FatType> {
        match &self.v {
            Vol::Fat(v) => Some(v.fat_type()),
            Vol::Exfat(_) => None,
        }
    }
    /// The volume was not unmounted cleanly the last time.
    pub fn was_dirty(&self) -> bool {
        self.was_dirty
    }
    /// Writing has stopped for good.
    pub fn is_dead(&self) -> bool {
        self.dead
    }
    /// Stop writing (the device is gone).
    pub fn kill_writes(&mut self) {
        self.dead = true;
    }
    /// Changes when clusters were given back: a read of file data that began before may have seen another file's.
    pub fn free_gen(&self) -> u64 {
        self.free_gen
    }
    /// The file has no name any more.
    pub fn is_unlinked(&self, ino: u64) -> bool {
        self.nodes.get(&ino).map_or(true, |n| n.dead)
    }
    /// Unmount: free the unlinked files whoever still uses them.
    pub fn drop_orphans(&mut self) {
        while let Some(i) = self.orphans.first().copied() {
            self.drop_node(i);
        }
    }
    pub fn take_events(&mut self) -> Vec<Event> {
        core::mem::take(&mut self.events)
    }
    fn node(&self, ino: u64) -> Result<&Node> {
        self.nodes.get(&ino).ok_or(Error::NotFound)
    }
    fn node_mut(&mut self, ino: u64) -> Result<&mut Node> {
        self.nodes.get_mut(&ino).ok_or(Error::NotFound)
    }
    fn clusters(&self, bytes: u64) -> Result<u32> {
        u32::try_from(bytes.div_ceil(self.cs)).ok().filter(|n| *n <= self.count).ok_or(Error::NoSpace)
    }

    // ── times ──────────────────────────────────────────────────────────────────────────────────

    fn from_disk(&self, t: FatTime) -> i64 {
        let off = if self.exfat { 0 } else { self.cfg.time_offset };
        t.unix_utc(off).saturating_mul(NS).saturating_add(t.nsec as i64)
    }
    /// (date, time, 10 ms units) of a time; exFAT is written in UTC.
    fn to_disk(&self, ns: i64) -> (u16, u16, u8) {
        let off = if self.exfat { 0 } else { self.cfg.time_offset as i64 * 60 };
        encode(ns.div_euclid(NS).saturating_add(off), ns.rem_euclid(NS) as u32)
    }
    fn round_ct(&self, ns: i64) -> i64 {
        let (d, t, c) = self.to_disk(ns);
        self.from_disk(fat_time(d, t, c))
    }
    fn round_mt(&self, ns: i64) -> i64 {
        let (d, t, c) = self.to_disk(ns);
        self.from_disk(fat_time(d, t, if self.exfat { c } else { 0 }))
    }
    fn round_at(&self, ns: i64) -> i64 {
        let (d, t, _) = self.to_disk(ns);
        self.from_disk(fat_time(d, if self.exfat { t } else { 0 }, 0))
    }

    // ── names ──────────────────────────────────────────────────────────────────────────────────

    fn fold(&self, c: u16) -> u16 {
        match &self.v {
            Vol::Fat(_) => crate::name::fold(c),
            Vol::Exfat(v) => v.upcase().up(c),
        }
    }
    fn hash(&self, n: &[u16]) -> u32 {
        dirmap::hash(n.iter().map(|c| self.fold(*c)))
    }
    fn folded(&self, n: &[u16]) -> Vec<u16> {
        n.iter().map(|c| self.fold(*c)).collect()
    }
    fn names_eq(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x == y || self.fold(*x) == self.fold(*y))
    }
    fn shown(&self, name: &[u16], long: bool) -> Vec<u16> {
        let (up, lo) = (b'A' as u16..=b'Z' as u16, b'a' as u16..=b'z' as u16);
        let f = |c: &u16| match self.cfg.show {
            Show::Lower if !long && up.contains(c) => *c + 32,
            Show::Upper if !long && lo.contains(c) => *c - 32,
            _ => *c,
        };
        name.iter().map(f).collect()
    }
    /// First slot of the entry `name` finds: exact spelling, any case, 8.3 alias.
    fn find_slot(&self, dir: u64, name: &[u16]) -> Option<(u32, bool)> {
        let m = self.dirs.get(&dir)?;
        let (mut fold, mut alias) = (None, None);
        for (s, al, e) in m.hits(self.hash(name)) {
            if al {
                if alias.is_none() && e.short.is_some_and(|sh| self.names_eq(&decode_short(&sh, 0), name)) {
                    alias = Some(s);
                }
            } else if e.name == name {
                return Some((s, true));
            } else if fold.is_none() && self.names_eq(&e.name, name) {
                fold = Some(s);
            }
        }
        fold.or(alias).map(|s| (s, false))
    }

    // ── directories ────────────────────────────────────────────────────────────────────────────

    /// Fixed root area of FAT12/16 as (offset, bytes).
    fn fixed(&self, dir: u64) -> Option<(u64, u64)> {
        match &self.v {
            Vol::Fat(v) if dir == ROOT && v.fat_type() != FatType::Fat32 => Some((v.geometry().root_off, v.geometry().root_bytes)),
            _ => None,
        }
    }
    fn dir_slots(&self, dir: u64) -> Result<u32> {
        Ok(match self.fixed(dir) {
            Some((_, b)) => (b / 32) as u32,
            None => (self.node(dir)?.ext.as_ref().ok_or(Error::NotDir)?.total() as u64 * self.cs / 32).min(u32::MAX as u64) as u32,
        })
    }
    /// Device offset of slot `s` of directory `dir`.
    fn slot_off(&self, dir: u64, s: u32) -> Result<u64> {
        let b = s as u64 * 32;
        match self.fixed(dir) {
            Some((off, len)) if b < len => Ok(off + b),
            Some(_) => Err(Error::OutOfRange),
            None => {
                let n = self.node(dir)?;
                let i = b / self.cs;
                let c = match &n.ext {
                    Some(x) => x.get(i as u32).ok_or(Error::OutOfRange)?.0,
                    None if !n.is_dir || i >= n.dc as u64 => return Err(Error::OutOfRange),
                    // a commit that writes an entry after the map was dropped
                    None if n.nfc => n.first + i as u32,
                    None => vol!(self, v => crate::stream::cluster_at(v, n.first, false, i))?,
                };
                Ok(vol!(self, v => v.cluster_off(c))? + b % self.cs)
            }
        }
    }
    fn read_slot(&self, off: u64) -> Result<[u8; 32]> {
        let mut b = [0u8; 32];
        self.st().read_at(off, &mut b)?;
        Ok(b)
    }

    fn build_map(&self, dir: u64) -> Result<DirMap> {
        let mut m = DirMap::default();
        let ext = self.node(dir)?.ext.as_ref().ok_or(Error::NotDir)?;
        let mut add = |e: Result<DirEntry>| -> Result<()> {
            let e = e?;
            if e.is_dot() {
                return Ok(());
            }
            if e.name.is_empty() || e.name.iter().any(|c| *c == 0 || *c == b'/' as u16) {
                m.hidden = true;
                return Ok(());
            }
            if m.ents.len() >= DIR_ENTS_MAX {
                return Err(Error::TooLarge);
            }
            let name = self.shown(&e.name, e.long);
            let ha = e.short.map_or(0, |s| self.hash(&decode_short(&s, 0)));
            let h = self.hash(&name);
            m.insert(e.slot, DEnt { name, short: e.short, alias: e.long && e.short.is_some(), n: e.slots, is_dir: e.is_dir }, h, ha);
            Ok(())
        };
        match &self.v {
            Vol::Fat(v) if self.fixed(dir).is_some() => v.read_dir(&v.root()).try_for_each(&mut add)?,
            Vol::Fat(v) => v.read_dir_over(ext).try_for_each(&mut add)?,
            Vol::Exfat(v) => v.read_dir_over(ext).try_for_each(&mut add)?,
        }
        Ok(m)
    }

    /// The directory is in `dirs` afterwards.
    fn ensure_map(&mut self, dir: u64) -> Result<()> {
        if !self.node(dir)?.is_dir {
            return Err(Error::NotDir);
        }
        self.load_ext(dir)?;
        self.stamp += 1;
        if let Some(m) = self.dirs.get_mut(&dir) {
            m.stamp = self.stamp;
            return Ok(());
        }
        let mut m = self.build_map(dir)?;
        m.stamp = self.stamp;
        self.dirs.insert(dir, m);
        Ok(())
    }

    /// Between operations: keep the memory of directory maps and inodes bounded.
    fn trim(&mut self) {
        while self.dirs.len() > 1 && (self.dirs.len() > DIRS_MAX || self.dirs.values().map(|m| m.ents.len()).sum::<usize>() > DIRS_ENTS_TOTAL) {
            let Some(old) = self.dirs.iter().min_by_key(|(_, m)| m.stamp).map(|(i, _)| *i) else { break };
            self.dirs.remove(&old);
        }
        if self.nodes.len() + self.by_pos.len() > self.node_cap {
            self.forget();
        }
        self.trim_maps();
    }
    fn trim_maps(&mut self) {
        if self.runs > self.runs_cap {
            self.drop_maps(false);
        }
    }
    /// For tests: the number of pieces kept.
    pub fn limit_maps(&mut self, n: usize) {
        (self.runs_max, self.runs_cap) = (n, n);
    }
    /// For tests: forget unused inodes at the next step that finds more than `n`.
    pub fn limit_nodes(&mut self, n: usize) {
        self.node_cap = n;
    }
    /// Drop cluster maps that can be read from the device again: those of inodes whose chain is there as the map has it. `all`: under
    /// memory pressure; else because there are too many. Returns their number.
    fn drop_maps(&mut self, all: bool) -> usize {
        let (cs, exfat, few) = (self.cs, self.exfat, RUNS_FEW.min(self.runs_max));
        let (mut left, mut gone) = (0, 0);
        for (i, n) in self.nodes.iter_mut() {
            let Some(x) = &n.ext else { continue };
            let total = x.total();
            // exFAT: the size says how much of the chain counts
            let same = n.dc == total && !n.cut && (n.is_dir || !exfat || n.size.div_ceil(cs) == total as u64);
            if *i == ROOT || total == 0 || !same || (!all && x.runs().len() < few) {
                left += x.runs().len();
                continue;
            }
            if n.is_dir && exfat {
                (n.size, n.valid) = (total as u64 * cs, total as u64 * cs);
            }
            n.ext = None;
            gone += 1;
        }
        self.runs = left;
        // when most of them must stay, do not try again at every step
        self.runs_cap = self.runs_max.max(left * 2);
        gone
    }
    /// Drop every inode nothing depends on.
    fn forget(&mut self) {
        // twice: a directory goes when its last child went
        for _ in 0..2 {
            let parents: BTreeSet<u64> = self.nodes.values().map(|n| n.parent).collect();
            let (dirty, gaps, dirs, runs) = (&self.dirty, &self.gaps, &mut self.dirs, &mut self.runs);
            self.nodes.retain(|i, n| {
                let keep = *i == ROOT || n.users > 0 || n.dead || n.dc != n.ext.as_ref().map_or(n.dc, |x| x.total()) || n.cut || dirty.contains(i) || gaps.contains(i) || parents.contains(i);
                if !keep {
                    dirs.remove(i);
                    *runs = runs.saturating_sub(n.ext.as_ref().map_or(0, |x| x.runs().len()));
                }
                keep
            });
        }
        let nodes = &self.nodes;
        let moved = &mut self.moved;
        let mut gone = Vec::new();
        self.by_pos.retain(|_, i| {
            let keep = nodes.contains_key(i);
            if !keep {
                moved.remove(i);
                gone.push(Event::Gone(*i)); // the number of its old position is free again
            }
            keep
        });
        self.events.append(&mut gone);
        // when most of them are in use, do not try again at every step
        self.node_cap = NODES_MAX.max((self.nodes.len() + self.by_pos.len()) * 2);
        self.events.push(Event::Forget);
    }

    /// Drop the directory and cluster maps (memory pressure). Returns their number.
    pub fn drop_dirs(&mut self) -> usize {
        let n = self.dirs.len();
        self.dirs.clear();
        n + self.drop_maps(true)
    }

    fn ino_at(&mut self, pos: u64) -> u64 {
        if let Some(i) = self.by_pos.get(&pos) {
            return *i;
        }
        if pos / 32 < COUNTER_BASE { pos / 32 } else { self.number(pos) }
    }
    /// A number from the counter for the entry at `pos`.
    fn number(&mut self, pos: u64) -> u64 {
        let i = self.next_no;
        self.next_no += 1;
        self.by_pos.insert(pos, i);
        self.moved.insert(i);
        i
    }
    /// The number of a new entry at `pos`.
    fn new_ino(&mut self, pos: u64) -> u64 {
        let p = pos / 32;
        if p >= COUNTER_BASE || self.nodes.contains_key(&p) || self.moved.contains(&p) { self.number(pos) } else { p }
    }
    /// Position of the entry (8.3 or File) of the DirMap entry at `slot`.
    fn main_pos(&self, dir: u64, slot: u32, n: u32) -> Result<u64> {
        self.slot_off(dir, if self.exfat { slot } else { slot + n - 1 })
    }

    /// The inode behind an entry, read from the volume when it is not in memory.
    fn node_at(&mut self, dir: u64, slot: u32) -> Result<u64> {
        let (n, short, is_dir) = {
            let e = self.dirs.get(&dir).and_then(|m| m.ents.get(&slot)).ok_or(Error::NotFound)?;
            (e.n, e.short, e.is_dir)
        };
        let pos = self.main_pos(dir, slot, n)?;
        let ino = self.ino_at(pos);
        if self.nodes.contains_key(&ino) {
            return Ok(ino);
        }
        let b = self.read_slot(pos)?;
        let (attr, first, nfc, size, valid, ct, mt, at);
        if self.exfat {
            let s = self.read_slot(self.slot_off(dir, slot + 1)?)?;
            attr = u16le(&b, 4);
            (first, nfc, size, valid) = (u32le(&s, 20), s[1] & 2 != 0, u64le(&s, 24), u64le(&s, 8));
            ct = exfat_time(u32le(&b, 8), b[20], b[22]);
            mt = exfat_time(u32le(&b, 12), b[21], b[23]);
            at = exfat_time(u32le(&b, 16), 0, b[24]);
        } else {
            attr = b[11] as u16;
            let hi = if self.fat_type() == Some(FatType::Fat32) { u16le(&b, 20) as u32 } else { 0 };
            (first, nfc, size) = (u16le(&b, 26) as u32 | hi << 16, false, if is_dir { 0 } else { u32le(&b, 28) as u64 });
            valid = size;
            ct = fat_time(u16le(&b, 16), u16le(&b, 14), b[13]);
            mt = fat_time(u16le(&b, 24), u16le(&b, 22), 0);
            at = fat_time(u16le(&b, 18), 0, 0);
        }
        if is_dir {
            // a directory that holds one of its own ancestors
            let mut p = dir;
            for i in 0..=MAX_DEPTH {
                let a = self.node(p)?;
                let af = a.ext.as_ref().and_then(|x| x.first()).unwrap_or(a.first);
                if i == MAX_DEPTH || (first != 0 && af == first) || (first == 0 && !self.exfat) {
                    return Err(Error::ChainLoop);
                }
                if p == ROOT {
                    break;
                }
                p = a.parent;
            }
        }
        let node = Node {
            parent: dir,
            pos,
            slot,
            n,
            is_dir,
            attr,
            size,
            valid: valid.min(size),
            ext: None,
            first,
            nfc,
            dc: 0,
            cut: false,
            short,
            ct: self.from_disk(ct),
            mt: self.from_disk(mt),
            at: self.from_disk(at),
            users: 0,
            dead: false,
            seen: (0, 0),
        };
        self.nodes.insert(ino, node);
        Ok(ino)
    }

    /// Pieces as they are counted for the limit: always `map_runs`.
    pub fn counted_runs(&self) -> usize {
        self.runs
    }
    /// Pieces in the cluster maps in memory.
    pub fn map_runs(&self) -> usize {
        self.nodes.values().filter_map(|n| n.ext.as_ref()).map(|x| x.runs().len()).sum()
    }

    /// Read the clusters of an inode.
    fn load_ext(&mut self, ino: u64) -> Result<()> {
        let n = self.node(ino)?;
        if n.ext.is_some() {
            return Ok(());
        }
        let mut x = ExtMap::new();
        let want = n.size.div_ceil(self.cs);
        if n.first != 0 && self.fixed(ino).is_none() {
            let cap = vol!(self, v => v.dir_cap()) / self.cs + 1;
            if n.nfc {
                vol!(self, v => check_cluster(v, n.first))?;
                let len = u32::try_from(want).map_err(|_| Error::TooLarge)?;
                if n.first as u64 + want > self.count as u64 + 2 {
                    return Err(Error::BadCluster(n.first));
                }
                x.push(n.first, len)?;
            } else {
                // exFAT: the size says how many clusters count. FAT: all of the chain, so that freeing the file frees them.
                let sized = self.exfat && ino != ROOT;
                let limit = if n.is_dir { cap } else { want.saturating_add(SURPLUS_MAX) };
                let mut w = vol!(self, v => Walker::new(v, n.first, false))?;
                // A chain that comes back to a cluster it had never ends (Brent: compare with one that is moved up at every power of two).
                let (mut mark, mut next) = (0, 1);
                loop {
                    if w.cur == mark {
                        return Err(Error::ChainLoop);
                    }
                    if x.total() == next {
                        (mark, next) = (w.cur, next.saturating_mul(2));
                    }
                    x.push(w.cur, 1)?;
                    if x.runs().len() > RUNS_FILE {
                        return Err(Error::NoMem);
                    }
                    if sized && x.total() as u64 >= want {
                        break;
                    }
                    if x.total() as u64 >= limit {
                        return Err(if n.is_dir { Error::TooLarge } else { Error::ChainLoop });
                    }
                    if !vol!(self, v => w.advance(v))? {
                        break;
                    }
                }
            }
        }
        let n = self.node_mut(ino)?;
        n.dc = x.total();
        let runs = x.runs().len();
        n.ext = Some(x);
        self.runs += runs;
        Ok(())
    }

    // ── looking ────────────────────────────────────────────────────────────────────────────────

    /// (inode, true when `name` is spelled exactly as shown).
    pub fn lookup(&mut self, dir: u64, name: &[u16]) -> Result<(u64, bool)> {
        self.trim();
        self.ensure_map(dir)?;
        let (s, exact) = self.find_slot(dir, name).ok_or(Error::NotFound)?;
        Ok((self.node_at(dir, s)?, exact))
    }
    pub fn stat(&mut self, ino: u64) -> Result<Stat> {
        self.trim_maps();
        let mut nlink = 1;
        if self.node(ino)?.is_dir {
            self.ensure_map(ino)?;
            nlink = 2 + self.dirs.get(&ino).map_or(0, |m| m.nsub);
        }
        let n = self.node(ino)?;
        let alloc = match (&n.ext, self.fixed(ino)) {
            (_, Some((_, b))) => b,
            (Some(x), _) => x.total() as u64 * self.cs,
            (None, _) => n.size.div_ceil(self.cs).saturating_mul(self.cs),
        };
        Ok(Stat {
            is_dir: n.is_dir,
            attr: n.attr,
            size: if n.is_dir { alloc } else { n.size },
            alloc,
            short: n.short,
            ct: n.ct,
            mt: n.mt,
            at: n.at,
            nlink: if n.dead { 0 } else { nlink },
            parent: n.parent,
        })
    }
    /// The entries from slot `from` on: `f(name, inode, is a directory, slot to continue at)`, false stops.
    pub fn readdir(&mut self, dir: u64, from: u32, f: &mut dyn FnMut(&[u16], u64, bool, u32) -> bool) -> Result<()> {
        self.trim_maps();
        self.ensure_map(dir)?;
        let mut at = from;
        loop {
            let Some((s, n)) = self.dirs.get(&dir).and_then(|m| m.ents.range(at..).next().map(|(s, e)| (*s, e.n))) else { return Ok(()) };
            let ino = self.main_pos(dir, s, n).map(|p| self.ino_at(p))?;
            let Some(e) = self.dirs.get(&dir).and_then(|m| m.ents.get(&s)) else { return Ok(()) };
            if !f(&e.name, ino, e.is_dir, s + 1) {
                return Ok(());
            }
            at = s + 1;
        }
    }
    /// Free clusters.
    pub fn free_clusters(&mut self) -> Result<u64> {
        self.load_map()?;
        Ok(self.map.as_ref().map_or(0, |m| m.free() as u64) + self.freed)
    }

    // ── clusters ───────────────────────────────────────────────────────────────────────────────

    /// Read which clusters are used (once, before the first change or statfs).
    fn load_map(&mut self) -> Result<()> {
        if self.map.is_some() {
            return Ok(());
        }
        let mut m = FreeMap::new(self.count)?;
        let mut io = core::mem::take(&mut self.io);
        let r = self.scan_used(&mut m, &mut io);
        self.io = io;
        r?;
        if let Vol::Fat(v) = &self.v {
            if let Some(c) = v.fsinfo()?.and_then(|i| i.next_free) {
                m.set_next(c);
            }
        }
        self.map = Some(m);
        Ok(())
    }
    fn scan_used(&self, m: &mut FreeMap, io: &mut [u8]) -> Result<()> {
        let count = self.count as u64;
        if let Some(b) = self.bitmap {
            let len = count.div_ceil(8);
            let mut off = 0u64;
            while off < len {
                let n = (len - off).min(io.len() as u64) as usize;
                let buf = io.get_mut(..n).ok_or(Error::OutOfRange)?;
                self.dev().read_at(b.off + off, buf)?;
                for (i, x) in buf.iter().enumerate().filter(|(_, x)| **x != 0) {
                    for k in 0..8 {
                        if x >> k & 1 != 0 {
                            m.mark(((off + i as u64) * 8 + k + 2).min(u32::MAX as u64) as u32);
                        }
                    }
                }
                off += n as u64;
            }
            return Ok(());
        }
        let Vol::Fat(v) = &self.v else { return Ok(()) };
        let w = match v.fat_type() {
            FatType::Fat12 => {
                for c in 2..self.count + 2 {
                    if v.fat_next(c)? != Fat::Free {
                        m.mark(c);
                    }
                }
                return Ok(());
            }
            FatType::Fat16 => 2u64,
            FatType::Fat32 => 4,
        };
        let (mut c, end) = (2u64, count + 2);
        while c < end {
            // whole windows of the table, so that the reads are large and aligned
            let win = io.len() as u64 / w;
            let n = (win - c % win).min(end - c);
            let buf = io.get_mut(..(n * w) as usize).ok_or(Error::OutOfRange)?;
            self.dev().read_at(self.fat.off + c * w, buf)?;
            for (i, e) in buf.chunks_exact(w as usize).enumerate() {
                let used = if w == 2 { e != [0, 0] } else { u32le(e, 0) & 0x0fff_ffff != 0 };
                if used {
                    m.mark(c as u32 + i as u32);
                }
            }
            c += n;
        }
        Ok(())
    }

    /// Make inode `ino` at least `need` clusters long.
    fn extend(&mut self, ino: u64, need: u32) -> Result<()> {
        self.load_ext(ino)?;
        let n = self.node(ino)?;
        let x = n.ext.as_ref().ok_or(Error::Io)?;
        let have = x.total();
        if have >= need {
            return Ok(());
        }
        if (have as u64) < n.size.min(n.valid).div_ceil(self.cs) {
            return Err(Error::ChainShort); // a damaged file: its chain ends before its data does
        }
        if n.cut && !n.dead {
            // the link to the new clusters and the new end of the chain are written in different phases; no commit writes a chain of a
            // file without a name
            return Err(Error::NeedCommit);
        }
        let free = self.map.as_ref().map_or(0, |m| m.free());
        if free < need - have {
            return Err(Error::NoSpace);
        }
        self.op_grow.push((ino, have));
        let mut left = need - have;
        while left > 0 {
            let m = self.map.as_mut().ok_or(Error::Io)?;
            let x = self.nodes.get_mut(&ino).and_then(|n| n.ext.as_mut()).ok_or(Error::Io)?;
            self.op_alloc.try_reserve(1).map_err(|_| Error::NoMem)?;
            let (c, k) = m.take(left, x.last().map(|l| l + 1)).ok_or(Error::NoSpace)?;
            self.op_alloc.push((c, k));
            self.mem_only += k as u64;
            let runs = x.runs().len();
            x.push(c, k)?;
            self.runs += x.runs().len() - runs;
            if x.runs().len() > RUNS_FILE {
                return Err(Error::NoMem); // `load_ext` would refuse it
            }
            left -= k;
        }
        Ok(())
    }

    /// Cut inode `ino` to `keep` clusters and free the rest.
    fn shrink(&mut self, ino: u64, keep: u32) {
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        let (dc, is_dir, Some(x)) = (n.dc, n.is_dir, n.ext.as_mut()) else { return };
        if x.total() > keep {
            self.free_gen += 1;
        }
        let runs = x.runs().len();
        let (frees, freed, map, mem_only, was_dirty) = (&mut self.frees, &mut self.freed, &mut self.map, &mut self.mem_only, &mut self.was_dirty);
        x.truncate(keep, |fc, start, len| {
            // The part that is on the device is freed there first, the rest was never seen. A directory keeps that too until
            // the batch is through: changed sectors of it may be staged, and the commit writes them.
            let on = dc.saturating_sub(fc).min(len);
            let hold = if is_dir { len } else { on };
            if hold > 0 {
                if frees.try_reserve(1).is_ok() {
                    frees.push((start, hold));
                    *freed += hold as u64;
                } else {
                    *was_dirty = true; // lost clusters: fsck must look
                }
            }
            if on < len {
                if let Some(m) = map.as_mut().filter(|_| hold < len) {
                    m.release(start + hold, len - hold);
                }
                *mem_only = mem_only.saturating_sub((len - on) as u64);
            }
        });
        self.runs = self.runs.saturating_sub(runs - x.runs().len());
        if keep < dc {
            n.dc = keep;
            n.cut = keep > 0 && !n.nfc;
        }
    }

    /// Write zeros to the device.
    fn zero(&mut self, off: u64, len: u64) -> Result<()> {
        let mut io = core::mem::take(&mut self.io);
        io.fill(0);
        let r = (|| {
            let mut done = 0;
            while done < len {
                let n = (len - done).min(io.len() as u64);
                self.dev().write_at(off + done, io.get(..n as usize).ok_or(Error::OutOfRange)?)?;
                done += n;
            }
            Ok(())
        })();
        self.io = io;
        self.unflushed = true;
        r
    }

    // ── operations ─────────────────────────────────────────────────────────────────────────────

    /// Run `f` as one operation: it takes effect as a whole or not at all, after a commit when it needs one.
    fn op<T>(&mut self, f: &mut dyn FnMut(&mut Self) -> Result<T>) -> Result<T> {
        if self.dead {
            return Err(Error::ReadOnly);
        }
        self.load_map()?;
        self.trim();
        // maps of changed files can be dropped after a commit only
        let maps = self.runs_cap > self.runs_max && self.runs > self.runs_max;
        if self.st().held() > 4 << 20 || self.frees.len() > 8192 || self.dirty.len() > 8192 || (maps && self.pending()) {
            self.commit(false)?;
            if maps {
                self.drop_maps(false);
            }
        }
        for _ in 0..3 {
            let m = self.st().mark();
            let e = match f(self) {
                Ok(v) => {
                    self.activity += 1;
                    self.op_alloc.clear();
                    self.op_grow.clear();
                    self.op_dirs.clear();
                    return Ok(v);
                }
                Err(e) => e,
            };
            self.st().rollback(m);
            for (ino, n) in core::mem::take(&mut self.op_grow) {
                if let Some(x) = self.nodes.get_mut(&ino).and_then(|n| n.ext.as_mut()) {
                    let runs = x.runs().len();
                    x.truncate(n, |_, _, _| {});
                    self.runs = self.runs.saturating_sub(runs - x.runs().len());
                }
            }
            for (c, k) in core::mem::take(&mut self.op_alloc) {
                if let Some(m) = self.map.as_mut() {
                    m.release(c, k);
                }
                self.mem_only = self.mem_only.saturating_sub(k as u64);
            }
            for d in core::mem::take(&mut self.op_dirs) {
                self.dirs.remove(&d);
            }
            match e {
                Error::NeedCommit => {}
                Error::NoSpace if !self.frees.is_empty() || !self.del_slots.is_empty() => {}
                e => return Err(e),
            }
            self.commit(false)?;
        }
        Err(Error::NoSpace)
    }

    /// The first slot from `s` on where an entry of `n` slots may begin. An exFAT entry's first two slots share a sector, so that its
    /// size cannot tear. A FAT entry lies in one sector if it can (`whole`), so that it comes and goes with its long name; else a
    /// cut can leave a file with its 8.3 name only.
    fn start_at(&self, s: u32, n: u32, whole: bool) -> u32 {
        let per = (self.ss / 32) as u32;
        let at = s % per;
        if self.exfat {
            s + (at == per - 1) as u32
        } else if whole && n <= per && at + n > per {
            s + per - at
        } else {
            s
        }
    }

    fn build_free(&self, dir: u64) -> Result<FreeSlots> {
        let mut f = FreeSlots { runs: BTreeMap::new(), end: self.dir_slots(dir)? };
        let x = self.node(dir)?.ext.as_ref().ok_or(Error::NotDir)?;
        let mut run = (0u32, 0u32);
        let mut each = |i: u32, off: u64, b: &[u8; 32]| -> bool {
            if b[0] == 0 {
                f.end = i;
                return false;
            }
            let gone = if self.exfat { b[0] & 0x80 == 0 } else { b[0] == 0xe5 };
            if gone && !self.del_slots.contains(&off) {
                if run.0 + run.1 != i {
                    if run.1 > 0 {
                        f.runs.insert(run.0, run.1);
                    }
                    run = (i, 0);
                }
                run.1 += 1;
            }
            true
        };
        let mut go = |s: &mut dyn FnMut() -> Result<Option<(u32, u64, [u8; 32])>>| -> Result<()> {
            while let Some((i, off, b)) = s()? {
                if !each(i, off, &b) {
                    break;
                }
            }
            Ok(())
        };
        match &self.v {
            Vol::Fat(v) => {
                let mut s = if self.fixed(dir).is_some() { Slots::new(v, v.root()) } else { Slots::over(v, x) };
                go(&mut || Ok(s.next_slot()?.map(|(o, b)| (s.index(), o, b))))?;
            }
            Vol::Exfat(v) => {
                let mut s = Slots::over(v, x);
                go(&mut || Ok(s.next_slot()?.map(|(o, b)| (s.index(), o, b))))?;
            }
        }
        if run.1 > 0 {
            f.runs.insert(run.0, run.1);
        }
        Ok(f)
    }

    /// One more cluster for a directory, filled with zeros.
    fn grow_dir(&mut self, dir: u64) -> Result<()> {
        let cap = if self.exfat { EXFAT_DIR_CAP } else { FAT_DIR_CAP };
        if self.fixed(dir).is_some() || (self.dir_slots(dir)? as u64) * 32 + self.cs > cap {
            return Err(Error::NoSpace);
        }
        let have = self.node(dir)?.ext.as_ref().map_or(0, |x| x.total());
        self.extend(dir, have + 1)?;
        let c = self.node(dir)?.ext.as_ref().and_then(|x| x.last()).ok_or(Error::Io)?;
        self.zero(vol!(self, v => v.cluster_off(c))?, self.cs)?;
        self.dirty.insert(dir);
        Ok(())
    }

    /// `n` adjacent free slots of a directory; the first is returned.
    fn take_slots(&mut self, dir: u64, n: u32) -> Result<u32> {
        self.op_dirs.push(dir);
        let mut f = match self.dirs.get_mut(&dir).and_then(|m| m.free.take()) {
            Some(f) => f,
            None => self.build_free(dir)?,
        };
        // a directory that cannot grow takes what fits
        let most = match self.fixed(dir) {
            Some((_, len)) => (len / 32) as u32,
            None => (if self.exfat { EXFAT_DIR_CAP } else { FAT_DIR_CAP } / 32) as u32,
        };
        let (s, whole) = match f.take(n, |s| self.start_at(s, n, true)) {
            None if self.start_at(f.end, n, true) + n > most => (f.take(n, |s| self.start_at(s, n, false)), false),
            s => (s, true),
        };
        let s = match s {
            Some(s) => s,
            None => {
                let s = self.start_at(f.end, n, whole);
                while self.dir_slots(dir)? < s + n {
                    self.grow_dir(dir)?;
                }
                if s > f.end {
                    // a zero there would end the directory
                    let mut skip = [0u8; 32];
                    skip[0] = if self.exfat { 0x05 } else { 0xe5 };
                    for i in f.end..s {
                        self.st().slot(P_ENTRY, self.slot_off(dir, i)?, &skip)?;
                    }
                    f.give(f.end, s - f.end);
                }
                f.end = s + n;
                // the slot after the last one is the new end mark: whatever was there does not count
                if f.end < self.dir_slots(dir)? {
                    let off = self.slot_off(dir, f.end)?;
                    if self.read_slot(off)?[0] != 0 {
                        self.st().slot(P_ENTRY, off, &[0; 32])?;
                    }
                }
                s
            }
        };
        if let Some(m) = self.dirs.get_mut(&dir) {
            m.free = Some(f);
        }
        Ok(s)
    }

    /// Put a new entry (without clusters) into a directory. `ignore`: an entry whose 8.3 name does not count as taken.
    fn place(&mut self, dir: u64, name: &[u16], ignore: Option<u32>, is_dir: bool, t: &Tmpl) -> Result<Placed> {
        if self.del_names.contains(&(dir, self.folded(name))) {
            return Err(Error::NeedCommit);
        }
        let mut raw = [[0u8; 32]; 21];
        let (cd, ch, cc) = self.to_disk(t.ct);
        let (md, mh, mc) = self.to_disk(t.mt);
        let (ad, ah, _) = self.to_disk(t.at);
        let (n, short, long);
        if self.exfat {
            let nn = name.len().div_ceil(15);
            n = 2 + nn;
            (short, long) = (None, false);
            let f = &mut raw[0];
            f[0] = 0x85;
            f[1] = n as u8 - 1;
            f[4..6].copy_from_slice(&t.attr.to_le_bytes());
            for (o, d, h) in [(8, cd, ch), (12, md, mh), (16, ad, ah)] {
                f[o..o + 2].copy_from_slice(&h.to_le_bytes());
                f[o + 2..o + 4].copy_from_slice(&d.to_le_bytes());
            }
            (f[20], f[21]) = (cc, mc);
            f[22..25].fill(0x80); // UTC, valid
            let s = &mut raw[1];
            (s[0], s[1], s[3]) = (0xc0, 1, name.len() as u8);
            let h = match &self.v {
                Vol::Exfat(v) => v.upcase().name_hash(name),
                Vol::Fat(_) => 0,
            };
            s[4..6].copy_from_slice(&h.to_le_bytes());
            for (r, part) in raw[2..].iter_mut().zip(name.chunks(15)) {
                r[0] = 0xc1;
                for (i, c) in part.iter().enumerate() {
                    r[2 + i * 2..4 + i * 2].copy_from_slice(&c.to_le_bytes());
                }
            }
            let sum = set_checksum(raw[..n].as_flattened());
            raw[0][2..4].copy_from_slice(&sum.to_le_bytes());
        } else {
            let mut waits = false;
            let mut used = |sh: &[u8; 11]| {
                let d = decode_short(sh, 0);
                let hit = |(s, al, e): (u32, bool, &DEnt)| {
                    Some(s) != ignore && if al { e.short.is_some_and(|x| self.names_eq(&decode_short(&x, 0), &d)) } else { self.names_eq(&e.name, &d) }
                };
                if self.dirs.get(&dir).is_some_and(|m| m.hits(self.hash(&d)).any(hit)) {
                    return true;
                }
                let w = self.del_names.contains(&(dir, self.folded(&d)));
                waits |= w;
                w
            };
            let sh = match shortname::make(name, self.cfg.case_bits, &mut used) {
                Err(Error::Exists) if waits => return Err(Error::NeedCommit),
                r => r?,
            };
            let nl = if sh.long { name.len().div_ceil(13) } else { 0 };
            n = nl + 1;
            (short, long) = (Some(sh.name), sh.long);
            let sum = short_checksum(&sh.name);
            for (i, r) in raw[..nl].iter_mut().enumerate() {
                let seq = nl - i;
                r[0] = seq as u8 | if i == 0 { 0x40 } else { 0 };
                r[11] = 0x0f;
                r[13] = sum;
                let part = name.get((seq - 1) * 13..).unwrap_or(&[]);
                for (k, o) in [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].iter().enumerate() {
                    let c = match k.cmp(&part.len()) {
                        core::cmp::Ordering::Less => part[k],
                        core::cmp::Ordering::Equal => 0,
                        core::cmp::Ordering::Greater => 0xffff,
                    };
                    r[*o..o + 2].copy_from_slice(&c.to_le_bytes());
                }
            }
            let e = &mut raw[nl];
            e[..11].copy_from_slice(&sh.name);
            e[11] = t.attr as u8;
            e[12] = sh.nt;
            e[13] = cc;
            for (o, v) in [(14, ch), (16, cd), (18, ad), (22, mh), (24, md)] {
                e[o..o + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
        let slot = self.take_slots(dir, n as u32)?;
        for (i, r) in raw[..n].iter().enumerate() {
            self.st().slot(P_ENTRY, self.slot_off(dir, slot + i as u32)?, r)?;
        }
        let pos = self.main_pos(dir, slot, n as u32)?;
        let (h, ha) = (self.hash(name), short.map_or(0, |s| self.hash(&decode_short(&s, 0))));
        let shown = self.shown(name, long || self.exfat);
        if let Some(m) = self.dirs.get_mut(&dir) {
            m.insert(slot, DEnt { name: shown, short, alias: long, n: n as u32, is_dir }, h, ha);
        }
        self.fresh.insert(pos);
        Ok(Placed { slot, n: n as u32, pos, short })
    }

    /// Mark the slots of an entry removed. The last step of an operation that can fail.
    fn remove(&mut self, dir: u64, slot: u32, how: Del) -> Result<()> {
        let n = self.dirs.get(&dir).and_then(|m| m.ents.get(&slot)).ok_or(Error::NotFound)?.n;
        let pos = self.main_pos(dir, slot, n)?;
        let phase = match how {
            _ if self.fresh.contains(&pos) => P_ENTRY,
            Del::With => P_ENTRY,
            Del::Before => P_LINK,
            Del::After => P_DEL,
        };
        self.op_dirs.push(dir);
        for i in 0..n {
            let off = self.slot_off(dir, slot + i)?;
            let mut b = self.read_slot(off)?;
            b[0] = if self.exfat { b[0] & 0x7f } else { 0xe5 };
            self.st().slot(phase, off, &b)?;
        }
        if phase == P_DEL {
            for i in 0..n {
                let off = self.slot_off(dir, slot + i)?;
                self.del_slots.insert(off);
            }
            self.give.push((dir, slot, n));
        }
        self.fresh.remove(&pos);
        let e = self.dirs.get(&dir).and_then(|m| m.ents.get(&slot)).ok_or(Error::NotFound)?;
        let sh = e.short.map(|s| decode_short(&s, 0));
        let (h, ha) = (self.hash(&e.name), sh.as_ref().map_or(0, |s| self.hash(s)));
        let Some(e) = self.dirs.get_mut(&dir).and_then(|m| m.remove(slot, h, ha)) else { return Err(Error::NotFound) };
        if phase == P_DEL {
            self.del_names.insert((dir, self.folded(&e.name)));
            if let Some(s) = sh {
                self.del_names.insert((dir, self.folded(&s)));
            }
        } else if let Some(f) = self.dirs.get_mut(&dir).and_then(|m| m.free.as_mut()) {
            f.give(slot, n);
        }
        self.events.push(Event::Name(dir, e.name));
        Ok(())
    }

    /// An inode lost its name.
    fn unlinked(&mut self, ino: u64) {
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        n.dead = true;
        let (pos, users) = (core::mem::take(&mut n.pos), n.users);
        if self.by_pos.get(&pos) == Some(&ino) {
            self.by_pos.remove(&pos);
            self.moved.remove(&ino);
        }
        self.dirty.remove(&ino);
        self.gaps.remove(&ino);
        self.dirs.remove(&ino);
        self.give.retain(|g| g.0 != ino);
        self.del_names.retain(|d| d.0 != ino);
        if users == 0 {
            self.drop_node(ino);
        } else {
            self.orphans.insert(ino);
        }
    }
    fn drop_node(&mut self, ino: u64) {
        if self.load_ext(ino).is_err() {
            self.was_dirty = true; // lost clusters: fsck must look
        }
        self.shrink(ino, 0);
        self.nodes.remove(&ino);
        self.orphans.remove(&ino);
        self.events.push(Event::Gone(ino));
    }
    /// The entry of `ino` is now the one at `p` in `dir`.
    fn moved_to(&mut self, ino: u64, dir: u64, p: Placed) {
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        let old = core::mem::replace(&mut n.pos, p.pos);
        (n.parent, n.slot, n.n, n.short) = (dir, p.slot, p.n, p.short);
        if self.by_pos.get(&old) == Some(&ino) {
            self.by_pos.remove(&old);
        }
        if p.pos / 32 == ino {
            self.moved.remove(&ino);
        } else {
            self.by_pos.insert(p.pos, ino);
            self.moved.insert(ino);
        }
        self.dirty.insert(ino);
    }
    fn touch(&mut self, dir: u64, now: i64) {
        let t = self.round_mt(now);
        if dir != ROOT {
            if let Some(n) = self.nodes.get_mut(&dir) {
                n.mt = t;
                self.dirty.insert(dir);
            }
        }
    }

    /// Create an empty file or directory.
    pub fn create(&mut self, dir: u64, name: &[u16], is_dir: bool, now: i64) -> Result<u64> {
        shortname::check(name, self.exfat)?;
        self.op(&mut |s| s.create1(dir, name, is_dir, now))
    }
    fn create1(&mut self, dir: u64, name: &[u16], is_dir: bool, now: i64) -> Result<u64> {
        self.ensure_map(dir)?;
        if self.node(dir)?.dead {
            return Err(Error::NotFound);
        }
        if self.find_slot(dir, name).is_some() {
            return Err(Error::Exists);
        }
        let t = Tmpl { attr: if is_dir { ATTR_DIR } else { ATTR_ARCHIVE }, ct: self.round_ct(now), mt: self.round_mt(now), at: self.round_at(now) };
        let mut ext = ExtMap::new();
        if is_dir {
            self.op_alloc.try_reserve(1).map_err(|_| Error::NoMem)?;
            let (c, k) = self.map.as_mut().and_then(|m| m.take(1, None)).ok_or(Error::NoSpace)?;
            self.op_alloc.push((c, k));
            self.mem_only += 1;
            ext.push(c, 1)?;
            let off = vol!(self, v => v.cluster_off(c))?;
            self.zero(off, self.cs)?;
            if !self.exfat {
                self.write_dots(off, c, self.dotdot(dir)?, &t)?;
            }
        }
        let p = self.place(dir, name, None, is_dir, &t)?;
        let ino = self.new_ino(p.pos);
        self.runs += ext.runs().len();
        let node = Node {
            parent: dir,
            pos: p.pos,
            slot: p.slot,
            n: p.n,
            is_dir,
            attr: t.attr,
            size: 0,
            valid: 0,
            ext: Some(ext),
            first: 0,
            nfc: false,
            dc: 0,
            cut: false,
            short: p.short,
            ct: t.ct,
            mt: t.mt,
            at: t.at,
            users: 0,
            dead: false,
            seen: (0, 0),
        };
        self.nodes.insert(ino, node);
        if is_dir {
            self.dirty.insert(ino);
        }
        self.touch(dir, now);
        Ok(ino)
    }
    /// Start cluster a `..` entry in a child of `dir` has.
    fn dotdot(&self, dir: u64) -> Result<u32> {
        if dir == ROOT {
            return Ok(0);
        }
        self.node(dir)?.ext.as_ref().and_then(|x| x.first()).ok_or(Error::Io)
    }
    fn write_dots(&mut self, off: u64, me: u32, up: u32, t: &Tmpl) -> Result<()> {
        let mut b = [0u8; 4096];
        let (cd, ch, cc) = self.to_disk(t.ct);
        let (ad, ..) = self.to_disk(t.at);
        for (i, c) in [me, up].into_iter().enumerate() {
            let e = &mut b[i * 32..i * 32 + 32];
            e[..11].copy_from_slice(if i == 0 { b".          " } else { b"..         " });
            e[11] = ATTR_DIR as u8;
            e[13] = cc;
            for (o, v) in [(14, ch), (16, cd), (18, ad), (20, (c >> 16) as u16), (22, ch), (24, cd), (26, c as u16)] {
                e[o..o + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
        self.dev().write_at(off, b.get(..self.ss).ok_or(Error::OutOfRange)?)
    }

    fn is_empty_dir(&mut self, ino: u64) -> Result<bool> {
        self.ensure_map(ino)?;
        Ok(self.dirs.get(&ino).is_some_and(|m| m.ents.is_empty() && !m.hidden))
    }

    /// Remove a file (`rmdir`: an empty directory). A file in use keeps its data until `put`.
    pub fn unlink(&mut self, dir: u64, name: &[u16], rmdir: bool, now: i64) -> Result<()> {
        self.op(&mut |s| {
            s.ensure_map(dir)?;
            let (slot, _) = s.find_slot(dir, name).ok_or(Error::NotFound)?;
            let ino = s.node_at(dir, slot)?;
            match (s.node(ino)?.is_dir, rmdir) {
                (true, false) => return Err(Error::IsDir),
                (false, true) => return Err(Error::NotDir),
                (true, true) if !s.is_empty_dir(ino)? => return Err(Error::NotEmpty),
                _ => {}
            }
            s.load_ext(ino)?;
            s.remove(dir, slot, Del::After)?;
            s.unlinked(ino);
            s.touch(dir, now);
            Ok(())
        })
    }

    pub fn rename(&mut self, od: u64, on: &[u16], nd: u64, nn: &[u16], noreplace: bool, now: i64) -> Result<()> {
        shortname::check(nn, self.exfat)?;
        self.op(&mut |s| s.rename1(od, on, nd, nn, noreplace, now))
    }
    fn rename1(&mut self, od: u64, on: &[u16], nd: u64, nn: &[u16], noreplace: bool, now: i64) -> Result<()> {
        self.ensure_map(od)?;
        self.ensure_map(nd)?;
        if self.node(nd)?.dead {
            return Err(Error::NotFound);
        }
        let (ss, _) = self.find_slot(od, on).ok_or(Error::NotFound)?;
        let ino = self.node_at(od, ss)?;
        let is_dir = self.node(ino)?.is_dir;
        if is_dir {
            // not into itself
            let mut p = nd;
            for _ in 0..=MAX_DEPTH {
                if p == ino {
                    return Err(Error::BadName);
                }
                if p == ROOT {
                    break;
                }
                p = self.node(p)?.parent;
            }
            if od != nd && self.dir_moved {
                // Between the new names and the removal of the old ones the device has both. With one move that is a directory under
                // two names, with two it can be a loop: b moved out of a, then a into b.
                return Err(Error::NeedCommit);
            }
        }
        let dst = self.find_slot(nd, nn);
        match dst {
            Some((ds, _)) if (nd, ds) != (od, ss) => {
                if noreplace {
                    return Err(Error::Exists);
                }
                let old = self.node_at(nd, ds)?;
                match (is_dir, self.node(old)?.is_dir) {
                    (true, false) => return Err(Error::NotDir),
                    (false, true) => return Err(Error::IsDir),
                    (true, true) if !self.is_empty_dir(old)? => return Err(Error::NotEmpty),
                    _ => {}
                }
                self.load_ext(old)?;
                self.dotdot_to(ino, od, nd)?;
                let n = self.node(old)?;
                let p = Placed { slot: n.slot, n: n.n, pos: n.pos, short: n.short };
                // The existing entry is switched to the source's data in one sector write. The source name goes before
                // that, so that the two never share clusters; when the target was never on the device, it goes after.
                let how = if self.fresh.contains(&p.pos) { Del::After } else { Del::Before };
                self.remove(od, ss, how)?;
                self.unlinked(old);
                self.moved_to(ino, nd, p);
                if let Some(e) = self.dirs.get(&nd).and_then(|m| m.ents.get(&ds)) {
                    let name = e.name.clone();
                    self.events.push(Event::Name(nd, name));
                }
            }
            _ => {
                if matches!(dst, Some((_, true))) {
                    return Ok(()); // the very same name
                }
                let n = self.node(ino)?;
                let t = Tmpl { attr: n.attr, ct: n.ct, mt: n.mt, at: n.at };
                let p = self.place(nd, nn, dst.map(|d| d.0), is_dir, &t)?;
                self.dotdot_to(ino, od, nd)?;
                let n = self.node(ino)?.n;
                // One sector holds both names: the move is a single write.
                let sec = |s: &Self, d, slot, n| -> Result<(u64, u64)> { Ok((s.slot_off(d, slot)? / s.ss as u64, s.slot_off(d, slot + n - 1)? / s.ss as u64)) };
                let (a, b) = (sec(self, od, ss, n)?, sec(self, nd, p.slot, p.n)?);
                self.remove(od, ss, if a == b && a.0 == a.1 { Del::With } else { Del::After })?;
                self.moved_to(ino, nd, p);
            }
        }
        self.dir_moved |= is_dir && od != nd;
        self.touch(od, now);
        self.touch(nd, now);
        Ok(())
    }
    /// A directory moves to another parent: its `..` entry (FAT).
    fn dotdot_to(&mut self, ino: u64, od: u64, nd: u64) -> Result<()> {
        if self.exfat || od == nd || !self.node(ino)?.is_dir {
            return Ok(());
        }
        self.load_ext(ino)?;
        let off = self.slot_off(ino, 1)?;
        let mut b = self.read_slot(off)?;
        if &b[..11] != b"..         " {
            return Ok(());
        }
        let c = self.dotdot(nd)?;
        b[20..22].copy_from_slice(&((c >> 16) as u16).to_le_bytes());
        b[26..28].copy_from_slice(&(c as u16).to_le_bytes());
        self.st().slot(P_ENTRY, off, &b)
    }

    /// Change the read-only bit and the times.
    pub fn set_attr(&mut self, ino: u64, read_only: Option<bool>, at: Option<i64>, mt: Option<i64>) -> Result<()> {
        let (at, mt) = (at.map(|t| self.round_at(t)), mt.map(|t| self.round_mt(t)));
        self.op(&mut |s| {
            let n = s.node_mut(ino)?;
            let old = (n.attr, n.at, n.mt);
            if let Some(ro) = read_only {
                n.attr = if ro { n.attr | ATTR_RO } else { n.attr & !ATTR_RO };
            }
            n.at = at.unwrap_or(n.at);
            n.mt = mt.unwrap_or(n.mt);
            if !n.dead && ino != ROOT && old != (n.attr, n.at, n.mt) {
                s.dirty.insert(ino);
            }
            Ok(())
        })
    }

    // ── files ──────────────────────────────────────────────────────────────────────────────────

    /// A new user (open file, mapping) of an inode.
    pub fn get(&mut self, ino: u64) -> Result<()> {
        self.node_mut(ino)?.users += 1;
        Ok(())
    }
    /// A user is gone. The last one of an unlinked file frees it.
    pub fn put(&mut self, ino: u64) {
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        n.users = n.users.saturating_sub(1);
        if n.users == 0 && n.dead {
            // the free map was loaded by the unlink
            self.drop_node(ino);
            self.activity += 1;
        }
    }

    /// Prepare a write of `len` bytes at `off`: allocate its clusters. Returns the size before it and the number of bytes there is
    /// room for (less than `len` on a full volume, never 0). `end_write` must follow.
    pub fn begin_write(&mut self, ino: u64, off: u64, len: u64) -> Result<(u64, u64)> {
        let n = self.node(ino)?;
        if n.is_dir {
            return Err(Error::IsDir);
        }
        let size = n.size;
        if self.dead {
            return Err(Error::ReadOnly);
        }
        if off >= self.max_file() {
            return Err(Error::FileTooBig);
        }
        let len = len.min(self.max_file() - off);
        let end = off + len;
        let need = end.div_ceil(self.cs);
        // the common overwrite needs nothing
        if n.ext.as_ref().is_some_and(|x| x.total() as u64 >= need) {
            return Ok((size, len));
        }
        let want = u32::try_from(need).unwrap_or(u32::MAX);
        match self.op(&mut |s| s.extend(ino, want)) {
            Ok(()) => Ok((size, len)),
            Err(Error::NoSpace) => {
                let free = self.map.as_ref().map_or(0, |m| m.free());
                let have = self.node(ino)?.ext.as_ref().map_or(0, |x| x.total());
                let room = (have as u64 + free as u64) * self.cs;
                if room <= off {
                    return Err(Error::NoSpace);
                }
                self.op(&mut |s| s.extend(ino, have + free))?;
                Ok((size, room - off))
            }
            Err(e) => Err(e),
        }
    }
    /// The write ended at byte `end` (`None`: nothing was written).
    pub fn end_write(&mut self, ino: u64, end: Option<u64>, now: i64) {
        let t = self.round_mt(now);
        let (cs, exfat) = (self.cs, self.exfat);
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        if let Some(e) = end {
            n.size = n.size.max(e);
            n.mt = t;
            n.attr |= ATTR_ARCHIVE;
        }
        n.valid = n.valid.min(n.size);
        let keep = (n.size.div_ceil(cs) as u32).max(n.dc);
        let (gap, dead) = (n.valid < n.size, n.dead);
        if n.ext.as_ref().is_some_and(|x| x.total() > keep) {
            self.shrink(ino, keep);
        }
        self.activity += 1;
        if !dead {
            if gap && !exfat {
                self.gaps.insert(ino);
            }
            if end.is_some() {
                self.dirty.insert(ino);
            }
        }
    }

    pub fn truncate(&mut self, ino: u64, size: u64, now: i64) -> Result<()> {
        let (old, is_dir) = self.node(ino).map(|n| (n.size, n.is_dir))?;
        if is_dir {
            return Err(Error::IsDir);
        }
        if size > self.max_file() {
            return Err(Error::FileTooBig);
        }
        let need = self.clusters(size)?;
        self.op(&mut |s| {
            s.load_ext(ino)?;
            if size > old {
                s.extend(ino, need)
            } else {
                s.shrink(ino, need);
                Ok(())
            }
        })?;
        let t = self.round_mt(now);
        let exfat = self.exfat;
        let n = self.node_mut(ino)?;
        n.size = size;
        n.valid = n.valid.min(size);
        n.mt = t;
        n.attr |= ATTR_ARCHIVE;
        let (gap, dead) = (n.valid < size, n.dead);
        if !dead {
            self.dirty.insert(ino);
        }
        if gap && !exfat && !dead {
            self.gaps.insert(ino);
        } else {
            self.gaps.remove(&ino);
        }
        Ok(())
    }

    /// Where bytes `off..off + len` of a file are. Fills `out` in file order and returns the number of pieces; fewer bytes than
    /// asked for: `out` is full, or the file ends. `write`: up to the clusters allocated instead of the size, never zeros.
    pub fn map(&mut self, ino: u64, off: u64, len: u64, write: bool, out: &mut [Seg]) -> Result<usize> {
        self.trim_maps();
        self.load_ext(ino)?;
        let n = self.node(ino)?;
        let x = n.ext.as_ref().ok_or(Error::Io)?;
        let alloc = x.total() as u64 * self.cs;
        let end = off.saturating_add(len).min(if write { alloc } else { n.size });
        let valid = if write { u64::MAX } else { n.valid };
        let (mut at, mut k) = (off, 0);
        while at < end && k < out.len() {
            let seg = if at >= valid {
                Seg { dev: None, len: end - at }
            } else {
                let Some((c, run)) = x.get((at / self.cs) as u32) else {
                    return if k > 0 { Ok(k) } else { Err(Error::ChainShort) };
                };
                let l = (run as u64 * self.cs - at % self.cs).min(end.min(valid) - at);
                Seg { dev: Some(vol!(self, v => v.cluster_off(c))? + at % self.cs), len: l }
            };
            at += seg.len;
            if let Some(o) = out.get_mut(k) {
                *o = seg;
            }
            k += 1;
        }
        Ok(k)
    }

    /// The device has the bytes of the file up to `end` (there was no gap below them: `fill_gap`).
    pub fn wrote(&mut self, ino: u64, end: u64) {
        self.unflushed = true;
        self.activity += 1;
        let cs = self.cs;
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        let end = end.min(n.ext.as_ref().map_or(n.dc, |x| x.total()) as u64 * cs);
        if end > n.valid {
            n.valid = end;
            let full = n.valid >= n.size;
            if !n.dead {
                self.dirty.insert(ino);
            }
            if full {
                self.gaps.remove(&ino);
            }
        }
    }

    /// Write zeros into the gap between the valid length and `upto` (at most the size of the clusters allocated), at most `max` bytes in
    /// one call. True: there is more to do. The caller keeps other writers of the file's data away meanwhile.
    pub fn fill_gap(&mut self, ino: u64, upto: u64, max: u64) -> Result<bool> {
        if self.dead {
            return Err(Error::ReadOnly);
        }
        self.load_ext(ino)?;
        let n = self.node(ino)?;
        let from = n.valid;
        let upto = upto.min(n.ext.as_ref().map_or(0, |x| x.total() as u64 * self.cs));
        if from >= upto {
            return Ok(false);
        }
        let end = upto.min(from.saturating_add(max.max(self.cs)));
        let ss = self.ss as u64;
        let mut at = from;
        while at < end {
            let mut seg = [Seg::default()];
            self.map(ino, at / ss * ss, end.next_multiple_of(ss) - at / ss * ss, true, &mut seg)?;
            let (Some(dev), len) = (seg[0].dev, seg[0].len) else { return Err(Error::Io) };
            let head = at % ss;
            if head != 0 {
                // the sector holds the end of the data
                let mut b = [0u8; 4096];
                let b = b.get_mut(..self.ss).ok_or(Error::OutOfRange)?;
                self.dev().read_at(dev, b)?;
                b.get_mut(head as usize..).ok_or(Error::OutOfRange)?.fill(0);
                self.dev().write_at(dev, b)?;
                at += ss - head;
            } else {
                self.zero(dev, len)?;
                at += len;
            }
        }
        self.wrote(ino, end);
        Ok(end < upto)
    }
    /// Size of a file.
    pub fn size(&self, ino: u64) -> Result<u64> {
        self.node(ino).map(|n| n.size)
    }
    pub fn valid(&self, ino: u64) -> Result<u64> {
        self.node(ino).map(|n| n.valid)
    }
    /// The next file after `after` with a gap that must be filled before its size can be stored. `all` false: only one whose gap did
    /// not change since the last round (its writer is done with it).
    pub fn next_gap(&mut self, after: u64, all: bool) -> Option<u64> {
        let mut at = after;
        while let Some(i) = self.gaps.range(at + 1..).next().copied() {
            at = i;
            let Some(n) = self.nodes.get_mut(&i) else { continue };
            let now = (n.valid, n.size);
            if core::mem::replace(&mut n.seen, now) == now || all {
                return Some(i);
            }
        }
        None
    }

    // ── commit ─────────────────────────────────────────────────────────────────────────────────

    /// There are changes the device does not have.
    pub fn pending(&self) -> bool {
        !self.dirty.is_empty() || !self.frees.is_empty() || !self.st().is_empty()
    }

    fn barrier(&mut self) -> Result<()> {
        if self.unflushed {
            self.dev().flush()?;
            self.unflushed = false;
        }
        Ok(())
    }

    /// Bring everything that changed to the device; `wait`: and through its cache. After an I/O error the volume is not written any more.
    pub fn commit(&mut self, wait: bool) -> Result<()> {
        if self.dead {
            return Err(Error::ReadOnly);
        }
        if self.pending() {
            let m = self.st().mark();
            let plans = match self.plan() {
                Ok(p) => p,
                Err(e) => {
                    // nothing was written: the changes stay for the next try
                    self.st().rollback(m);
                    return Err(e);
                }
            };
            let mut io = core::mem::take(&mut self.io);
            let r = self.write_out(&plans, &mut io);
            self.io = io;
            if r.is_err() {
                self.dead = true;
                return Err(Error::Io);
            }
            self.committed(plans);
        }
        if wait && self.barrier().is_err() {
            self.dead = true;
            return Err(Error::Io);
        }
        Ok(())
    }

    /// Decide what every changed inode needs and put its entry into the batch.
    fn plan(&mut self) -> Result<Vec<Plan>> {
        let mut out: Vec<Plan> = Vec::new();
        out.try_reserve_exact(self.dirty.len()).map_err(|_| Error::NoMem)?;
        let exfat = self.exfat;
        if exfat {
            self.load_parents();
        }
        for &ino in &self.dirty {
            let Some(n) = self.nodes.get(&ino).filter(|n| !n.dead) else { continue };
            // FAT stores no valid length: the entry says how much of the file is on the device
            let size = if n.is_dir {
                if exfat { n.ext.as_ref().map_or(n.size, |x| x.total() as u64 * self.cs) } else { 0 }
            } else if exfat {
                n.size
            } else {
                n.size.min(n.valid)
            };
            let valid = if n.is_dir { size } else { n.valid.min(size) };
            let mut p = Plan { ino, from: 0, nc: 0, dc: 0, chained: false, link: false, cut: false, first: n.first };
            let mut nfc = n.nfc;
            if let Some(x) = &n.ext {
                let nc = if n.is_dir { x.total() } else { size.div_ceil(self.cs).min(x.total() as u64) as u32 }.max(n.dc);
                let one = x.runs().first().is_some_and(|r| r.len >= nc);
                let was = n.nfc && n.dc > 0;
                nfc = exfat && ino != ROOT && nc > 0 && one && (was || n.dc == 0);
                p.chained = nc > 0 && !nfc;
                // a file that was in one piece and is not any more gets its whole chain written
                p.from = if was && !nfc { 0 } else { n.dc };
                (p.nc, p.dc) = (nc, n.dc);
                p.link = p.chained && nc > n.dc && p.from == n.dc && n.dc > 0;
                p.cut = n.cut && p.chained;
                p.first = if nc == 0 { 0 } else { x.first().unwrap_or(0) };
            }
            if ino != ROOT {
                self.stage_entry(n, p.first, nfc, size, valid)?;
            }
            out.push(p);
        }
        Ok(out)
    }

    /// The cluster maps of the directories that hold the changed entries, once for all their entries: `slot_off` finds a slot without
    /// the map too, but walks the chain for each one. A map that is not loaded here (memory, too many) costs time only.
    fn load_parents(&mut self) {
        let most = self.runs.max(self.runs_max).saturating_add(self.runs_max / 4);
        let dirty = core::mem::take(&mut self.dirty);
        for ino in &dirty {
            if self.runs > most {
                break;
            }
            if let Some(d) = self.nodes.get(ino).filter(|n| !n.dead).map(|n| n.parent) {
                let _ = self.load_ext(d);
            }
        }
        self.dirty = dirty;
    }

    fn stage_entry(&self, n: &Node, first: u32, nfc: bool, size: u64, valid: u64) -> Result<()> {
        let (cd, ch, cc) = self.to_disk(n.ct);
        let (md, mh, mc) = self.to_disk(n.mt);
        let (ad, ah, _) = self.to_disk(n.at);
        if !self.exfat {
            let mut b = self.read_slot(n.pos)?;
            b[11] = n.attr as u8;
            b[13] = cc;
            for (o, v) in [(14, ch), (16, cd), (18, ad), (22, mh), (24, md), (26, first as u16)] {
                b[o..o + 2].copy_from_slice(&v.to_le_bytes());
            }
            if self.fat_type() == Some(FatType::Fat32) {
                b[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
            }
            b[28..32].copy_from_slice(&(size.min(FAT_MAX_FILE) as u32).to_le_bytes());
            return self.st().slot(P_ENTRY, n.pos, &b);
        }
        let mut set = [[0u8; 32]; 19];
        let set = set.get_mut(..n.n as usize).filter(|s| s.len() >= 2).ok_or(Error::OutOfRange)?;
        for (i, s) in set.iter_mut().enumerate() {
            *s = self.read_slot(self.slot_off(n.parent, n.slot + i as u32)?)?;
        }
        let f = &mut set[0];
        f[4..6].copy_from_slice(&n.attr.to_le_bytes());
        for (o, d, h) in [(8, cd, ch), (12, md, mh), (16, ad, ah)] {
            f[o..o + 2].copy_from_slice(&h.to_le_bytes());
            f[o + 2..o + 4].copy_from_slice(&d.to_le_bytes());
        }
        (f[20], f[21]) = (cc, mc);
        f[22..25].fill(0x80);
        let s = &mut set[1];
        s[1] = 1 | if nfc { 2 } else { 0 };
        s[8..16].copy_from_slice(&valid.to_le_bytes());
        s[20..24].copy_from_slice(&first.to_le_bytes());
        s[24..32].copy_from_slice(&size.to_le_bytes());
        let sum = set_checksum(set.as_flattened());
        set[0][2..4].copy_from_slice(&sum.to_le_bytes());
        for (i, s) in set.iter().take(2).enumerate() {
            self.st().slot(P_ENTRY, self.slot_off(n.parent, n.slot + i as u32)?, s)?;
        }
        Ok(())
    }

    /// The FAT entry of cluster `c`.
    fn word(&self, c: u32, v: Option<u32>) -> (u64, u32, u32) {
        match self.fat_type() {
            Some(t) => fat_word(t, c, v),
            None => (c as u64 * 4, v.unwrap_or(u32::MAX), u32::MAX),
        }
    }
    /// Size of the table window: small for a few entries, large for long chains.
    fn window(entries: u64) -> usize {
        if entries > 4096 { IO_BYTES } else { 4096 }
    }
    fn set_bits(w: &mut Window<'_, D>, start: u32, len: u32, on: bool) -> Result<()> {
        let (mut i, end) = (start as u64 - 2, start as u64 - 2 + len as u64);
        while i < end {
            let n = (8 - i % 8).min(end - i);
            let m = ((1u32 << n) - 1) << (i % 8);
            w.set(i / 8, if on { m } else { 0 }, m)?;
            i += n;
        }
        Ok(())
    }

    fn write_out(&mut self, plans: &[Plan], io: &mut [u8]) -> Result<()> {
        // 1. the dirty flag, new chains, bitmap bits
        if !self.flag_set && !self.was_dirty {
            self.write_flag(true)?;
            self.flag_set = true;
        }
        let new: u64 = plans.iter().map(|p| (p.nc - p.dc) as u64).sum();
        let links: u64 = plans.iter().filter(|p| p.chained).map(|p| (p.nc - p.from) as u64).sum();
        if links > 0 {
            let win = io.get_mut(..Self::window(links)).ok_or(Error::OutOfRange)?;
            let mut w = Window::new(self.dev(), self.ss, self.fat, win);
            for p in plans.iter().filter(|p| p.chained && p.from < p.nc) {
                let x = self.node(p.ino)?.ext.as_ref().ok_or(Error::Io)?;
                let mut i = p.from;
                while i < p.nc {
                    let (c, run) = x.get(i).ok_or(Error::Io)?;
                    for k in 0..run.min(p.nc - i) {
                        let next = if i + k + 1 == p.nc { None } else { Some(x.get(i + k + 1).filter(|_| k + 1 == run).map_or(c + k + 1, |g| g.0)) };
                        let (o, v, m) = self.word(c + k, next);
                        w.set(o, v, m)?;
                    }
                    i += run;
                }
            }
            w.flush()?;
            self.unflushed = true;
        }
        if let (Some(b), true) = (self.bitmap, new > 0) {
            let mut w = Window::new(self.dev(), self.ss, b, io.get_mut(..4096).ok_or(Error::OutOfRange)?);
            for p in plans.iter().filter(|p| p.nc > p.dc) {
                let x = self.node(p.ino)?.ext.as_ref().ok_or(Error::Io)?;
                let mut i = p.dc;
                while i < p.nc {
                    let (c, run) = x.get(i).ok_or(Error::Io)?;
                    let k = run.min(p.nc - i);
                    Self::set_bits(&mut w, c, k, true)?;
                    i += k;
                }
            }
            w.flush()?;
            self.unflushed = true;
        }
        // 2. what must be there before the entries
        if plans.iter().any(|p| p.link) || !self.st().phase_empty(P_LINK) {
            self.barrier()?;
            let mut w = Window::new(self.dev(), self.ss, self.fat, io.get_mut(..4096).ok_or(Error::OutOfRange)?);
            for p in plans.iter().filter(|p| p.link) {
                let x = self.node(p.ino)?.ext.as_ref().ok_or(Error::Io)?;
                let ((a, _), (b, _)) = (x.get(p.dc - 1).ok_or(Error::Io)?, x.get(p.dc).ok_or(Error::Io)?);
                let (o, v, m) = self.word(a, Some(b));
                w.set(o, v, m)?;
            }
            w.flush()?;
            self.st().write_phase(P_LINK, io)?;
            self.unflushed = true;
        }
        // 3. entries
        if !self.st().phase_empty(P_ENTRY) {
            self.barrier()?;
            self.st().write_phase(P_ENTRY, io)?;
            self.unflushed = true;
        }
        // 4. removed names, then cut chains: a file that moved and was cut would else be longer than its chain under the old name
        if !self.st().phase_empty(P_DEL) {
            self.barrier()?;
            self.st().write_phase(P_DEL, io)?;
            self.unflushed = true;
        }
        if plans.iter().any(|p| p.cut) {
            self.barrier()?;
            let mut w = Window::new(self.dev(), self.ss, self.fat, io.get_mut(..4096).ok_or(Error::OutOfRange)?);
            for p in plans.iter().filter(|p| p.cut) {
                let (c, _) = self.node(p.ino)?.ext.as_ref().and_then(|x| x.get(p.nc - 1)).ok_or(Error::Io)?;
                let (o, v, m) = self.word(c, None);
                w.set(o, v, m)?;
            }
            w.flush()?;
            self.unflushed = true;
        }
        // 5. freed clusters
        if !self.frees.is_empty() {
            self.barrier()?;
            let r = self.bitmap.unwrap_or(self.fat);
            let win = io.get_mut(..Self::window(self.freed)).ok_or(Error::OutOfRange)?;
            let mut w = Window::new(self.dev(), self.ss, r, win);
            for &(c, n) in &self.frees {
                if self.bitmap.is_some() {
                    Self::set_bits(&mut w, c, n, false)?;
                } else {
                    for c in c..c + n {
                        let (o, _, m) = self.word(c, Some(0));
                        w.set(o, 0, m)?;
                    }
                }
            }
            w.flush()?;
            self.unflushed = true;
        }
        if new > 0 || self.freed > 0 {
            self.write_fsinfo(self.mem_only.saturating_sub(new))?;
        }
        Ok(())
    }

    /// FAT32: the hints about free clusters. `extra`: clusters that are taken in memory only.
    fn write_fsinfo(&mut self, extra: u64) -> Result<()> {
        let Vol::Fat(v) = &self.v else { return Ok(()) };
        let Some(sec) = v.geometry().fsinfo_sector.filter(|_| v.fat_type() == FatType::Fat32) else { return Ok(()) };
        let Some(m) = &self.map else { return Ok(()) };
        let off = sec as u64 * self.ss as u64;
        let mut b = [0u8; 4096];
        let b = b.get_mut(..self.ss).ok_or(Error::OutOfRange)?;
        self.dev().read_at(off, b)?;
        if u32le(b, 0) != 0x4161_5252 || u32le(b, 484) != 0x6141_7272 {
            return Ok(());
        }
        let free = (m.free() as u64 + self.freed + extra).min(self.count as u64) as u32;
        b[488..492].copy_from_slice(&free.to_le_bytes());
        b[492..496].copy_from_slice(&m.next_cluster().to_le_bytes());
        self.dev().write_at(off, b)?;
        self.unflushed = true;
        Ok(())
    }

    fn write_flag(&mut self, dirty: bool) -> Result<()> {
        let (at, bit) = match self.fat_type() {
            None => (106, 2u8),
            Some(FatType::Fat32) => (65, 1),
            Some(_) => (37, 1),
        };
        let mut b = [0u8; 4096];
        let b = b.get_mut(..self.ss).ok_or(Error::OutOfRange)?;
        self.dev().read_at(0, b)?;
        b[at] = if dirty { b[at] | bit } else { b[at] & !bit };
        self.dev().write_at(0, b)?;
        self.unflushed = true;
        Ok(())
    }

    /// The batch is on the device.
    fn committed(&mut self, plans: Vec<Plan>) {
        for p in plans {
            let Some(n) = self.nodes.get_mut(&p.ino) else { continue };
            n.first = p.first;
            if n.ext.is_some() {
                n.nfc = p.nc > 0 && !p.chained;
                n.dc = p.nc;
                n.cut = false;
                self.mem_only = self.mem_only.saturating_sub((p.nc - p.dc) as u64);
            }
        }
        self.dirty.clear();
        let mut ok = true;
        if !self.frees.is_empty() {
            self.free_gen += 1;
        }
        if let Some(m) = &mut self.map {
            for (c, n) in self.frees.drain(..) {
                ok &= m.release(c, n);
            }
        }
        self.freed = 0;
        self.fresh.clear();
        self.del_slots.clear();
        self.del_names.clear();
        self.dir_moved = false;
        for (d, s, n) in core::mem::take(&mut self.give) {
            if let Some(f) = self.dirs.get_mut(&d).and_then(|m| m.free.as_mut()) {
                f.give(s, n);
            }
        }
        self.st().clear();
        if !ok {
            // a cluster was free already: two files shared it, nothing here can be trusted
            self.dead = true;
        }
    }

    /// Mark the volume clean when the device has everything: `idle` = only if nothing happened since the last call with it.
    pub fn mark_clean(&mut self, idle: bool) -> Result<()> {
        let same = core::mem::replace(&mut self.seen_activity, self.activity) == self.activity;
        if self.dead || !self.flag_set || self.was_dirty || (idle && !same) || self.pending() || !self.orphans.is_empty() || !self.gaps.is_empty() {
            return Ok(());
        }
        let r = self.barrier().and_then(|_| self.write_flag(false)).and_then(|_| self.barrier());
        if r.is_err() {
            self.dead = true;
            return Err(Error::Io);
        }
        self.flag_set = false;
        Ok(())
    }
}
