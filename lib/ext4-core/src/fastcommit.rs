//! Fast commits: the changes since the last full transaction, logged as operations on files and names instead of as blocks.
//!
//! They are laid over the volume in memory, nothing is written. [`scan`] keeps the part of the area that ends in a valid tail; [`Overlay`]
//! holds what differs from the volume below: inodes, pieces of file maps, names, and directories that exist only here. The
//! readers of `fs`, `map` and `dir` ask it first. Everything is applied in the order of the log, as Linux does at its mount, and applying it to a volume
//! on which Linux stopped in the middle of the same work gives the same result.
use alloc::collections::BinaryHeap;
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::inode::*;
use crate::map::{Kind, Run};
use crate::util::*;
use crate::BlockDev;

const ADD_RANGE: u16 = 1;
const DEL_RANGE: u16 = 2;
const CREAT: u16 = 3;
const LINK: u16 = 4;
const UNLINK: u16 = 5;
const INODE: u16 = 6;
const PAD: u16 = 7;
const TAIL: u16 = 8;
const HEAD: u16 = 9;

/// Most bytes of the area that are read (mke2fs makes it 256 blocks). They stay in memory while the volume is mounted, and working them in takes
/// about five times as much for a moment.
const AREA_MAX: usize = 8 << 20;
const BLOCKS: u64 = 1 << 32;
const UNWRITTEN: u64 = 1 << 63;
const HOLE: u64 = u64::MAX;
/// Listing positions of the names that only the log has: after every position in a directory's blocks.
pub(crate) const COOKIES: u64 = 1 << 62;

/// The next tag of block `b` at `o`: (tag, value).
fn tag(b: &[u8], o: usize, inode_size: usize) -> Option<(u16, &[u8])> {
    let (t, len) = (le16(b, o).ok()?, le16(b, o + 2).ok()? as usize);
    let v = sub(b, o + 4, len).ok()?;
    let ok = match t {
        ADD_RANGE => len == 16,
        DEL_RANGE => len == 12,
        CREAT | LINK | UNLINK => (9..=8 + 255).contains(&len),
        INODE => (4 + 128..=4 + inode_size).contains(&len),
        PAD => true,
        TAIL => len >= 8,
        HEAD => len == 8,
        _ => false,
    };
    ok.then_some((t, v))
}

/// Read the area of `blocks` blocks through `read` and return what counts of it: whole blocks, up to the last one that ends in a valid tail
/// of transaction `tid`. Empty: there are no fast commits. What follows the last tail was still being written, nobody was told that it is safe.
pub(crate) fn scan(mut read: impl FnMut(u64, &mut [u8]) -> Result<()>, blocks: u64, bs: usize, inode_size: usize, tid: u32) -> Result<Vec<u8>> {
    let mut d: Vec<u8> = Vec::new();
    let (mut keep, mut sum) = (0, 0);
    'area: for i in 0..blocks {
        let at = d.len();
        d.try_reserve(bs).map_err(|_| Error::NoMem)?;
        d.resize(at + bs, 0);
        let b = d.get_mut(at..).ok_or(Error::NoMem)?;
        read(i, b)?;
        if i == 0 && le16(b, 0)? != HEAD {
            break;
        }
        let mut o = 0;
        while o + 4 <= bs {
            let Some((t, v)) = tag(b, o, inode_size) else { break 'area };
            let all = sub(b, o, 4 + v.len())?;
            match t {
                HEAD => {
                    if le32(v, 4)? != tid {
                        break 'area; // left over from an older transaction
                    }
                    if le32(v, 0)? != 0 {
                        return Err(Error::Unsupported("fast commit features (mount it on Linux once)"));
                    }
                    sum = crc32c(sum, all);
                }
                TAIL => {
                    if le32(v, 0)? != tid || le32(v, 4)? != crc32c(sum, sub(b, o, 8)?) {
                        break 'area;
                    }
                    // the last tag that counts; a tail reaches to the end of its block
                    keep = at + bs;
                    sum = 0;
                    if o + 4 + v.len() != bs {
                        return Err(Error::Corrupt("fast commit tail"));
                    }
                }
                _ => sum = crc32c(sum, all),
            }
            o += 4 + v.len();
        }
        if d.len() >= AREA_MAX {
            return Err(Error::Unsupported("too many fast commits (mount it on Linux once)"));
        }
    }
    d.truncate(keep);
    Ok(d)
}

/// A logged inode: its bytes in the area. `keep`: the volume holds an older state of the same file, whose block map and attributes go on.
struct Ino {
    ino: u32,
    at: u32,
    len: u32,
    keep: bool,
}
/// File blocks `lblk..lblk + len` of `ino` are at `at` (volume block, UNWRITTEN) or gone (HOLE).
#[derive(Clone, Copy)]
struct Seg {
    ino: u32,
    lblk: u32,
    len: u64,
    at: u64,
}
/// A name in `dir`; `child` 0: the volume has it, but it is gone.
struct Name {
    dir: u32,
    child: u32,
    at: u32,
    len: u8,
    ft: u8,
}
/// A directory the log made. Its blocks were not logged, its names were.
struct Fresh {
    dir: u32,
    parent: u32,
    seq: u32,
}

/// What the fast commits change. Every table is sorted by its first fields; the values are places in `d`.
#[derive(Default)]
pub(crate) struct Overlay {
    d: Vec<u8>,
    inos: Vec<Ino>,
    segs: Vec<Seg>,
    fresh: Vec<Fresh>,
    names: Vec<Name>,
    links: Vec<(u32, u16)>,
    /// Fast commits (tails).
    pub(crate) commits: u32,
}

struct InoOp {
    ino: u32,
    seq: u32,
    /// Ranges of this inode logged right before belong to it; they begin here.
    run: u32,
    at: u32,
    len: u32,
}
struct SegOp {
    s: Seg,
    seq: u32,
}
struct NameOp {
    dir: u32,
    child: u32,
    seq: u32,
    at: u32,
    len: u8,
    add: bool,
}

fn text(d: &[u8], at: u32, len: u8) -> &[u8] { d.get(at as usize..at as usize + len as usize).unwrap_or(&[]) }

impl Overlay {
    pub(crate) fn is_empty(&self) -> bool { self.commits == 0 }

    /// What backs `lblk` of `ino`, or for how many blocks from there on the volume's own map counts.
    pub(crate) fn range(&self, ino: u32, lblk: u64) -> core::result::Result<Run, u64> {
        let i = self.segs.partition_point(|s| (s.ino, s.lblk as u64) <= (ino, lblk));
        if let Some(s) = i.checked_sub(1).and_then(|i| self.segs.get(i)).filter(|s| s.ino == ino) {
            let into = lblk - s.lblk as u64;
            if into < s.len {
                let kind = match s.at {
                    HOLE => Kind::Hole,
                    a if a & UNWRITTEN != 0 => Kind::Unwritten,
                    a => Kind::Data(a + into),
                };
                return Ok(Run { len: s.len - into, kind });
            }
        }
        Err(self.segs.get(i).filter(|s| s.ino == ino).map_or(u64::MAX, |s| s.lblk as u64 - lblk))
    }

    /// The parent of a directory that exists only in the log.
    pub(crate) fn fresh(&self, dir: u32) -> Option<u32> { self.fresh_op(dir).map(|f| f.parent) }
    fn fresh_op(&self, dir: u32) -> Option<&Fresh> { self.fresh.binary_search_by_key(&dir, |f| f.dir).ok().and_then(|i| self.fresh.get(i)) }

    fn name_pos(&self, dir: u32, name: &[u8]) -> core::result::Result<usize, usize> {
        self.names.binary_search_by(|n| n.dir.cmp(&dir).then_with(|| text(&self.d, n.at, n.len).cmp(name)))
    }
    /// The inode `name` has in `dir` (0: it is gone); None: as on the volume.
    pub(crate) fn name(&self, dir: u32, name: &[u8]) -> Option<u32> { self.name_pos(dir, name).ok().and_then(|i| self.names.get(i)).map(|n| n.child) }

    /// Does the log change any name of `dir`?
    pub(crate) fn changes(&self, dir: u32) -> bool {
        self.names.get(self.names.partition_point(|n| n.dir < dir)).is_some_and(|n| n.dir == dir)
    }
    /// The added names of `dir` from position `cookie` on: (name, inode, type, position after it).
    pub(crate) fn added(&self, dir: u32, cookie: u64) -> impl Iterator<Item = (&[u8], u32, u8, u64)> {
        let first = self.names.partition_point(|n| n.dir < dir).max(usize::try_from(cookie.saturating_sub(COOKIES)).unwrap_or(usize::MAX));
        self.names.iter().enumerate().skip(first).take_while(move |(_, n)| n.dir == dir).filter(|(_, n)| n.child != 0)
            .map(|(i, n)| (text(&self.d, n.at, n.len), n.child, n.ft, COOKIES + i as u64 + 1))
    }
}

impl<D: BlockDev> Fs<D> {
    /// Lay the logged operations `d` (from [`scan`]) over the volume. The full transactions are in place already.
    pub(crate) fn lay_over(&mut self, d: Vec<u8>) -> Result<()> {
        if d.is_empty() {
            return Ok(());
        }
        let (mut inos, mut segs, mut names, mut fresh) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut seq, mut commits) = (0u32, 0u32);
        let mut run = (0u32, 0u32); // the inode whose ranges are being logged, and since when
        let bs = self.sb.block_size();
        for (n, b) in d.chunks_exact(bs).enumerate() {
            let mut o = 0;
            while o + 4 <= bs {
                let Some((t, v)) = tag(b, o, self.sb.inode_size as usize) else { return Err(Error::Corrupt("fast commit")) };
                let at = (n * bs + o + 4) as u32; // below AREA_MAX
                o += 4 + v.len();
                seq += 1;
                if matches!(t, HEAD | PAD) {
                    continue;
                }
                if t == TAIL {
                    commits += 1;
                    run = (0, 0);
                    continue;
                }
                let ino = le32(v, 0)?;
                match t {
                    ADD_RANGE | DEL_RANGE => {
                        let (lblk, len, to) = if t == DEL_RANGE {
                            (le32(v, 4)?, le32(v, 8)? as u64, HOLE)
                        } else {
                            let start = le32(v, 12)? as u64 | (le16(v, 10)? as u64) << 32;
                            match le16(v, 8)? as u64 {
                                l if l > 32768 => (le32(v, 4)?, l - 32768, start | UNWRITTEN),
                                l => (le32(v, 4)?, l, start),
                            }
                        };
                        if lblk as u64 + len > BLOCKS || (to != HOLE && !self.sb.block_ok(to & !UNWRITTEN, len.max(1))) {
                            return Err(Error::Corrupt("fast commit: file range"));
                        }
                        if run.0 != ino {
                            run = (ino, seq);
                        }
                        if len != 0 {
                            push(&mut segs, SegOp { s: Seg { ino, lblk, len, at: to }, seq })?;
                        }
                        continue;
                    }
                    INODE => push(&mut inos, InoOp { ino, seq, run: if run.0 == ino { run.1 } else { seq }, at: at + 4, len: v.len() as u32 - 4 })?,
                    _ => {
                        let (child, name) = (le32(v, 4)?, v.get(8..).unwrap_or(&[]));
                        if child == 0 || name.contains(&0) || name.contains(&b'/') || name == b"." || name == b".." {
                            return Err(Error::Corrupt("fast commit: name"));
                        }
                        push(&mut names, NameOp { dir: ino, child, seq, at: at + 8, len: name.len() as u8, add: t != UNLINK })?;
                        if t == CREAT {
                            push(&mut fresh, Fresh { dir: child, parent: ino, seq })?;
                        }
                    }
                }
                run = (0, 0);
            }
        }
        let resets = self.lay_inodes(d, &mut inos)?;
        self.replay.fast.commits = commits;
        self.replay.fast.segs = flatten(segs, &resets)?;
        // the newest making of every directory, as far as the inode still is one
        fresh.sort_unstable_by_key(|f| (f.dir, core::cmp::Reverse(f.seq)));
        fresh.dedup_by_key(|f| f.dir);
        let mut err = None;
        fresh.retain(|f| match self.inode_any(f.dir) {
            Ok(ip) => ip.is_dir(),
            Err(e) => {
                if e != Error::Stale && err.is_none() {
                    err = Some(e);
                }
                false
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        self.replay.fast.fresh = fresh;
        let (names, links) = self.lay_names(names)?;
        (self.replay.fast.names, self.replay.fast.links) = (names, links);
        Ok(())
    }

    /// The last state of every logged inode. Returns (inode, seq): file ranges logged before `seq` belong to a file that is gone.
    fn lay_inodes(&mut self, d: Vec<u8>, ops: &mut [InoOp]) -> Result<Vec<(u32, u32)>> {
        ops.sort_unstable_by_key(|o| (o.ino, o.seq));
        let (mut out, mut resets) = (Vec::new(), Vec::new());
        for g in ops.chunk_by(|a, b| a.ino == b.ino) {
            let Some(last) = g.last() else { continue };
            let below = match self.inode_bytes(last.ino).and_then(|b| Inode::parse_any(&self.sb, last.ino, &b)) {
                Ok(ip) => Some(ip.generation),
                Err(Error::Stale) => None,
                Err(e) => return Err(e),
            };
            // a new generation: the number was given to another file, and nothing of the former one counts
            let (mut gen, mut keep) = (below, below.is_some());
            for o in g {
                let new = Some(le32(&d, o.at as usize + 0x64)?);
                if new != gen {
                    (gen, keep) = (new, false);
                    resets.pop_if(|r: &mut (u32, u32)| r.0 == o.ino);
                    push(&mut resets, (o.ino, o.run))?;
                }
            }
            push(&mut out, Ino { ino: last.ino, at: last.at, len: last.len, keep })?;
        }
        (self.replay.fast.d, self.replay.fast.inos) = (d, out);
        Ok(resets)
    }

    /// An inode as the fast commits leave it; None: they do not name it.
    pub(crate) fn fast_inode(&self, ino: u32) -> Result<Option<Inode>> {
        let f = &self.replay.fast;
        let e = f.inos.binary_search_by_key(&ino, |e| e.ino).ok().and_then(|i| f.inos.get(i));
        let mut ip = match e {
            None => return Ok(None),
            Some(e) => {
                if ino == 0 || ino > self.sb.inodes_count {
                    return Err(Error::Stale);
                }
                let new = sub(&f.d, e.at as usize, e.len as usize)?;
                let mut b = if e.keep { self.inode_bytes(ino)? } else { zeroed(self.sb.inode_size as usize)? };
                put(&mut b, 0, sub(new, 0, 0x28)?)?;
                put(&mut b, 0x64, new.get(0x64..).unwrap_or(&[]))?;
                let (flags, kind) = (le32(new, 0x20)?, le16(new, 0)? & S_IFMT);
                if flags & FL_EXTENTS != 0 {
                    // The logged ranges complete the older tree. A tree that is in the logged inode does not count: its lower levels were not logged.
                    if le16(&b, 0x28)? != crate::map::EXT_MAGIC {
                        wr(&mut b, 0x28, 60)?.fill(0);
                        put16(&mut b, 0x28, crate::map::EXT_MAGIC)?;
                        put16(&mut b, 0x2C, 4)?;
                    }
                } else if flags & FL_INLINE_DATA != 0 || kind != S_IFREG {
                    // the content, the target of a short link, the number of a device
                    put(&mut b, 0x28, sub(new, 0x28, 60)?)?;
                }
                // its checksum is that of the area
                Inode::parse_unsealed(&self.sb, ino, &b)?
            }
        };
        if ip.nlink == 0 {
            return Err(Error::Stale);
        }
        self.fast_links(&mut ip);
        Ok(Some(ip))
    }

    /// The link count of a directory that got or lost directories: the log has only their names.
    pub(crate) fn fast_links(&self, ip: &mut Inode) {
        let l = &self.replay.fast.links;
        if let Some(e) = l.binary_search_by_key(&ip.ino, |e| e.0).ok().and_then(|i| l.get(i)) {
            ip.nlink = e.1;
        }
    }

    /// The names that differ from the volume, and the link counts of the directories with such names.
    fn lay_names(&self, mut ops: Vec<NameOp>) -> Result<(Vec<Name>, Vec<(u32, u16)>)> {
        let f = &self.replay.fast;
        let key = |o: &NameOp| text(&f.d, o.at, o.len);
        ops.sort_unstable_by(|a, b| a.dir.cmp(&b.dir).then_with(|| key(a).cmp(key(b))).then(a.seq.cmp(&b.seq)));
        let (mut out, mut links) = (Vec::new(), Vec::new());
        for of_dir in ops.chunk_by(|a, b| a.dir == b.dir) {
            let Some(dir) = of_dir.first().map(|o| o.dir) else { continue };
            let ip = match self.inode_any(dir) {
                Ok(ip) if ip.is_dir() => ip,
                // The directory was removed later on, and its number may belong to a file now.
                Ok(_) | Err(Error::Stale) => continue,
                Err(e) => return Err(e),
            };
            let made = f.fresh_op(dir).map(|n| n.seq);
            let mut subdirs = 0i64;
            for g in of_dir.chunk_by(|a, b| key(a) == key(b)) {
                let Some(first) = g.first() else { continue };
                let below = match made {
                    Some(_) => 0,
                    None => match self.locate(&ip, key(first)) {
                        Ok((i, _)) => i,
                        Err(Error::NotFound) => 0,
                        Err(e) => return Err(e),
                    },
                };
                let mut now = below;
                for o in g.iter().filter(|o| made.is_none_or(|m| o.seq > m)) {
                    match o.add {
                        true if now == 0 => now = o.child,
                        false if now == o.child => now = 0,
                        _ => {} // done already: Linux began to work this log in
                    }
                }
                let mut ft = 0;
                if now != 0 && now != below {
                    match self.inode(now) {
                        Ok(c) => ft = ftype_of(c.kind()),
                        // made and removed, with a second name in between
                        Err(Error::Stale) => now = 0,
                        Err(e) => return Err(e),
                    }
                }
                if now == below {
                    continue;
                }
                if now != 0 && ft == crate::dir::ftype::DIR {
                    subdirs += 1;
                }
                if below != 0 {
                    // as the volume has it: the number may be in use again
                    let was = self.inode_bytes(below).and_then(|b| Inode::parse_any(&self.sb, below, &b));
                    subdirs -= was.is_ok_and(|w| w.is_dir()) as i64;
                }
                push(&mut out, Name { dir, child: now, at: first.at, len: first.len, ft })?;
            }
            // 1: more than the field can count
            let n = if made.is_some() { 2 } else { ip.nlink as i64 };
            if n != 1 && subdirs != 0 {
                push(&mut links, (dir, match n + subdirs { n if n >= 65000 => 1, n => n.max(2) as u16 }))?;
            } else if made.is_some() {
                push(&mut links, (dir, 2))?;
            }
        }
        Ok((out, links))
    }
}

/// The stored type of a directory entry for an inode of `kind`.
fn ftype_of(kind: u16) -> u8 {
    match kind {
        S_IFREG => 1,
        S_IFDIR => crate::dir::ftype::DIR,
        0o020000 => 3,
        0o060000 => 4,
        0o010000 => 5,
        0o140000 => 6,
        S_IFLNK => 7,
        _ => 0,
    }
}

/// The ranges without overlaps: of all that name a block the one logged last counts.
fn flatten(mut ops: Vec<SegOp>, resets: &[(u32, u32)]) -> Result<Vec<Seg>> {
    ops.retain(|o| resets.binary_search_by_key(&o.s.ino, |r| r.0).ok().and_then(|i| resets.get(i)).is_none_or(|r| o.seq >= r.1));
    ops.sort_unstable_by_key(|o| (o.s.ino, o.s.lblk, o.seq));
    let mut out: Vec<Seg> = Vec::new();
    // (seq, place in the group) of the ranges that began and may go on
    let mut open: BinaryHeap<(u32, usize)> = BinaryHeap::new();
    for g in ops.chunk_by(|a, b| a.s.ino == b.s.ino) {
        open.clear();
        let (mut next, mut pos) = (0, 0u64);
        loop {
            while let Some(o) = g.get(next).filter(|o| o.s.lblk as u64 <= pos) {
                open.try_reserve(1).map_err(|_| Error::NoMem)?;
                open.push((o.seq, next));
                next += 1;
            }
            let Some(s) = open.peek().and_then(|t| g.get(t.1)).map(|o| o.s) else {
                match g.get(next) {
                    Some(o) => pos = o.s.lblk as u64,
                    None => break,
                }
                continue;
            };
            let into = pos - s.lblk as u64;
            if into >= s.len {
                open.pop();
                continue;
            }
            let mut end = s.lblk as u64 + s.len;
            if let Some(o) = g.get(next) {
                end = end.min(o.s.lblk as u64);
            }
            let plain = s.at & UNWRITTEN == 0;
            let at = if plain { s.at + into } else { s.at };
            match out.last_mut() {
                Some(l) if l.ino == s.ino && l.lblk as u64 + l.len == pos && if plain { l.at & UNWRITTEN == 0 && l.at + l.len == at } else { l.at == at } => l.len += end - pos,
                _ => push(&mut out, Seg { ino: s.ino, lblk: pos as u32, len: end - pos, at })?, // pos < BLOCKS
            }
            pos = end;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    extern crate std;

    /// Against a map with one entry per block.
    #[test]
    fn ranges_like_a_block_map() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x % n };
        for round in 0..300 {
            let mut m: BTreeMap<(u32, u64), Kind> = BTreeMap::new();
            let mut ops = Vec::new();
            let reset = rnd(20) as u32;
            for seq in 0..rnd(40) as u32 {
                let (ino, lblk, len, p) = (11 + rnd(3) as u32, rnd(60), 1 + rnd(30), 100 + rnd(50));
                let at = match rnd(3) { 0 => HOLE, 1 => p | UNWRITTEN, _ => p };
                ops.push(SegOp { s: Seg { ino, lblk: lblk as u32, len, at }, seq });
                if ino == 12 && seq < reset { continue; }
                for i in 0..len {
                    m.insert((ino, lblk + i), match at { HOLE => Kind::Hole, a if a & UNWRITTEN != 0 => Kind::Unwritten, a => Kind::Data(a + i) });
                }
            }
            let o = Overlay { segs: flatten(ops, &[(12, reset)]).unwrap(), ..Default::default() };
            for ino in 10..15 {
                for l in 0..100u64 {
                    match (o.range(ino, l), m.get(&(ino, l))) {
                        (Ok(r), Some(k)) => {
                            assert_eq!(r.kind, *k, "round {round}, {ino} {l}");
                            for i in 0..r.len {
                                let want = match r.kind { Kind::Data(p) => Kind::Data(p + i), k => k };
                                assert_eq!(m.get(&(ino, l + i)), Some(&want));
                            }
                        }
                        (Err(n), None) => for i in 0..n.min(100) { assert!(!m.contains_key(&(ino, l + i))) },
                        (r, k) => panic!("round {round}, {ino} {l}: {r:?} {k:?}"),
                    }
                }
            }
        }
    }
}
