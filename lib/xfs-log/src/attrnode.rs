//! Extended attributes in the node form: more than one leaf block, found through a da btree (`da.rs`) whose root is file block 0 of
//! the attribute fork. Remote values lie between the tree's blocks, wherever the fork had a hole.
//!
//! Written from the book ("Extended Attributes", "Variable Length Record B+trees"); no Linux/xfsprogs source.
//!
//! As in the other forms a change is planned on copies, the new blocks are allocated first (a failure is undone before anything
//! else changed), and all of it is one transaction. A leaf block that changes is written compactly, so it has one free region. An
//! entry flagged as incomplete, which Linux can leave after a crash, stays as it is and is never found.
//!
//! Limits: the fork's extents fit in the inode (no btree format attribute fork) and it has at most [`MAX_BLOCKS`] blocks; what
//! would need more is refused like a full disk. Filesystem blocks below 4 KiB: refused.
use crate::attr::*;
use crate::da::{cnt, hdr, Blocks, Da, DaLeaf, Path, Src, St};
use crate::dirnode::stamp_id;
use crate::*;
use alloc::vec;
use alloc::vec::Vec;
use core::marker::PhantomData;
use xfs_core::allocfmt::RMAP_ATTR_FORK;
use xfs_core::attr::*;
use xfs_core::btree::BmbtRec;
use xfs_core::dir::{hashname, ATTR3_LEAF_MAGIC, DA3_NODE_MAGIC};
use xfs_core::inode::*;
use xfs_core::util::*;

/// Most blocks of an attribute fork this writer makes: freeing a file logs each of them in one transaction.
pub const MAX_BLOCKS: u64 = 512;
/// The biggest entry with its value in the leaf (name and value, `local_size`). Linux keeps up to three quarters of a block there;
/// a leaf that holds one of those still has room for one of ours, so a full leaf always has two entries to divide.
pub(crate) const LOCAL_MAX: usize = 512;
const TOO_BIG: LogError = LogError::Unsupported("attribute fork cannot grow");
const RES_BASE: u32 = 1 << 17;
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

fn find<S: Src>(xl: &S, bl: &Blocks, ns: u8, name: &[u8]) -> Result<Option<Hit>> {
    let (t, h) = (da(0), hashname(name));
    let mut path = t.descend(xl, bl, h)?;
    loop {
        let b = bl.peek(xl, path.leaf)?;
        for i in 0..cnt(&b) {
            let e = entry(&b, i).ok_or(LogError::Corrupt("attr: entry outside the block"))?;
            if e.hash > h {
                return Ok(None);
            }
            if e.hash == h && e.flags & !ATTR_LOCAL == ns && name_of(&b, &e) == name {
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

/// The extents of the attribute fork of an inode in the extents format.
fn exts_of<D: LogDev>(xl: &XLog<D>, ip: &[u8]) -> Result<Vec<Ext>> {
    let a0 = DINODE_CORE_SIZE + ip[82] as usize * 8;
    let n = anext(ip);
    if a0 > ip.len() || n > (ip.len() - a0) / 16 {
        return Err(LogError::Corrupt("attr: extent count exceeds the fork"));
    }
    let mut v = try_with_cap(n)?;
    for r in ip[a0..].chunks_exact(16).take(n).map(BmbtRec::parse) {
        v.push(Ext { off: r.startoff, fsb: r.startblock, len: r.blockcount, unw: r.unwritten });
    }
    check_exts(&xl.sb, &v)?;
    Ok(v)
}

/// The tree of `ino` when its attributes are in the node form. Unwritten forms and damage are left to `attr_load`.
fn open<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Option<(Blocks, Vec<Ext>)>> {
    let ip = xl.inode_view(ino)?;
    if ip[82] == 0 || ip[83] != FMT_EXTENTS || anext(&ip) == 0 {
        return Ok(None);
    }
    let exts = exts_of(xl, &ip)?;
    let Some(e) = exts.first().filter(|e| e.off == 0) else { return Ok(None) };
    let mut b = try_zeroed(xl.sb.blocksize as usize)?;
    xl.read_cached(xl.sb.fsb_daddr(e.fsb), &mut b)?;
    if be16(&b, 8) != DA3_NODE_MAGIC {
        return Ok(None);
    }
    let mut map = try_with_cap(exts.len())?;
    map.extend_from_slice(&exts);
    Ok(Some((Blocks::new(ino, b.len(), map), exts)))
}

/// Are the attributes of `ino` in the node form?
pub(crate) fn is_node<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<bool> {
    Ok(open(xl, ino)?.is_some())
}

/// The value of one attribute. The outer None: not in the node form.
#[allow(clippy::type_complexity)]
pub(crate) fn get<D: LogDev>(xl: &XLog<D>, ino: u64, ns: u8, name: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
    let Some((bl, exts)) = open(xl, ino)? else { return Ok(None) };
    let Some(h) = find(xl, &bl, ns, name)? else { return Ok(Some(None)) };
    if let Some((vb, vl)) = h.rem {
        return read_remote(xl, ino, &Fork { exts, ..Default::default() }, vb, vl as usize).map(|v| Some(Some(v)));
    }
    let b = bl.peek(xl, h.path.leaf)?;
    let e = entry(&b, h.idx).ok_or(LogError::Corrupt("attr: entry outside the block"))?;
    let v = e.at + 3 + b[e.at + 2] as usize;
    Ok(Some(Some(try_bytes(&b[v..v + be16(&b, e.at) as usize])?)))
}

/// `f` gets flags (namespace) and name of every attribute, in hash order. False: not in the node form. Holds one leaf in memory.
pub(crate) fn names<D: LogDev>(xl: &XLog<D>, ino: u64, f: &mut dyn FnMut(u8, &[u8]) -> Result<()>) -> Result<bool> {
    let Some((bl, _)) = open(xl, ino)? else { return Ok(false) };
    let t = da(0);
    let mut p = t.first(xl, &bl)?;
    loop {
        let b = bl.peek(xl, p.leaf)?;
        for e in (0..cnt(&b)).filter_map(|i| entry(&b, i)).filter(|e| e.flags & ATTR_INCOMPLETE == 0) {
            f(e.flags & !ATTR_LOCAL, name_of(&b, &e))?;
        }
        drop(b);
        if !t.next(xl, &bl, &mut p)? {
            return Ok(true);
        }
    }
}

/// Set (`value`) or remove (None) an attribute in the tree; a single leaf at block 0 becomes one. The caller checked the arguments.
pub(crate) fn change<D: LogDev>(xl: &mut XLog<D>, ino: u64, ns: u8, name: &[u8], value: Option<&[u8]>, mode: SetMode, now: Now) -> Result<()> {
    let bs = xl.sb.blocksize as usize;
    if bs < 4096 {
        return Err(NODE_FORM);
    }
    let exts = exts_of(xl, &xl.inode_view(ino)?)?;
    let mut map = try_with_cap(exts.len())?;
    map.extend_from_slice(&exts);
    let mut bl = Blocks::new(ino, bs, map);
    let t = da(xl.dir_break);
    // (Linux can leave a root with one child)
    t.collapse(xl, &mut bl)?;
    let hit = find(xl, &bl, ns, name)?;
    match (value, mode, &hit) {
        (Some(_), SetMode::Create, Some(_)) => return Err(LogError::Exists),
        (None, _, None) | (Some(_), SetMode::Replace, None) => return Err(LogError::NotFound),
        _ => {}
    }
    let gone = hit.as_ref().and_then(|h| h.rem).map(|(vb, vl)| (vb as u64, rmt_blocks(bs, vl as usize) as u64)).filter(|r| r.1 != 0);
    if let Some(h) = &hit {
        remove_at(xl, &mut bl, &t, h)?;
    }
    let mut rmt: Option<(u64, &[u8])> = None;
    if let Some(v) = value {
        let hash = hashname(name);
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
        insert(xl, &mut bl, &t, hash, if local { ns | ATTR_LOCAL } else { ns }, &e)?;
        if !local {
            // the value goes where neither the fork nor the changed tree has a block
            let n = rmt_blocks(bs, v.len()) as u64;
            let (mut at, mut o) = (1u64, 1u64);
            while o < at + n {
                if bl.mapped(o) || exts.iter().any(|x| x.off <= o && o < x.end()) {
                    at = o + 1;
                }
                o += 1;
            }
            let h = find(xl, &bl, ns, name)?.ok_or(LogError::Corrupt("attr: a new entry is not found"))?;
            let b = bl.edit(xl, h.path.leaf)?;
            let p = entry(b, h.idx).ok_or(LogError::Corrupt("attr: entry outside the block"))?.at;
            b[p..p + 4].copy_from_slice(&(at as u32).to_be_bytes());
            rmt = Some((at, v));
        }
    } else if be16(&bl.peek(xl, 0)?, 8) == ATTR3_LEAF_MAGIC && ALeaf::is_empty(&bl.peek(xl, 0)?) {
        // (Linux can leave a tree with one entry; ours is a single leaf long before)
        bl.drop_blk(0);
    }
    store(xl, ino, &exts, &bl, rmt, gone, now)
}

/// Write what the change made of the tree, in one transaction. No block left: the attribute fork goes.
fn store<D: LogDev>(xl: &mut XLog<D>, ino: u64, exts: &[Ext], bl: &Blocks, rmt: Option<(u64, &[u8])>, old: Option<(u64, u64)>, now: Now) -> Result<()> {
    let sb = xl.sb.clone();
    let (bs, bb) = (bl.bs, (bl.bs / BB) as u32);
    let brk = xl.attr_brk;
    // the runs that come (file block, count, in one piece) and those that go
    let was = |o: u64| exts.iter().any(|x| x.off <= o && o < x.end());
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
        rest.reserve(exts.len() + go.len())?;
        rest.exts.extend_from_slice(exts);
        for &(o, n) in &go {
            rest.cut_into(o, n, &mut cut)?;
        }
        go.try_reserve(rest.exts.len()).map_err(|_| LogError::NoMemory)?;
        go.extend(rest.exts.iter().map(|e| (e.off, e.len as u64)));
    }
    let new_blocks: u64 = come.iter().map(|r| r.1 as u64).sum();
    let have: u64 = exts.iter().map(|e| e.len as u64).sum();
    if have + new_blocks > MAX_BLOCKS && new_blocks != 0 {
        return Err(TOO_BIG);
    }
    let gone_blocks: u64 = go.iter().map(|r| r.1).sum();
    if last && gone_blocks > MAX_BLOCKS {
        return Err(LogError::Unsupported("attr: too many blocks to free at once"));
    }
    let res = RES_BASE + ((new_blocks as usize + live + 4) * (bs + 256)) as u32 + (gone_blocks * 192) as u32;
    let (blocks, kind) = if new_blocks > 0 {
        (crate::resv::attr_set(xl, new_blocks, come.len() as u64)?, Resv::Normal)
    } else if gone_blocks > 0 {
        (crate::resv::attr_remove(xl, go.len() as u64)?, Resv::Free)
    } else {
        (0, Resv::Normal)
    };
    // every new run adds an extent, every cut splits at most one
    let most = exts.len() + come.len() + go.len() + 2;
    let (mut fk, mut after) = (Fork::default(), Fork::default());
    fk.reserve(most)?;
    fk.exts.extend_from_slice(exts);
    after.reserve(most)?;
    let mut cut: Vec<Ext> = try_with_cap(most)?;
    let mut made: Vec<Ext> = try_with_cap(come.len())?;
    let mut tp = xl.trans_alloc_blocks(res, blocks, kind)?;
    let mut d = Dfops::new();
    let mut a = Alloc::new(xl, &mut tp);
    if let Err(e) = lock_fork_ags(&mut a, ino, &fk, &[(0, u64::MAX)]) {
        drop(a);
        let _ = xl.trans_cancel(tp);
        return Err(e);
    }
    // ---- allocation first
    let mut ok = true;
    for &(off, n) in &come {
        let owner = Owner::File { ino, off, flags: RMAP_ATTR_FORK };
        let mut got = None;
        // behind the blocks before it, so that the extents stay few
        if let Some(p) = fk.exts.iter().find(|e| e.end() == off) {
            let next = p.fsb + p.len as u64;
            if next >> sb.agblklog == p.fsb >> sb.agblklog {
                got = a.alloc_vextent(&mut d, sb.fsb_agno(next), &Req { minlen: n, maxlen: n, near: Some(sb.fsb_agbno(next)), exact: true, owner })?;
            }
        }
        if got.is_none() {
            got = a.alloc_vextent(&mut d, sb.ino_agno(ino), &Req { minlen: n, maxlen: n, near: None, exact: false, owner })?;
        }
        let Some(e) = got else {
            ok = false;
            break;
        };
        let x = Ext { off, fsb: ((e.agno as u64) << sb.agblklog) | e.agbno as u64, len: e.len, unw: false };
        fk.insert(x)?;
        made.push(x);
    }
    after.exts.extend_from_slice(&fk.exts);
    let mut cap = None;
    if ok {
        for &(o, n) in &go {
            after.cut_into(o, n, &mut cut)?;
        }
        let ip = a.xl.inode_view(ino)?;
        cap = if last { Some(ip.len() - DINODE_CORE_SIZE - ip[82] as usize * 8) } else { afork_cap(&ip, 16 * after.exts.len().max(1)) };
    }
    let Some(cap) = cap else {
        // give back what was taken: nothing else of this transaction changed anything
        for x in made {
            a.free_extent(&mut d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off: x.off, flags: RMAP_ATTR_FORK })?;
        }
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)?;
        return Err(if ok { TOO_BIG } else { LogError::NoSpace });
    };
    // ---- the blocks that go
    let mut freed = 0i64;
    for &(o, n) in &go {
        let tag = if old == Some((o, n)) { BLFT_ATTR_RMT } else { BLFT_ATTR_LEAF };
        fk.cut_into(o, n, &mut cut)?;
        for x in &cut {
            for k in 0..x.len as u64 {
                a.xl.buf_inval(a.tp, sb.fsb_daddr(x.fsb + k), bb, tag)?;
            }
            a.free_extent(&mut d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off: x.off, flags: RMAP_ATTR_FORK })?;
            freed += x.len as i64;
        }
    }
    // ---- the inode
    if !made.is_empty() || freed != 0 {
        let ip = a.xl.inode_mut(a.tp, ino)?;
        let isz = ip.len();
        let start = isz - cap;
        let old_start = DINODE_CORE_SIZE + ip[82] as usize * 8;
        let nb = be64(ip, 64) as i64 + made.iter().map(|x| x.len as i64).sum::<i64>() - freed;
        ip[64..72].copy_from_slice(&(nb as u64).to_be_bytes());
        ip[old_start.min(start)..].fill(0);
        // a data fork that cannot move keeps the offset, with an empty attribute fork behind it
        ip[82] = if last && dfork_used(ip).1 { 0 } else { ((start - DINODE_CORE_SIZE) / 8) as u8 };
        ip[83] = FMT_EXTENTS;
        let n = after.exts.len();
        if nr64(ip) { ip[76..80].copy_from_slice(&(n as u32).to_be_bytes()) } else { ip[80..82].copy_from_slice(&(n as u16).to_be_bytes()) }
        for (e, r) in after.exts.iter().zip(ip[start..].chunks_exact_mut(16)) {
            r.copy_from_slice(&BmbtRec { startoff: e.off, startblock: e.fsb, blockcount: e.len, unwritten: false }.pack());
        }
        a.xl.log_inode_afork(a.tp, ino)?;
    }
    stamp(&mut a, ino, now, &[48])?;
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
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
                let hit = find(&NoSrc, &bl, 0, &name).unwrap();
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
