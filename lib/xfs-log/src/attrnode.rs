//! Extended attributes in the node form: more than one leaf block, found through a da btree (`da.rs`) whose root is file block 0 of
//! the attribute fork. Remote values lie between the tree's blocks, wherever the fork had a hole.
//!
//! Written from the book ("Extended Attributes", "Variable Length Record B+trees"); no Linux/xfsprogs source.
//!
//! As in the other forms a change is planned on copies, the new blocks are allocated first (a failure is undone before anything
//! else changed), and all of it is one transaction. A leaf block that changes is written compactly, so it has one free region. An
//! entry flagged as incomplete, which Linux can leave after a crash, stays as it is and is never found
//! (but the recovery removes the ones of the pointer change that it finishes, `attr::ParentWork`).
//!
//! A short form that would need more than one leaf becomes a tree at once: its entries go into a new one.
//!
//! Limits: a fork that would come near 65535 extents does not grow. Filesystem blocks below 4 KiB: refused.
use crate::attr::*;
use crate::da::{cnt, hdr, Blocks, Da, DaLeaf, Path, Src, St};
use crate::dirnode::stamp_id;
use crate::*;
use alloc::vec;
use alloc::vec::Vec;
use core::marker::PhantomData;
use xfs_core::allocfmt::RMAP_ATTR_FORK;
use xfs_core::attr::*;
use xfs_core::dir::{ATTR3_LEAF_MAGIC, DA3_NODE_MAGIC};
use xfs_core::inode::*;
use xfs_core::util::*;

/// Most blocks of an attribute fork that one transaction frees: each of them is logged as cancelled (`shorten`).
pub const FREE_BLOCKS: u64 = 512;
/// Most extents that it frees: every roll logs the intents of what is left again.
const FREE_EXTS: usize = 256;
/// The biggest entry with its value in the leaf (name and value, `local_size`). Linux keeps up to three quarters of a block there;
/// a leaf that holds one of those still has room for one of ours, so a full leaf always has two entries to divide.
/// (An entry of the short form, 255 bytes of name and of value, is one that stays.)
pub(crate) const LOCAL_MAX: usize = 516;
const TOO_BIG: LogError = LogError::Unsupported("attribute fork cannot grow");
const HDR: usize = ATTR3_LEAF_HDR_SIZE;
const ENT: usize = 8;

/// Entry `i` of a leaf: hash, flags, and where its name and value lie.
struct Ent {
    hash: u32,
    flags: u8,
    at: usize,
    len: usize,
}

/// None: the entry points outside the block.
fn entry(b: &[u8], i: usize) -> Option<Ent> {
    let o = HDR + ENT * i;
    let (at, flags) = (be16(b, o + 4) as usize, b[o + 6]);
    if at < HDR || at + if flags & ATTR_LOCAL != 0 { 3 } else { 9 } > b.len() {
        return None;
    }
    let len = if flags & ATTR_LOCAL != 0 { local_size(b[at + 2] as usize, be16(b, at) as usize) } else { remote_size(b[at + 8] as usize) };
    (at + len <= b.len()).then(|| Ent { hash: be32(b, o), flags, at, len })
}
fn name_of<'a>(b: &'a [u8], e: &Ent) -> &'a [u8] {
    if e.flags & ATTR_LOCAL != 0 { &b[e.at + 3..e.at + 3 + b[e.at + 2] as usize] } else { &b[e.at + 9..e.at + 9 + b[e.at + 8] as usize] }
}
/// The value of an entry that has it in the leaf.
fn value_of<'a>(b: &'a [u8], e: &Ent) -> Option<&'a [u8]> {
    let v = e.at + 3 + b[e.at + 2] as usize;
    if e.flags & ATTR_LOCAL != 0 { b.get(v..v + be16(b, e.at) as usize) } else { None }
}
/// Bytes of the block that its entries need.
fn used(b: &[u8]) -> usize {
    HDR + (0..cnt(b)).filter_map(|i| entry(b, i)).map(|e| ENT + e.len).sum::<usize>()
}

/// Make the body of leaf `b` from `ents` (hash, flags, name and value bytes), in hash order. They must fit.
fn fill(b: &mut [u8], ents: &[(u32, u8, &[u8])]) {
    b[56..].fill(0);
    let (mut top, bs) = (b.len(), b.len());
    for (i, (h, flags, bytes)) in ents.iter().enumerate() {
        top -= bytes.len();
        b[top..top + bytes.len()].copy_from_slice(bytes);
        let o = HDR + ENT * i;
        b[o..o + 4].copy_from_slice(&h.to_be_bytes());
        b[o + 4..o + 6].copy_from_slice(&(top as u16).to_be_bytes());
        b[o + 6] = *flags;
    }
    let base = HDR + ENT * ents.len();
    for (o, v) in [(56, ents.len()), (58, bs - top), (60, top), (64, base), (66, top - base)] {
        b[o..o + 2].copy_from_slice(&(v as u16).to_be_bytes());
    }
}
/// The entries of `b` as `fill` takes them.
fn raw(b: &[u8]) -> Vec<(u32, u8, &[u8])> {
    (0..cnt(b)).filter_map(|i| entry(b, i)).map(|e| (e.hash, e.flags, &b[e.at..e.at + e.len])).collect()
}

/// Attribute leaf blocks for the tree.
pub(crate) struct ALeaf;
impl DaLeaf for ALeaf {
    const MAGIC: u16 = ATTR3_LEAF_MAGIC;
    fn check(b: &[u8]) -> bool {
        let n = cnt(b);
        HDR + ENT * n <= b.len() && (0..n).all(|i| entry(b, i).is_some_and(|e| e.at >= HDR + ENT * n)) && used(b) <= b.len()
    }
    fn last_hash(b: &[u8]) -> u32 {
        cnt(b).checked_sub(1).map_or(0, |i| be32(b, HDR + ENT * i))
    }
    fn is_empty(b: &[u8]) -> bool {
        cnt(b) == 0
    }
    fn is_full(b: &[u8]) -> bool {
        cnt(b) > 1 && used(b) + ENT + LOCAL_MAX > b.len()
    }
    fn is_small(b: &[u8]) -> bool {
        used(b) < b.len() * 3 / 8
    }
    // (an insertion writes the block compactly anyway)
    fn tidy(_: &mut [u8]) -> bool {
        false
    }
    fn split(l: &mut [u8], r: &mut [u8]) {
        let old = l.to_vec();
        let e = raw(&old);
        let half = e.iter().map(|x| ENT + x.2.len()).sum::<usize>() / 2;
        let (mut at, mut sum) = (0, 0);
        while at < e.len() && sum < half {
            sum += ENT + e[at].2.len();
            at += 1;
        }
        let at = at.clamp(1, e.len().max(2) - 1).min(e.len());
        fill(l, &e[..at]);
        fill(r, &e[at..]);
    }
    fn join(l: &mut [u8], r: &mut [u8]) -> bool {
        if used(l) + used(r) - HDR > l.len() * 3 / 4 {
            return false;
        }
        let (a, b) = (l.to_vec(), r.to_vec());
        let mut e = raw(&a);
        e.extend(raw(&b));
        fill(l, &e);
        true
    }
}

fn da(brk: u32) -> Da<ALeaf> {
    Da { root: 0, end: u32::MAX as u64, brk, t: PhantomData }
}

/// An attribute that was found.
struct Hit {
    path: Path,
    idx: usize,
    /// First file block and length of a value outside the leaf.
    rem: Option<(u32, u32)>,
}

/// `key`: only an entry with this value (parent pointers).
fn find<S: Src>(xl: &S, bl: &Blocks, ns: u8, name: &[u8], key: Option<&[u8]>) -> Result<Option<Hit>> {
    let (t, h) = (da(0), attr_hash(ns & !ATTR_INCOMPLETE, name, key.unwrap_or(&[])));
    let mut path = t.descend(xl, bl, h)?;
    loop {
        let b = bl.peek(xl, path.leaf)?;
        for i in 0..cnt(&b) {
            let e = entry(&b, i).ok_or(LogError::Corrupt("attr: entry outside the block"))?;
            if e.hash > h {
                return Ok(None);
            }
            if e.hash == h && e.flags & !ATTR_LOCAL == ns && name_of(&b, &e) == name && key.is_none_or(|k| value_of(&b, &e) == Some(k)) {
                let rem = (e.flags & ATTR_LOCAL == 0).then(|| (be32(&b, e.at), be32(&b, e.at + 4)));
                return Ok(Some(Hit { path, idx: i, rem }));
            }
        }
        drop(b);
        // names of one hash can go on in the next leaf
        if !t.next(xl, bl, &mut path)? {
            return Ok(None);
        }
    }
}

fn remove_at<S: Src>(xl: &S, bl: &mut Blocks, t: &Da<ALeaf>, hit: &Hit) -> Result<()> {
    let b = bl.edit(xl, hit.path.leaf)?;
    let old = try_bytes(b)?;
    let mut e = raw(&old);
    e.remove(hit.idx);
    fill(b, &e);
    t.shrunk(xl, bl, &hit.path)
}

fn insert<S: Src>(xl: &S, bl: &mut Blocks, t: &Da<ALeaf>, hash: u32, flags: u8, bytes: &[u8]) -> Result<()> {
    let p = t.room(xl, bl, hash)?;
    let b = bl.edit(xl, p.leaf)?;
    if used(b) + ENT + bytes.len() > b.len() {
        return Err(LogError::Corrupt("attr: no room after splitting"));
    }
    let old = try_bytes(b)?;
    let mut e = raw(&old);
    let i = e.partition_point(|x| x.0 < hash);
    e.insert(i, (hash, flags, bytes));
    fill(b, &e);
    let h = ALeaf::last_hash(b);
    t.fix_up(xl, bl, &p.nodes, h)
}

/// The tree of `ino` when its attributes are in the node form, or in one leaf with an entry Linux left half done (it stays, as after
/// a recovery by Linux: only this path steps over it). Unwritten forms and damage are left to `attr_load`.
fn open<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Option<(Blocks, Fork)>> {
    let ip = xl.inode_view(ino)?;
    if ip[82] == 0 || !matches!(ip[83], FMT_EXTENTS | FMT_BTREE) || anext(&ip) == 0 {
        return Ok(None);
    }
    let fk = load_attr(xl, ino)?;
    let Some(e) = fk.exts.first().filter(|e| e.off == 0) else { return Ok(None) };
    let mut b = try_zeroed(xl.sb.blocksize as usize)?;
    xl.read_cached(xl.sb.fsb_daddr(e.fsb), &mut b)?;
    let half = || be16(&b, 8) == ATTR3_LEAF_MAGIC && ALeaf::check(&b) && (0..cnt(&b)).filter_map(|i| entry(&b, i)).any(|e| e.flags & ATTR_INCOMPLETE != 0);
    if be16(&b, 8) != DA3_NODE_MAGIC && !half() {
        return Ok(None);
    }
    Ok(Some((Blocks::new(ino, b.len(), fk.try_clone_exts()?), fk)))
}

/// Is there an entry of these flags, name and value in the blocks of the attribute fork (`flags` with ATTR_INCOMPLETE: a flagged one)?
pub(crate) fn has<D: LogDev>(xl: &XLog<D>, ino: u64, flags: u8, name: &[u8], key: &[u8]) -> Result<bool> {
    let ip = xl.inode_view(ino)?;
    if ip[82] == 0 || !matches!(ip[83], FMT_EXTENTS | FMT_BTREE) || anext(&ip) == 0 {
        return Ok(false);
    }
    let fk = load_attr(xl, ino)?;
    Ok(find(xl, &Blocks::new(ino, xl.sb.blocksize as usize, fk.exts), flags, name, Some(key))?.is_some())
}

/// Are the attributes of `ino` in the node form?
pub(crate) fn is_node<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<bool> {
    Ok(open(xl, ino)?.is_some())
}

/// The value of one attribute. The outer None: not in the node form.
#[allow(clippy::type_complexity)]
pub(crate) fn get<D: LogDev>(xl: &XLog<D>, ino: u64, ns: u8, name: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
    let Some((bl, fk)) = open(xl, ino)? else { return Ok(None) };
    let Some(h) = find(xl, &bl, ns, name, None)? else { return Ok(Some(None)) };
    if let Some((vb, vl)) = h.rem {
        return read_remote(xl, ino, &fk, vb, vl as usize).map(|v| Some(Some(v)));
    }
    let b = bl.peek(xl, h.path.leaf)?;
    let e = entry(&b, h.idx).ok_or(LogError::Corrupt("attr: entry outside the block"))?;
    let v = value_of(&b, &e).ok_or(LogError::Corrupt("attr: value outside the block"))?;
    Ok(Some(Some(try_bytes(v)?)))
}

/// `f` gets flags (namespace), name and value (empty when it is not in the leaf) of every attribute, in hash order. False: not in the node form. Holds one leaf in memory.
pub(crate) fn each<D: LogDev>(xl: &XLog<D>, ino: u64, f: &mut dyn FnMut(u8, &[u8], &[u8]) -> Result<()>) -> Result<bool> {
    let Some((bl, _)) = open(xl, ino)? else { return Ok(false) };
    let t = da(0);
    let mut p = t.first(xl, &bl)?;
    loop {
        let b = bl.peek(xl, p.leaf)?;
        for e in (0..cnt(&b)).filter_map(|i| entry(&b, i)).filter(|e| e.flags & ATTR_INCOMPLETE == 0) {
            f(e.flags & !ATTR_LOCAL, name_of(&b, &e), value_of(&b, &e).unwrap_or(&[]))?;
        }
        drop(b);
        if !t.next(xl, &bl, &mut p)? {
            return Ok(true);
        }
    }
}

/// Where an entry's value is kept, and the entry's bytes as a leaf has them (the block of a value outside is still 0).
fn pack(name: &[u8], v: &[u8]) -> Result<(bool, Vec<u8>)> {
    let local = local_size(name.len(), v.len()) <= LOCAL_MAX;
    let mut e = try_zeroed(if local { local_size(name.len(), v.len()) } else { remote_size(name.len()) })?;
    if local {
        e[..2].copy_from_slice(&(v.len() as u16).to_be_bytes());
        e[2] = name.len() as u8;
        e[3..3 + name.len()].copy_from_slice(name);
        e[3 + name.len()..3 + name.len() + v.len()].copy_from_slice(v);
    } else {
        e[4..8].copy_from_slice(&(v.len() as u32).to_be_bytes());
        e[8] = name.len() as u8;
        e[9..9 + name.len()].copy_from_slice(name);
    }
    Ok((local, e))
}

/// Plan `edits` in the tree; a single leaf at block 0, or a short form, becomes one. The caller checked the arguments. At most one
/// of the edits may have a value outside the leaf, before or after.
pub(crate) fn prepare<'v, D: LogDev>(xl: &XLog<D>, ino: u64, edits: &[Edit<'v>]) -> Result<Node<'v>> {
    let bs = xl.sb.blocksize as usize;
    if bs < 4096 {
        return Err(NODE_FORM);
    }
    let t = da(xl.dir_break);
    let ip = xl.inode_view(ino)?;
    let short = ip[82] != 0 && ip[83] == FMT_LOCAL;
    let fk = if short { new_attr_fork(xl)? } else { load_attr(xl, ino)? };
    let mut bl = Blocks::new(ino, bs, fk.try_clone_exts()?);
    if short {
        let mut root = try_zeroed(bs)?;
        root[8..10].copy_from_slice(&ATTR3_LEAF_MAGIC.to_be_bytes());
        fill(&mut root, &[]);
        bl.create(0, root)?;
        for e in &attr_load(xl, ino)?.ents {
            let (local, b) = pack(&e.name, &e.value)?;
            if !local {
                return Err(LogError::Corrupt("attr: short form entry too long"));
            }
            insert(xl, &mut bl, &t, attr_hash(e.flags, &e.name, &e.value), e.flags | ATTR_LOCAL, &b)?;
        }
    }
    // (Linux can leave a root with one child)
    t.collapse(xl, &mut bl)?;
    let (mut rmt, mut gone): (Option<(u64, &'v [u8])>, Option<(u64, u64)>) = (None, None);
    for ed in edits {
        let hit = find(xl, &bl, ed.flags, ed.name, ed.key)?;
        match (ed.value, ed.mode, &hit) {
            (Some(_), SetMode::Create, Some(_)) => return Err(LogError::Exists),
            (None, _, None) | (Some(_), SetMode::Replace, None) => return Err(LogError::NotFound),
            _ => {}
        }
        if let Some(h) = &hit {
            if let Some((vb, vl)) = h.rem.filter(|r| r.1 != 0) {
                gone = Some((vb as u64, rmt_blocks(bs, vl as usize) as u64));
            }
            remove_at(xl, &mut bl, &t, h)?;
        }
        let Some(v) = ed.value else { continue };
        let (local, e) = pack(ed.name, v)?;
        insert(xl, &mut bl, &t, attr_hash(ed.flags, ed.name, v), if local { ed.flags | ATTR_LOCAL } else { ed.flags }, &e)?;
        if !local {
            // the value goes where neither the fork nor the changed tree has a block
            let n = rmt_blocks(bs, v.len()) as u64;
            let (mut at, mut o) = (1u64, 1u64);
            while o < at + n {
                if bl.mapped(o) || fk.lookup(o).is_some() {
                    at = o + 1;
                }
                o += 1;
            }
            let h = find(xl, &bl, ed.flags, ed.name, None)?.ok_or(LogError::Corrupt("attr: a new entry is not found"))?;
            let b = bl.edit(xl, h.path.leaf)?;
            let p = entry(b, h.idx).ok_or(LogError::Corrupt("attr: entry outside the block"))?.at;
            b[p..p + 4].copy_from_slice(&(at as u32).to_be_bytes());
            rmt = Some((at, v));
        }
    }
    if be16(&bl.peek(xl, 0)?, 8) == ATTR3_LEAF_MAGIC && ALeaf::is_empty(&bl.peek(xl, 0)?) {
        // (Linux can leave a tree with one entry; ours is a single leaf long before)
        bl.drop_blk(0);
    }
    plan(xl, fk, bl, rmt, gone)
}

/// A planned change of the tree.
pub(crate) struct Node<'v> {
    pub ino: u64,
    /// The fork as it is, with room for the change.
    pub fk: Fork,
    pub need: (u32, u64, Resv),
    bl: Blocks,
    rmt: Option<(u64, &'v [u8])>,
    old: Option<(u64, u64)>,
    /// The runs that come (file block, count, in one piece) and those that go.
    come: Vec<(u64, u32)>,
    go: Vec<(u64, u64)>,
    last: bool,
    /// Bytes of the attribute fork.
    cap: usize,
    after: Fork,
    cut: Vec<Ext>,
    made: Vec<Ext>,
}

/// What it takes to write the changed tree. No block left: the attribute fork goes.
fn plan<'v, D: LogDev>(xl: &XLog<D>, mut fk: Fork, bl: Blocks, rmt: Option<(u64, &'v [u8])>, old: Option<(u64, u64)>) -> Result<Node<'v>> {
    let (ino, bs) = (bl.owner, bl.bs);
    let was = |o: u64| fk.lookup(o).is_some();
    let live = bl.cur.iter().filter(|(_, b)| b.st == St::Live).count();
    let (mut come, mut go): (Vec<(u64, u32)>, Vec<(u64, u64)>) = (try_with_cap(live + 1)?, try_with_cap(bl.cur.len() + 1)?);
    for (&o, b) in &bl.cur {
        match (b.st, was(o)) {
            (St::Live, false) => come.push((o, 1)),
            (St::Gone, true) => go.push((o, 1)),
            _ => {}
        }
    }
    if let Some((at, v)) = rmt {
        come.push((at, rmt_blocks(bs, v.len()) as u32));
    }
    go.extend(old);
    let last = live == 0;
    if last {
        // whatever else the fork holds belongs to nobody
        let (mut rest, mut cut) = (Fork::default(), Vec::new());
        rest.reserve(fk.exts.len() + go.len())?;
        rest.exts.extend_from_slice(&fk.exts);
        for &(o, n) in &go {
            rest.cut_into(o, n, &mut cut)?;
        }
        go.try_reserve(rest.exts.len()).map_err(|_| LogError::NoMemory)?;
        go.extend(rest.exts.iter().map(|e| (e.off, e.len as u64)));
    }
    let new_blocks: u64 = come.iter().map(|r| r.1 as u64).sum();
    let gone_blocks: u64 = go.iter().map(|r| r.1).sum();
    if last && gone_blocks > FREE_BLOCKS {
        return Err(LogError::Unsupported("attr: too many blocks to free at once"));
    }
    let mut res = ((new_blocks as usize + live + 4) * (bs + 256)) as u32 + (gone_blocks * 192) as u32;
    let (mut blocks, kind) = if new_blocks > 0 {
        (crate::resv::attr_set(xl, new_blocks, come.len() as u64)?, Resv::Normal)
    } else if gone_blocks > 0 {
        (crate::resv::attr_remove(xl, go.len() as u64)?, Resv::Free)
    } else {
        (0, Resv::Normal)
    };
    // every new run adds an extent, every cut splits at most one
    let k = come.len() + go.len() + 2;
    let ip = xl.inode_view(ino)?;
    if fk.exts.len() + k > u16::MAX as usize {
        return Err(TOO_BIG);
    }
    let cap = if last { ip.len() - DINODE_CORE_SIZE - ip[82] as usize * 8 } else { afork_exts_cap(&ip, fk.exts.len() + come.len()).ok_or(TOO_BIG)? };
    if !last && (new_blocks > 0 || gone_blocks > 0) {
        let (b, l) = tree_need(xl, &fk, cap, k);
        blocks += b;
        res += l;
    }
    let most = fk.exts.len() + k;
    fk.reserve(k)?;
    let mut after = Fork::default();
    after.reserve(most)?;
    let (cut, made) = (try_with_cap(most)?, try_with_cap(come.len())?);
    Ok(Node { ino, fk, need: (res, blocks, kind), bl, rmt, old, come, go, last, cap, after, cut, made })
}

impl Node<'_> {
    /// The fork offset after it.
    pub(crate) fn forkoff(&self, ip: &[u8]) -> u8 {
        match (self.last, self.come.is_empty() && self.go.is_empty()) {
            (_, true) => ip[82],
            (true, _) if dfork_used(ip).1 => 0,
            _ => ((ip.len() - DINODE_CORE_SIZE - self.cap) / 8) as u8,
        }
    }

    /// Write it (see `Prep::exec`).
    pub(crate) fn exec<D: LogDev>(self, a: &mut Alloc<D>, d: &mut Dfops, now: Now) -> Result<Option<LogError>> {
        let forkoff = self.forkoff(&a.xl.inode_view(self.ino)?);
        let Node { ino, mut fk, bl, rmt, old, come, go, last, cap, mut after, mut cut, mut made, .. } = self;
        let sb = a.xl.sb.clone();
        let (bs, bb) = (bl.bs, (bl.bs / BB) as u32);
        let brk = a.xl.attr_brk;
        // ---- allocation first
        // (what was mapped before the change; `was` below looks at a copy, the fork is edited)
        let before = Fork { exts: fk.try_clone_exts()?, ..Default::default() };
        let was = |o: u64| before.lookup(o).is_some();
        let mut ok = true;
        for &(off, n) in &come {
            let owner = Owner::File { ino, off, flags: RMAP_ATTR_FORK };
            let mut got = None;
            // behind the blocks before it, so that the extents stay few
            if let Some(p) = fk.exts.iter().find(|e| e.end() == off) {
                let next = p.fsb + p.len as u64;
                if next >> sb.agblklog == p.fsb >> sb.agblklog {
                    got = a.alloc_vextent(d, sb.fsb_agno(next), &Req { minlen: n, maxlen: n, near: Some(sb.fsb_agbno(next)), exact: true, owner })?;
                }
            }
            if got.is_none() {
                got = a.alloc_vextent(d, sb.ino_agno(ino), &Req { minlen: n, maxlen: n, near: None, exact: false, owner })?;
            }
            let Some(e) = got else {
                ok = false;
                break;
            };
            let x = Ext { off, fsb: ((e.agno as u64) << sb.agblklog) | e.agbno as u64, len: e.len, unw: false };
            fk.insert(x)?;
            made.push(x);
        }
        if !ok {
            // give back what was taken: nothing else of this transaction changed anything
            for x in made {
                a.free_extent(d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off: x.off, flags: RMAP_ATTR_FORK })?;
            }
            return Ok(Some(LogError::NoSpace));
        }
        after.exts.extend_from_slice(&fk.exts);
        for &(o, n) in &go {
            after.cut_into(o, n, &mut cut)?;
        }
        // ---- the blocks that go
        let mut freed = 0i64;
        for &(o, n) in &go {
            let tag = if old == Some((o, n)) { BLFT_ATTR_RMT } else { BLFT_ATTR_LEAF };
            fk.cut_into(o, n, &mut cut)?;
            for x in &cut {
                for k in 0..x.len as u64 {
                    a.xl.buf_inval(a.tp, sb.fsb_daddr(x.fsb + k), bb, tag)?;
                }
                a.free_extent(d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off: x.off, flags: RMAP_ATTR_FORK })?;
                freed += x.len as i64;
            }
        }
        // ---- the inode
        if !made.is_empty() || freed != 0 {
            let ip = a.xl.inode_mut(a.tp, ino)?;
            let isz = ip.len();
            let start = isz - cap;
            let old_start = DINODE_CORE_SIZE + ip[82] as usize * 8;
            ip[old_start.min(start)..].fill(0);
            // a data fork that cannot move keeps the offset, with an empty attribute fork behind it
            ip[82] = forkoff;
            let delta = made.iter().map(|x| x.len as i64).sum::<i64>() - freed;
            if last {
                let nb = be64(ip, 64) as i64 + delta;
                ip[64..72].copy_from_slice(&(nb as u64).to_be_bytes());
                ip[83] = FMT_EXTENTS;
                if nr64(ip) { ip[76..80].fill(0) } else { ip[80..82].fill(0) }
                let t = free_tree(a, d, ino, &fk)?;
                let ip = a.xl.inode_mut(a.tp, ino)?;
                let nb = be64(ip, 64) as i64 - t;
                ip[64..72].copy_from_slice(&(nb as u64).to_be_bytes());
                a.xl.log_inode_afork(a.tp, ino)?;
            } else {
                store(a, d, ino, &mut fk, delta)?;
            }
        }
        stamp(a, ino, now, &[48])?;
        // ---- the block images
        let uuid = sb.block_uuid();
        let at = |o: u64| after.lookup(o).map(|e| sb.fsb_daddr(e.fsb + (o - e.off))).ok_or(LogError::Corrupt("attr: block not mapped"));
        for (&o, k) in bl.cur.iter().filter(|(_, b)| b.st == St::Live) {
            let (img, daddr) = (&k.b[..], at(o)?);
            let tag_of = |b: &[u8]| if be16(b, 8) == DA3_NODE_MAGIC { BLFT_DA_NODE } else { BLFT_ATTR_LEAF };
            let fresh = !was(o);
            let same = |b: &[u8]| b[..12] == img[..12] && b[56..] == img[56..];
            if !fresh {
                let mut now = vec![0u8; bs];
                a.xl.read_cached(daddr, &mut now)?;
                if same(&now) {
                    continue;
                }
                if be16(&now, 8) == be16(img, 8) {
                    a.xl.buf_get(a.tp, daddr, bb, tag_of(img))?;
                }
            }
            // (every change writes a leaf as a whole; a block that changes its type is a new one)
            let h = hdr(img).ok_or(LogError::Corrupt("attr: block without a type"))?;
            let b = a.xl.buf_get_new(a.tp, daddr, bb, tag_of(img))?;
            b.copy_from_slice(img);
            stamp_id(b, &h, daddr, &uuid, ino);
            a.xl.log_buf(a.tp, daddr, 0, bs)?;
        }
        if let Some((first, v)) = rmt {
            for (k, part) in v.chunks(rmt_payload(bs)).enumerate() {
                let daddr = at(first + k as u64)?;
                let img = render_rmt(bs, daddr, ino, &uuid, (k * rmt_payload(bs)) as u32, part, brk);
                let b = a.xl.buf_get_new(a.tp, daddr, bb, BLFT_ATTR_RMT)?;
                b.copy_from_slice(&img);
                a.xl.log_buf(a.tp, daddr, 0, bs)?;
            }
        }
        Ok(None)
}
}

/// Free blocks from the end of the attribute fork of an unlinked inode until one transaction can take the rest
/// (`free_attr_fork`). The tree first becomes one leaf with one small entry: a recovery by Linux walks it from file block 0, so
/// nothing may point to blocks that are gone. After a crash in between, the inode is still on the unlinked list, with the blocks
/// that are left.
pub(crate) fn shorten<D: LogDev>(xl: &mut XLog<D>, ino: u64) -> Result<()> {
    let mut first = true;
    while shorten_step(xl, ino, first)? {
        first = false;
    }
    Ok(())
}

/// One transaction of `shorten`; `first`: it writes the leaf too. False: the rest is small enough, nothing was done.
pub fn shorten_step<D: LogDev>(xl: &mut XLog<D>, ino: u64, first: bool) -> Result<bool> {
    let sb = xl.sb.clone();
    let (bs, bb) = (sb.blocksize as usize, sb.blocksize / BB as u32);
    let mut fk = load_attr(xl, ino)?;
    let total: u64 = fk.exts.iter().map(|e| e.len as u64).sum();
    if total <= FREE_BLOCKS && fk.exts.len() <= FREE_EXTS {
        return Ok(false);
    }
    // what goes: whole extents and a part of one, from the end
    let (mut lo, mut n, mut k) = (u64::MAX, 0u64, 0usize);
    for e in fk.exts.iter().rev().take(FREE_EXTS) {
        let l = (e.len as u64).min(FREE_BLOCKS - n);
        if l == 0 {
            break;
        }
        (lo, n, k) = (e.end() - l, n + l, k + 1);
    }
    let root = if first { fk.lookup(0).map(|e| sb.fsb_daddr(e.fsb)) } else { None };
    let img = match root {
        Some(_) => {
            let mut b = try_zeroed(bs)?;
            b[8..10].copy_from_slice(&ATTR3_LEAF_MAGIC.to_be_bytes());
            let (_, e) = pack(b"x", b"")?;
            fill(&mut b, &[(attr_hash(0, b"x", b""), ATTR_LOCAL, &e)]);
            b
        }
        None => Vec::new(),
    };
    let ip = xl.inode_view(ino)?;
    let cap = ip.len() - DINODE_CORE_SIZE - ip[82] as usize * 8;
    let list = (k * 96) as u32;
    let res = crate::ns::res_for(xl, ino, 8)?.saturating_add(list + n as u32 * 128 + bs as u32 + 256).saturating_add(tree_need(xl, &fk, cap, 2).1);
    // the block map only shrinks: it needs no block
    let blocks = crate::resv::inactivate_blocks(xl, ino, k as u64)?;
    let mut cut = try_with_cap(k + 1)?;
    fk.reserve(1)?;
    let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Free)?;
    let mut d = Dfops::new();
    d.roll_bytes = 65536 + list;
    let mut a = Alloc::new(xl, &mut tp);
    if let Err(e) = lock_fork_ags(&mut a, ino, &fk, &[(lo, u64::MAX)]) {
        drop(a);
        let _ = xl.trans_cancel(tp);
        return Err(e);
    }
    if let (Some(daddr), Some(h)) = (root, hdr(&img)) {
        let b = a.xl.buf_get_new(a.tp, daddr, bb, BLFT_ATTR_LEAF)?;
        b.copy_from_slice(&img);
        stamp_id(b, &h, daddr, &sb.block_uuid(), ino);
        a.xl.log_buf(a.tp, daddr, 0, bs)?;
    }
    fk.cut_into(lo, u64::MAX / 2 - lo, &mut cut)?;
    for x in &cut {
        for i in 0..x.len as u64 {
            a.xl.buf_inval(a.tp, sb.fsb_daddr(x.fsb + i), bb, BLFT_ATTR_LEAF)?;
        }
        a.free_extent(&mut d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off: x.off, flags: RMAP_ATTR_FORK })?;
    }
    let ip = a.xl.inode_mut(a.tp, ino)?;
    let at = ip.len() - cap;
    ip[at..].fill(0);
    store(&mut a, &mut d, ino, &mut fk, -(n as i64))?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xfs_core::dir::hashname;
    use alloc::collections::BTreeMap;

    struct NoSrc;
    impl Src for NoSrc {
        fn read_fsb(&self, _: u64, _: &mut [u8]) -> Result<u64> {
            Err(LogError::Io)
        }
    }
    fn next(r: &mut u64) -> u64 {
        *r ^= *r << 13;
        *r ^= *r >> 7;
        *r ^= *r << 17;
        *r >> 11
    }

    /// Random insertions and removals against a map, down to nothing. Every leaf is right, every name is found.
    #[test]
    fn tree_against_a_map() {
        for seed in 1..6u64 {
            let mut r = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut bl = Blocks::whole(7, 4096);
            let mut root = vec![0u8; 4096];
            root[8..10].copy_from_slice(&ATTR3_LEAF_MAGIC.to_be_bytes());
            fill(&mut root, &[]);
            bl.create(0, root).unwrap();
            let t = da(0);
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            let mut deepest = 0;
            for step in 0..3000u32 {
                let name = alloc::format!("n{}", next(&mut r) % 700).into_bytes();
                let grow = step < 1800 && next(&mut r) % 4 != 0;
                let hit = find(&NoSrc, &bl, 0, &name, None).unwrap();
                assert_eq!(hit.is_some(), model.contains_key(&name));
                if let Some(h) = &hit {
                    remove_at(&NoSrc, &mut bl, &t, h).unwrap();
                    model.remove(&name);
                }
                if grow {
                    // now and then as large as only Linux makes them
                    let n = if next(&mut r) % 40 == 0 { 2900 } else { next(&mut r) as usize % 480 };
                    let mut e = vec![step as u8; local_size(name.len(), n)];
                    e[..2].copy_from_slice(&(n as u16).to_be_bytes());
                    e[2] = name.len() as u8;
                    e[3..3 + name.len()].copy_from_slice(&name);
                    let h = hashname(&name);
                    let p = t.room(&NoSrc, &mut bl, h).unwrap();
                    if used(&bl.peek(&NoSrc, p.leaf).unwrap()) + ENT + e.len() <= 4096 {
                        insert(&NoSrc, &mut bl, &t, h, ATTR_LOCAL, &e).unwrap();
                        model.insert(name, vec![step as u8; n]);
                    }
                }
                deepest = deepest.max(t.first(&NoSrc, &bl).unwrap().nodes.len());
                if step % 50 == 0 || step == 2999 {
                    let (mut p, mut n, mut last) = (t.first(&NoSrc, &bl).unwrap(), 0, 0);
                    loop {
                        let b = bl.peek(&NoSrc, p.leaf).unwrap();
                        assert!(ALeaf::check(&b));
                        for e in (0..cnt(&b)).map(|i| entry(&b, i).unwrap()) {
                            assert!(e.hash >= last && hashname(name_of(&b, &e)) == e.hash);
                            last = e.hash;
                            let v = &b[e.at + 3 + b[e.at + 2] as usize..][..be16(&b, e.at) as usize];
                            assert_eq!(model[name_of(&b, &e)], v);
                            n += 1;
                        }
                        drop(b);
                        if !t.next(&NoSrc, &bl, &mut p).unwrap() {
                            break;
                        }
                    }
                    assert_eq!(n, model.len());
                }
            }
            assert!(deepest > 0, "the tree never had a node");
        }
    }
}
