//! Extended attribute writer (lane xfsattr1), the plain (non-logged-xattr) path: set, replace and
//! remove in the short form (in the inode's attribute fork), in a single leaf block (attr fork in
//! extents format, the leaf at file block 0) and with remote values (blocks with a 56 byte header
//! in the attribute fork), converting short form <-> leaf in both directions and growing or removing
//! the attribute fork (di_forkoff) as needed. A leaf that no longer fits one block goes over to the
//! node form (`attrnode.rs`), and so does a short form whose entries need more than one block. A fork with more extents than fit
//! the inode is written in the btree format (`bmap::store`). Attribute intents (ATTRI) are never logged here;
//! those that Linux left are finished by a recovery to the disk (`ParentWork`).
//!
//! Parent pointers (attributes flagged ATTR_PARENT: the name of a directory entry, and as the value the directory's inode number
//! and generation) are changed only by the namespace operations, in the transaction of the directory entry (`parent_prep`).
//! A volume with the feature is refused unless `XLog::parent` is set. Their hash takes in the directory, and one name
//! can be there more than once (one per directory), so they are found by name and value.
//!
//! Written from the book (CC BY-SA, "Extended Attributes") and `xfs_db` dumps of Linux-made
//! inodes; no Linux/xfsprogs source. Method as in `dir.rs`: `load` reads the attributes as the
//! buffer cache sees them into a model, the edit changes the model, the form and the fork offset
//! are planned on it (everything that can be refused is refused here), and the change is written
//! in one transaction: new blocks first (an allocation that fails is undone before anything else
//! changed), then the frees and cancel items of the blocks that go, the inode (fork offset, format,
//! extent count, di_nblocks, short form bytes or extent list) and the leaf and value block images.
//! A leaf is rebuilt compactly from the entries (sorted by hash, names packed from the end of the
//! block, one free region), so there are no stale entries; unchanged remote values stay where they
//! are. The transaction is one: unlike Linux's logged path no INCOMPLETE flag is ever on disk.
//!
//! Fork offset policy: the attribute fork is made as small as its content (a multiple of 8 bytes),
//! but never under `AMIN` (40 bytes, a two-record btree root, as Linux keeps it), which leaves the
//! data fork the rest; it may move (grow or shrink) when the data fork is in the
//! local, extents, device or uuid format and keeps at least `DMIN` bytes. With a btree format data
//! fork the offset never changes (the root's pointers are spaced for its capacity): the attributes
//! must fit what is there.
use crate::defer::done_item;
use crate::items::LI_ATTRD;
use crate::ns::{stamp, Now};
use crate::*;
use alloc::vec;
use alloc::vec::Vec;
use xfs_core::allocfmt::RMAP_ATTR_FORK;
use xfs_core::attr::*;
use xfs_core::crc::update_cksum;
use xfs_core::dir::{hashname, ATTR3_LEAF_MAGIC, DA3_CRC_OFF};
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::util::*;

/// Namespace flag bits of an attribute (user = none).
pub const NS_USER: u8 = 0;
pub const NS_ROOT: u8 = ATTR_ROOT;
pub const NS_SECURE: u8 = ATTR_SECURE;
const NSMASK: u8 = ATTR_ROOT | ATTR_SECURE;
/// Buffer type tag of a remote value block (the leaf is `BLFT_ATTR_LEAF`).
pub const BLFT_ATTR_RMT: u16 = 17;
const LEAF_HDR: usize = ATTR3_LEAF_HDR_SIZE;
const RMT_HDR: usize = RMT_HDR_SIZE;
const ENT: usize = 8;
/// Smallest data fork left when the attribute fork is created or grown (an extent list of 4 or a
/// btree root with room for 3 records).
const DMIN: usize = 64;
/// Smallest attribute fork: room for a btree root with two records (4 + 2 * 16 bytes, rounded to
/// 8). Linux never makes a smaller one and relies on it: an attribute fork that later outgrows its
/// extent list (or a short form that becomes a leaf) is converted to a btree in place, whose root
/// would not fit a 8..32 byte fork (its record capacity would be 0 or the root bigger than the fork).
const AMIN: usize = 40;
/// Biggest value Linux accepts.
pub const MAX_VALUE: usize = 65536;
const RES_BASE: u32 = 1 << 17;
/// The attributes are, or would be, in the node form: `attrnode.rs` goes on.
pub(crate) const NODE_FORM: LogError = LogError::Unsupported("attr da-node form");

/// One attribute. `flags` is the namespace (`NS_*`); `rem` the first file block of a remote value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XAttr {
    pub flags: u8,
    pub name: Vec<u8>,
    pub value: Vec<u8>,
    rem: Option<u32>,
}

impl XAttr {
    pub fn new(flags: u8, name: &[u8], value: &[u8]) -> XAttr {
        XAttr { flags, name: name.to_vec(), value: value.to_vec(), rem: None }
    }
    /// Like `new`, with fallible copies (a value is up to 64 KiB).
    pub fn try_new(flags: u8, name: &[u8], value: &[u8]) -> Result<XAttr> {
        Ok(XAttr { flags, name: tvec(name)?, value: tvec(value)?, rem: None })
    }
    pub fn is_remote(&self) -> bool {
        self.rem.is_some()
    }
}

/// A fallible copy of `b`.
fn tvec(b: &[u8]) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(b.len()).map_err(|_| LogError::NoMemory)?;
    v.extend_from_slice(b);
    Ok(v)
}

/// What a change needs to know of the attributes as they were, without their values: the form,
/// the extents of the fork and (first block, value length) of every remote value.
pub(crate) struct Old {
    form: AForm,
    exts: Vec<Ext>,
    rems: Vec<(u32, usize)>,
}

/// Split the loaded state into its summary and the entries, which the change then edits and
/// consumes: no value is copied.
pub(crate) fn split_old(cur: AttrState) -> Result<(Old, Vec<XAttr>)> {
    let mut rems = Vec::new();
    rems.try_reserve_exact(cur.ents.iter().filter(|e| e.rem.is_some()).count()).map_err(|_| LogError::NoMemory)?;
    rems.extend(cur.ents.iter().filter_map(|e| e.rem.map(|l| (l, e.value.len()))));
    Ok((Old { form: cur.form, exts: cur.exts, rems }, cur.ents))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AForm {
    /// No attributes (no fork, or an empty one).
    None,
    Sf,
    Leaf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetMode {
    Any,
    Create,
    Replace,
}

/// The attributes of an inode as they are.
#[derive(Clone, Debug)]
pub struct AttrState {
    pub form: AForm,
    pub ents: Vec<XAttr>,
    /// Extents of the attribute fork.
    pub exts: Vec<Ext>,
}

fn round4(v: usize) -> usize {
    (v + 3) & !3
}
fn round8(v: usize) -> usize {
    (v + 7) & !7
}
fn sf_entry(nl: usize, vl: usize) -> usize {
    3 + nl + vl
}
pub(crate) fn local_size(nl: usize, vl: usize) -> usize {
    round4(3 + nl + vl)
}
pub(crate) fn remote_size(nl: usize) -> usize {
    round4(11 + nl)
}
/// Payload bytes of a remote value block.
pub(crate) fn rmt_payload(bs: usize) -> usize {
    bs - RMT_HDR
}
pub(crate) fn rmt_blocks(bs: usize, vl: usize) -> usize {
    vl.div_ceil(rmt_payload(bs))
}

pub(crate) fn nr64(ip: &[u8]) -> bool {
    be64(ip, 120) & DIFLAG2_NREXT64 != 0
}
pub(crate) fn anext(ip: &[u8]) -> usize {
    if nr64(ip) { be32(ip, 76) as usize } else { be16(ip, 80) as usize }
}

/// Does the volume keep parent pointers?
pub(crate) fn has_parent<D: LogDev>(xl: &XLog<D>) -> bool {
    xl.sb.features_incompat & INCOMPAT_PARENT != 0
}

/// The hash of an entry. That of a parent pointer takes in the directory of its value.
pub(crate) fn attr_hash(flags: u8, name: &[u8], value: &[u8]) -> u32 {
    match ParentRec::parse(value) {
        Ok(p) if flags & ATTR_PARENT != 0 => parent_hash(name, p.ino),
        _ => hashname(name),
    }
}

fn refuse<D: LogDev>(xl: &XLog<D>) -> Result<()> {
    if has_parent(xl) && !xl.parent {
        return Err(LogError::Unsupported("parent pointers"));
    }
    if xl.sb.versionnum & 0x4000 != 0 {
        return Err(LogError::Unsupported("ASCII case-insensitive filesystem"));
    }
    Ok(())
}

pub(crate) fn ext_of(sb: &xfs_core::sb::Superblock, fsb: u64, len: u32) -> Extent {
    Extent { agno: sb.fsb_agno(fsb), agbno: sb.fsb_agbno(fsb), len }
}

/// Read the attributes of `ino` as the cache sees them.
pub fn attr_load<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<AttrState> {
    let ip = xl.inode_view(ino)?;
    let fo = ip[82] as usize;
    if fo == 0 {
        return Ok(AttrState { form: AForm::None, ents: vec![], exts: vec![] });
    }
    let a0 = DINODE_CORE_SIZE + fo * 8;
    if a0 > ip.len() {
        return Err(LogError::Corrupt("attr: fork offset"));
    }
    let fork = &ip[a0..];
    let known = NSMASK | if has_parent(xl) { ATTR_PARENT } else { 0 };
    match ip[83] {
        FMT_LOCAL => {
            let sf = SfAttrs::parse(fork).map_err(LogError::from)?;
            let mut ents = Vec::new();
            for a in sf.iter() {
                let a = a.map_err(LogError::from)?;
                if a.flags & !known != 0 {
                    return Err(LogError::Unsupported("attribute flags (incomplete, parent)"));
                }
                ents.try_reserve(1).map_err(|_| LogError::NoMemory)?;
                ents.push(XAttr { flags: a.flags, name: tvec(a.name)?, value: tvec(a.value)?, rem: None });
            }
            Ok(AttrState { form: if ents.is_empty() { AForm::None } else { AForm::Sf }, ents, exts: vec![] })
        }
        FMT_EXTENTS | FMT_BTREE => {
            let fk = load_attr(xl, ino)?;
            if fk.exts.is_empty() {
                return Ok(AttrState { form: AForm::None, ents: vec![], exts: vec![] });
            }
            let sb = &xl.sb;
            let bs = sb.blocksize as usize;
            let fsb0 = fk.lookup(0).ok_or(LogError::Corrupt("attr: no block 0"))?.fsb;
            let mut b = vec![0u8; bs];
            xl.read_cached(sb.fsb_daddr(fsb0), &mut b)?;
            if be16(&b, 8) != ATTR3_LEAF_MAGIC {
                return if be16(&b, 8) == xfs_core::dir::DA3_NODE_MAGIC {
                    Err(LogError::Unsupported("attr da-node form"))
                } else {
                    Err(LogError::Corrupt("attr: block 0 is not a leaf"))
                };
            }
            let lf = AttrLeaf::parse(sb, sb.fsb_daddr(fsb0), ino, &b).map_err(LogError::from)?;
            if lf.info.forw != 0 || lf.info.back != 0 {
                return Err(LogError::Unsupported("attr da-node form"));
            }
            let mut ents = Vec::new();
            ents.try_reserve_exact(lf.count as usize).map_err(|_| LogError::NoMemory)?;
            // every value outside the leaf has blocks of its own, and the leaf has one
            let mut left = fk.exts.iter().map(|e| e.len as usize).sum::<usize>() - 1;
            for i in 0..lf.count as usize {
                let (_, a) = lf.entry(i).map_err(LogError::from)?;
                if a.flags & !(known | ATTR_LOCAL) != 0 {
                    return Err(LogError::Unsupported("attribute flags (incomplete, parent)"));
                }
                let ns = a.flags & known;
                match a.remote {
                    None => ents.push(XAttr { flags: ns, name: tvec(a.name)?, value: tvec(a.value)?, rem: None }),
                    Some((vb, vl)) => {
                        left = left.checked_sub(rmt_blocks(bs, vl as usize)).ok_or(LogError::Corrupt("attr: values share blocks"))?;
                        let v = read_remote(xl, ino, &fk, vb, vl as usize)?;
                        ents.push(XAttr { flags: ns, name: tvec(a.name)?, value: v, rem: Some(vb) });
                    }
                }
            }
            Ok(AttrState { form: AForm::Leaf, ents, exts: fk.exts })
        }
        _ => Err(LogError::Corrupt("attr: fork format")),
    }
}

pub(crate) fn read_remote<D: LogDev>(xl: &XLog<D>, ino: u64, fk: &Fork, vb: u32, vl: usize) -> Result<Vec<u8>> {
    let sb = &xl.sb;
    let bs = sb.blocksize as usize;
    if vl > MAX_VALUE {
        return Err(LogError::Corrupt("attr: remote value length"));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(vl).map_err(|_| LogError::NoMemory)?;
    let mut b = vec![0u8; bs];
    for i in 0..rmt_blocks(bs, vl) as u64 {
        let l = vb as u64 + i;
        let e = fk.lookup(l).ok_or(LogError::Corrupt("attr: remote value hole"))?;
        let daddr = sb.fsb_daddr(e.fsb + (l - e.off));
        xl.read_cached(daddr, &mut b)?;
        let h = RmtHdr::parse(sb, ATTR_RMT_MAGIC, daddr, ino, &b).map_err(LogError::from)?;
        if h.offset as usize != out.len() {
            return Err(LogError::Corrupt("attr: remote block offset"));
        }
        let want = (vl - out.len()).min(rmt_payload(bs));
        if h.bytes as usize != want {
            return Err(LogError::Corrupt("attr: remote block length"));
        }
        out.extend_from_slice(h.payload(&b));
    }
    Ok(out)
}

/// Can this writer change the attributes of `ino`? Names and values are not looked at in the node form.
pub fn attr_check<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<()> {
    if crate::attrnode::is_node(xl, ino)? {
        return if xl.sb.blocksize < 4096 { Err(NODE_FORM) } else { Ok(()) };
    }
    attr_load(xl, ino).map(|_| ())
}

/// `f` gets flags (namespace) and name of every attribute, in the order of `attr_list`. Parent pointers are no attributes to a user.
pub fn attr_names<D: LogDev>(xl: &XLog<D>, ino: u64, f: &mut dyn FnMut(u8, &[u8]) -> Result<()>) -> Result<()> {
    if crate::attrnode::each(xl, ino, &mut |fl, n, _| if fl & ATTR_PARENT == 0 { f(fl, n) } else { Ok(()) })? {
        return Ok(());
    }
    attr_load(xl, ino)?.ents.iter().filter(|e| e.flags & ATTR_PARENT == 0).try_for_each(|e| f(e.flags, &e.name))
}

/// The parent pointers of `ino`: the name and the directory of every link.
pub fn parents<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Vec<(Vec<u8>, ParentRec)>> {
    let mut v = Vec::new();
    let mut put = |fl: u8, n: &[u8], val: &[u8]| {
        if fl & ATTR_PARENT == 0 { Ok(()) } else { try_push(&mut v, (tvec(n)?, ParentRec::parse(val).map_err(LogError::from)?)) }
    };
    if !crate::attrnode::each(xl, ino, &mut put)? {
        attr_load(xl, ino)?.ents.iter().try_for_each(|e| put(e.flags, &e.name, &e.value))?;
    }
    Ok(v)
}

/// All attributes of `ino` with their values (short form: stored order, else hash order).
pub fn attr_list<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Vec<XAttr>> {
    if !crate::attrnode::is_node(xl, ino)? {
        return Ok(attr_load(xl, ino)?.ents);
    }
    let mut v = Vec::new();
    attr_names(xl, ino, &mut |fl, n| {
        let value = attr_get(xl, ino, fl, n)?.ok_or(LogError::Corrupt("attr: a listed name is not found"))?;
        try_push(&mut v, XAttr { flags: fl, name: tvec(n)?, value, rem: None })
    })?;
    Ok(v)
}

pub fn attr_get<D: LogDev>(xl: &XLog<D>, ino: u64, flags: u8, name: &[u8]) -> Result<Option<Vec<u8>>> {
    if let Some(v) = crate::attrnode::get(xl, ino, flags, name)? {
        return Ok(v);
    }
    Ok(attr_load(xl, ino)?.ents.into_iter().find(|e| e.flags == flags && e.name == name).map(|e| e.value))
}

fn check_args(flags: u8, name: &[u8]) -> Result<()> {
    if name.is_empty() || name.len() > 255 || name.contains(&0) {
        return Err(LogError::Invalid("attribute name"));
    }
    if flags & !NSMASK != 0 || flags == NSMASK {
        return Err(LogError::Invalid("attribute namespace"));
    }
    Ok(())
}

/// Create or replace the attribute (`flags`, `name`) of `ino`. `Create` fails with `Exists`,
/// `Replace` with `NotFound`.
pub fn attr_set<D: LogDev>(xl: &mut XLog<D>, ino: u64, flags: u8, name: &[u8], value: &[u8], mode: SetMode, now: Now) -> Result<()> {
    check_args(flags, name)?;
    if value.len() > MAX_VALUE {
        return Err(LogError::Invalid("attribute value length"));
    }
    refuse(xl)?;
    let p = prepare(xl, ino, &[Edit { flags, name, value: Some(value), key: None, mode }])?;
    apply(xl, p, now)
}

/// Remove the attribute (`flags`, `name`); `NotFound` when there is none.
pub fn attr_remove<D: LogDev>(xl: &mut XLog<D>, ino: u64, flags: u8, name: &[u8], now: Now) -> Result<()> {
    check_args(flags, name)?;
    refuse(xl)?;
    let p = prepare(xl, ino, &[Edit { flags, name, value: None, key: None, mode: SetMode::Any }])?;
    apply(xl, p, now)
}

/// One change of the attributes: set (`value`) or remove (None) the one of `flags` and `name`, and of the value `key` if given.
pub(crate) struct Edit<'v> {
    pub flags: u8,
    pub name: &'v [u8],
    pub value: Option<&'v [u8]>,
    pub key: Option<&'v [u8]>,
    pub mode: SetMode,
}

/// A change of the attributes of one inode, planned and with its memory taken; nothing of the volume has changed.
pub(crate) enum Prep<'v> {
    Flat(Flat),
    Node(crate::attrnode::Node<'v>),
}

impl Prep<'_> {
    /// Log bytes, blocks and kind of the reservation.
    pub fn need(&self) -> (u32, u64, Resv) {
        match self {
            Prep::Flat(p) => p.need,
            Prep::Node(p) => p.need,
        }
    }
    fn fork(&self) -> (u64, &Fork) {
        match self {
            Prep::Flat(p) => (p.ino, &p.fk),
            Prep::Node(p) => (p.ino, &p.fk),
        }
    }
    /// Bytes the change leaves for the data fork.
    pub fn data_cap<D: LogDev>(&self, xl: &XLog<D>) -> Result<usize> {
        let (ino, _) = self.fork();
        let ip = xl.inode_view(ino)?;
        let lit = ip.len() - DINODE_CORE_SIZE;
        let fo = match self {
            Prep::Flat(p) => p.p.forkoff,
            Prep::Node(p) => p.forkoff(&ip),
        } as usize * 8;
        Ok(if fo == 0 { lit } else { fo })
    }
    /// The AGs of the inode and of its attribute blocks, for a caller that locks those of a bigger operation.
    pub fn ags(&self, sb: &xfs_core::sb::Superblock, out: &mut Vec<u32>) -> Result<()> {
        let (ino, fk) = self.fork();
        out.try_reserve(1 + fk.bmbt.len() + 2 * fk.exts.len()).map_err(|_| LogError::NoMemory)?;
        out.push(sb.ino_agno(ino));
        out.extend(fk.bmbt.iter().map(|&b| sb.fsb_agno(b)));
        out.extend(fk.exts.iter().flat_map(|e| [sb.fsb_agno(e.fsb), sb.fsb_agno(e.fsb + e.len as u64 - 1)]));
        Ok(())
    }
    /// Do it in the caller's transaction, whose locks cover `ags`. Some: the space was not there after all; what was taken is given back
    /// in `d` and nothing else changed, so the caller finishes `d`, commits and returns that error (if it changed nothing before).
    pub fn exec<D: LogDev>(self, a: &mut Alloc<D>, d: &mut Dfops, now: Now) -> Result<Option<LogError>> {
        match self {
            Prep::Flat(p) => p.exec(a, d, now),
            Prep::Node(p) => p.exec(a, d, now),
        }
    }
}

/// Plan `edits` (removals first, and at most one that sets something).
pub(crate) fn prepare<'v, D: LogDev>(xl: &XLog<D>, ino: u64, edits: &[Edit<'v>]) -> Result<Prep<'v>> {
    if crate::attrnode::is_node(xl, ino)? {
        return crate::attrnode::prepare(xl, ino, edits).map(Prep::Node);
    }
    let cur = attr_load(xl, ino)?;
    let from_leaf = cur.form == AForm::Leaf;
    let (old, mut ents) = split_old(cur)?;
    ents.try_reserve(edits.len()).map_err(|_| LogError::NoMemory)?;
    let mut newi = None;
    for ed in edits {
        let idx = ents.iter().position(|e| e.flags == ed.flags && e.name == ed.name && ed.key.is_none_or(|k| e.value == k));
        match (ed.value, ed.mode, idx) {
            (Some(_), SetMode::Create, Some(_)) => return Err(LogError::Exists),
            (None, _, None) | (Some(_), SetMode::Replace, None) => return Err(LogError::NotFound),
            _ => {}
        }
        // every copy that can fail is made before the transaction starts; the entries that stay are moved, not cloned
        let new = ed.value.map(|v| XAttr::try_new(ed.flags, ed.name, v)).transpose()?;
        newi = match (new, idx) {
            (None, Some(i)) => {
                ents.remove(i);
                None
            }
            // a leaf keeps the slot
            (Some(new), Some(i)) if from_leaf => {
                ents[i] = new;
                Some(i)
            }
            // short form: remove and append (the order of the stored entries is the insertion order)
            (new, i) => {
                if let Some(i) = i {
                    ents.remove(i);
                }
                ents.extend(new);
                Some(ents.len() - 1)
            }
        };
    }
    match flat(xl, ino, &old, ents, newi) {
        // one block does not hold them all
        Err(e) if e == NODE_FORM => crate::attrnode::prepare(xl, ino, edits).map(Prep::Node),
        r => r.map(Prep::Flat),
    }
}

/// `p` as a transaction of its own.
fn apply<D: LogDev>(xl: &mut XLog<D>, p: Prep, now: Now) -> Result<()> {
    let (res, blocks, kind) = p.need();
    let mut tp = xl.trans_alloc_blocks(RES_BASE + res, blocks, kind)?;
    let mut d = Dfops::new();
    let mut a = Alloc::new(xl, &mut tp);
    let (ino, fk) = p.fork();
    if let Err(e) = lock_fork_ags(&mut a, ino, fk, &[(0, u64::MAX)]) {
        drop(a);
        let _ = xl.trans_cancel(tp);
        return Err(e);
    }
    let r = p.exec(&mut a, &mut d, now)?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    r.map_or(Ok(()), Err)
}

/// The value of a parent pointer to the directory `dp`.
pub(crate) fn parent_value<D: LogDev>(xl: &XLog<D>, dp: u64) -> Result<[u8; 12]> {
    let ip = xl.inode_view(dp)?;
    let mut v = [0; 12];
    v[..8].copy_from_slice(&dp.to_be_bytes());
    v[8..].copy_from_slice(&ip[92..96]);
    Ok(v)
}

/// Plan the parent pointers of `ino` for a name that goes and one that comes (name, `parent_value`). None: the volume has none.
pub(crate) fn parent_prep<'v, D: LogDev>(xl: &XLog<D>, ino: u64, del: Option<(&'v [u8], &'v [u8; 12])>, add: Option<(&'v [u8], &'v [u8; 12])>) -> Result<Option<Prep<'v>>> {
    if !has_parent(xl) {
        return Ok(None);
    }
    let ed = |(name, v): (&'v [u8], &'v [u8; 12]), set: bool| Edit { flags: ATTR_PARENT, name, value: set.then_some(&v[..]), key: Some(&v[..]), mode: SetMode::Create };
    let r = match (del, add) {
        (Some(o), Some(n)) => prepare(xl, ino, &[ed(o, false), ed(n, true)]),
        (Some(o), None) => prepare(xl, ino, &[ed(o, false)]),
        (None, Some(n)) => prepare(xl, ino, &[ed(n, true)]),
        (None, None) => return Ok(None),
    };
    r.map(Some).map_err(|e| match e {
        LogError::NotFound | LogError::Exists => LogError::Corrupt("parent pointers do not match the directory"),
        e => e,
    })
}

/// A change of a parent pointer that Linux logged as an intent and did not finish: the pointer that goes, and the one that comes.
/// derived: the fields as `xfs_logprint` names them on logs that Linux left, all little endian. 2 regions, 4 generation, 8 id,
/// 16 inode, 24 operation (4 set, 5 remove, 6 replace), 28 and 30 length of the name and the new name, 32 length of the values,
/// 36 namespace. The other regions: name, new name, value, new value, each filled up to 4 bytes.
pub(crate) struct ParentWork {
    ino: u64,
    gen: u32,
    del: Option<(Vec<u8>, [u8; 12])>,
    add: Option<(Vec<u8>, [u8; 12])>,
}

impl ParentWork {
    pub(crate) fn parse(sb: &xfs_core::sb::Superblock, r: &[Vec<u8>]) -> Result<ParentWork> {
        const BAD: LogError = LogError::Corrupt("attribute intent");
        let h = r.first().filter(|h| h.len() == 40).ok_or(BAD)?;
        let (op, n1, n2) = (rd32(h, 24), rd16(h, 28) as usize, rd16(h, 30) as usize);
        // (the attributes of users are logged only with a debug option of Linux)
        if !(4..=6).contains(&op) || rd32(h, 36) != ATTR_PARENT as u32 || sb.features_incompat & INCOMPAT_PARENT == 0 {
            return Err(LogError::Unsupported("unfinished change of an attribute that is no parent pointer"));
        }
        if rd32(h, 32) != 12 || r.len() != if op == 6 { 5 } else { 3 } || (op != 6 && n2 != 0) {
            return Err(BAD);
        }
        let name = |r: &[u8], n: usize| if n == 0 || n > 255 || r.len() != n.next_multiple_of(4) { Err(BAD) } else { tvec(&r[..n]) };
        let val = |r: &[u8]| <[u8; 12]>::try_from(r).map_err(|_| BAD);
        let one = (name(&r[1], n1)?, val(&r[if op == 6 { 3 } else { 2 }])?);
        let (del, add) = match op {
            4 => (None, Some(one)),
            5 => (Some(one), None),
            _ => (Some(one), Some((name(&r[2], n2)?, val(&r[4])?))),
        };
        Ok(ParentWork { ino: rd64(h, 16), gen: rd32(h, 4), del, add })
    }

    /// Do what is not done yet (Linux works in several transactions), and log that intent `id` is done, in one transaction.
    pub(crate) fn finish<D: LogDev>(&self, xl: &mut XLog<D>, id: u64) -> Result<()> {
        let ip = xl.inode_view(self.ino)?;
        if be32(&ip, 92) != self.gen || be16(&ip, 2) == 0 {
            return Err(LogError::Corrupt("attribute intent for another inode"));
        }
        let t = Timestamp::decode(be64(&ip, 48), xl.sb.features_incompat & INCOMPAT_BIGTIME != 0);
        let now = (t.sec, t.nsec);
        // In the forms with blocks Linux flags an entry as incomplete that is about to go, or that is not valid yet.
        const HALF: u8 = ATTR_PARENT | ATTR_INCOMPLETE;
        let same = self.del == self.add;
        let mut edits: Vec<Edit> = try_with_cap(4)?;
        for (w, set) in [(&self.del, false), (&self.add, true)] {
            let Some((name, v)) = w.as_ref().filter(|_| set || !same) else { continue };
            if crate::attrnode::has(xl, self.ino, HALF, name, v)? {
                edits.push(Edit { flags: HALF, name, value: None, key: Some(v), mode: SetMode::Any });
            }
        }
        let have = parents(xl, self.ino)?;
        for (w, set) in [(&self.del, false), (&self.add, true)] {
            let Some((name, v)) = w.as_ref().filter(|_| set || !same) else { continue };
            if have.iter().any(|(n, p)| n == name && p.ino == be64(v, 0) && p.gen == be32(v, 8)) != set {
                edits.push(Edit { flags: ATTR_PARENT, name, value: set.then_some(&v[..]), key: Some(v), mode: SetMode::Create });
            }
        }
        let p = if edits.is_empty() { None } else { Some(prepare(xl, self.ino, &edits)?) };
        let (res, blocks, kind) = p.as_ref().map_or((0, 0, Resv::Free), |p| p.need());
        let mut tp = xl.trans_alloc_blocks(RES_BASE + res, blocks, kind)?;
        let mut d = Dfops::new();
        let mut a = Alloc::new(xl, &mut tp);
        if let Some(p) = p {
            let (ino, fk) = p.fork();
            if let Err(e) = lock_fork_ags(&mut a, ino, fk, &[(0, u64::MAX)]) {
                drop(a);
                let _ = xl.trans_cancel(tp);
                return Err(e);
            }
            if let Some(e) = p.exec(&mut a, &mut d, now)? {
                // nothing changed: the intent stays open
                a.finish(&mut d)?;
                drop(a);
                xl.trans_commit(tp)?;
                return Err(e);
            }
        }
        a.xl.log_raw(a.tp, Key::Done(id), done_item(LI_ATTRD, id)?)?;
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)
    }
}

/// Bytes the attribute fork of a new inode takes for its first parent pointer, at most, with its value in the inode.
pub(crate) fn parent_fork(name: &[u8]) -> usize {
    round8(4 + sf_entry(name.len(), 12)).max(AMIN)
}

/// What the data fork leaves for the attribute fork: (bytes the data fork uses, may the fork
/// offset change).
pub(crate) fn dfork_used(ip: &[u8]) -> (usize, bool) {
    let n = if nr64(ip) { be64(ip, 24).min(1 << 32) as usize } else { be32(ip, 76) as usize };
    match ip[5] {
        FMT_DEV => (4, true),
        FMT_UUID => (16, true),
        FMT_LOCAL => (be64(ip, 56) as usize, true),
        FMT_EXTENTS => (n * 16, true),
        _ => (0, false),
    }
}

/// The size of the attribute fork when it has to hold `need` bytes: what is there, or a bigger one when the data fork leaves room.
pub(crate) fn afork_cap(ip: &[u8], need: usize) -> Option<usize> {
    let lit = ip.len() - DINODE_CORE_SIZE;
    let fo = ip[82] as usize;
    let cur = if fo == 0 { 0 } else { lit.checked_sub(fo * 8)? };
    let (dused, movable) = dfork_used(ip);
    // device and uuid inodes have a fixed fork offset (their data is 8 / 16 bytes, the offset is exactly that)
    let max = match ip[5] {
        FMT_DEV => return (need <= lit - 8).then_some(lit - 8),
        FMT_UUID => return (need <= lit - 16).then_some(lit - 16),
        _ if movable => lit - round8(dused).max(DMIN).min(lit),
        _ => cur,
    };
    if need <= cur && cur >= AMIN {
        Some(cur)
    } else if round8(need).max(AMIN) <= max {
        Some(round8(need).max(AMIN).max(cur))
    } else {
        None
    }
}

/// The size of the attribute fork for `n` extents: as a list, else as the root of a tree.
pub(crate) fn afork_exts_cap(ip: &[u8], n: usize) -> Option<usize> {
    afork_cap(ip, 16 * n.max(1)).or_else(|| afork_cap(ip, AMIN))
}

/// Where the planned entries go.
struct Plan {
    form: AForm,
    forkoff: u8,
    /// Final entries (leaf: remote values marked with a placeholder block, assigned later).
    ents: Vec<XAttr>,
    /// Entries (index into `ents`) that become remote values now (written new).
    fresh_remote: Vec<usize>,
    /// Old remote value block ranges (first block, count) that are freed.
    freed: Vec<(u32, u32)>,
    free_leaf: bool,
    new_leaf: bool,
}

fn sf_bytes_len(ents: &[XAttr]) -> usize {
    4 + ents.iter().map(|e| sf_entry(e.name.len(), e.value.len())).sum::<usize>()
}
fn sf_possible(ents: &[XAttr]) -> bool {
    // the header's count is one byte
    ents.len() <= 255 && ents.iter().all(|e| e.value.len() <= 255 && e.name.len() <= 255) && sf_bytes_len(ents) <= u16::MAX as usize
}

/// Decide local or remote against the space of one leaf block. Every entry without a remote
/// value is a local candidate; the new entry (`newi`) goes remote when its local form is as big as
/// half a block, and the biggest local values go remote until the block holds everything. Entries
/// turned remote are listed in `fresh` (their `rem` is a placeholder). False when that does not fit: the da-node form is needed.
/// Where that form is written (blocks of 4 KiB), a value that a leaf of the tree would hold stays in the leaf: a block for each
/// small value would use up the extents that the fork has room for.
fn leaf_layout(bs: usize, ents: &mut [XAttr], newi: Option<usize>, fresh: &mut Vec<usize>) -> bool {
    let ls = |e: &XAttr| local_size(e.name.len(), e.value.len());
    let rs = |e: &XAttr| remote_size(e.name.len());
    let mut used = LEAF_HDR + ENT * ents.len();
    for e in ents.iter() {
        used += if e.rem.is_some() { rs(e) } else { ls(e) };
    }
    if let Some(i) = newi {
        if ents[i].rem.is_none() && ls(&ents[i]) >= bs / 2 - ENT {
            used = used - ls(&ents[i]) + rs(&ents[i]);
            ents[i].rem = Some(u32::MAX);
            fresh.push(i);
        }
    }
    if used <= bs {
        return true;
    }
    let mut order: Vec<usize> = (0..ents.len()).filter(|&i| ents[i].rem.is_none()).collect();
    if bs >= 4096 {
        order.retain(|&i| ls(&ents[i]) > crate::attrnode::LOCAL_MAX);
    }
    order.sort_by_key(|&i| core::cmp::Reverse(ents[i].value.len()));
    for i in order {
        used = used - ls(&ents[i]) + rs(&ents[i]);
        ents[i].rem = Some(u32::MAX);
        fresh.push(i);
        if used <= bs {
            return true;
        }
    }
    false
}

fn plan<D: LogDev>(xl: &XLog<D>, ino: u64, cur: &Old, mut ents: Vec<XAttr>, newi: Option<usize>) -> Result<Plan> {
    let removing = newi.is_none();
    let ip = xl.inode_view(ino)?;
    let isz = ip.len();
    let bs = xl.sb.blocksize as usize;
    let lit = isz - DINODE_CORE_SIZE;
    let fo = ip[82] as usize;
    let (dused, movable) = dfork_used(&ip);
    if dused > if fo == 0 { lit } else { fo * 8 } {
        return Err(LogError::Corrupt("attr: the data fork does not fit"));
    }
    let forced = matches!(ip[5], FMT_DEV | FMT_UUID);
    let forkoff_for = |cap: usize| ((lit - cap) / 8) as u8;
    let cap_for = |need: usize| afork_cap(&ip, need);
    // the form
    let mut p = Plan { form: AForm::None, forkoff: 0, ents: vec![], fresh_remote: vec![], freed: vec![], free_leaf: false, new_leaf: false };
    if ents.is_empty() {
        p.freed = cur.rems.iter().map(|&(l, vl)| (l, rmt_blocks(bs, vl) as u32)).collect();
        p.free_leaf = cur.form == AForm::Leaf;
        // a data fork that cannot move (btree root spaced for its capacity) keeps the offset: an empty
        // attribute fork stays behind, as Linux leaves one
        p.forkoff = if movable || forced { 0 } else { fo as u8 };
        return Ok(p);
    }
    let want_sf = sf_possible(&ents) && match cur.form {
        AForm::Leaf => removing,
        _ => true,
    };
    let sf_cap = if want_sf { cap_for(sf_bytes_len(&ents)) } else { None };
    if let Some(sf_cap) = sf_cap {
        p.form = AForm::Sf;
        p.forkoff = forkoff_for(sf_cap);
        p.freed = cur.rems.iter().map(|&(l, vl)| (l, rmt_blocks(bs, vl) as u32)).collect();
        p.free_leaf = cur.form == AForm::Leaf;
        for e in ents.iter_mut() {
            e.rem = None;
        }
        p.ents = ents;
        return Ok(p);
    }
    // the leaf form
    p.form = AForm::Leaf;
    p.new_leaf = cur.form != AForm::Leaf;
    // old remote entries that were replaced or removed are not in `ents` with their block any more
    let mut fresh = Vec::new();
    if cur.form != AForm::Leaf {
        for e in ents.iter_mut() {
            e.rem = None;
        }
    }
    if !leaf_layout(bs, &mut ents, newi, &mut fresh) {
        return Err(NODE_FORM);
    }
    p.freed = cur
        .rems
        .iter()
        .map(|&(l, vl)| (l, rmt_blocks(bs, vl) as u32))
        .filter(|(l, _)| !ents.iter().any(|e| e.rem == Some(*l)))
        .collect();
    p.fresh_remote = fresh;
    // extents the fork will need: what stays after the frees, one per new value (a placement in one piece), the leaf
    let mut kept = Fork { exts: cur.exts.clone(), ..Default::default() };
    for &(l, n) in &p.freed {
        kept.cut(l as u64, n as u64)?;
    }
    let est = kept.exts.len() + p.fresh_remote.len() + usize::from(p.new_leaf);
    let cap = afork_exts_cap(&ip, est).ok_or(LogError::Unsupported("attribute fork cannot grow (the data fork needs the space)"))?;
    p.forkoff = forkoff_for(cap);
    p.ents = ents;
    Ok(p)
}

fn first_fit(fk: &Fork, n: u64) -> u64 {
    let mut cur = 1u64;
    for e in &fk.exts {
        if e.end() <= cur {
            continue;
        }
        if e.off >= cur + n {
            break;
        }
        cur = e.end().max(cur);
    }
    cur
}

/// A change that leaves the attributes in the short form or in one leaf.
pub(crate) struct Flat {
    ino: u64,
    p: Plan,
    fk: Fork,
    after: Fork,
    gone: Vec<Ext>,
    allocated: Vec<(Ext, u64)>, // (extent, rmap file offset)
    starts: Vec<(usize, u32)>,
    need: (u32, u64, Resv),
}

fn flat<D: LogDev>(xl: &XLog<D>, ino: u64, cur: &Old, ents: Vec<XAttr>, newi: Option<usize>) -> Result<Flat> {
    let p = plan(xl, ino, cur, ents, newi)?;
    let bs = xl.sb.blocksize as usize;
    let new_blocks: usize = usize::from(p.new_leaf) + p.fresh_remote.iter().map(|&i| rmt_blocks(bs, p.ents[i].value.len())).sum::<usize>();
    let old_blocks: usize = p.freed.iter().map(|f| f.1 as usize).sum::<usize>() + usize::from(p.free_leaf);
    let mut res = ((new_blocks + 4) * (bs + 256) + old_blocks * 192) as u32;
    // blocks: what the change takes (a leaf, remote values), or what a removal can need to split
    let (mut blocks, kind) = if new_blocks > 0 {
        (crate::resv::attr_set(xl, new_blocks as u64, 1 + p.fresh_remote.len() as u64)?, Resv::Normal)
    } else if old_blocks > 0 {
        (crate::resv::attr_remove(xl, p.freed.len() as u64 + u64::from(p.free_leaf))?, Resv::Free)
    } else {
        (0, Resv::Normal)
    };
    // the lists the change works in, with room for all it does, before the transaction starts: every new
    // run adds an extent, every cut splits at most one
    let most = cur.exts.len() + p.fresh_remote.len() + p.freed.len() + 2;
    let mut fk = if cur.form == AForm::Leaf { load_attr(xl, ino)? } else { new_attr_fork(xl)? };
    fk.reserve(most)?;
    if p.form == AForm::Leaf {
        let cap = xl.sb.inodesize as usize - DINODE_CORE_SIZE - p.forkoff as usize * 8;
        let (b, l) = tree_need(xl, &fk, cap, most - cur.exts.len());
        blocks += b;
        res += l;
    }
    let mut after = Fork::default();
    after.reserve(most)?;
    let mut gone: Vec<Ext> = Vec::new();
    gone.try_reserve_exact(most).map_err(|_| LogError::NoMemory)?;
    let mut allocated: Vec<(Ext, u64)> = Vec::new(); // (extent, rmap file offset)
    allocated.try_reserve_exact(p.fresh_remote.len() + 1).map_err(|_| LogError::NoMemory)?;
    let mut starts: Vec<(usize, u32)> = Vec::new();
    starts.try_reserve_exact(p.fresh_remote.len()).map_err(|_| LogError::NoMemory)?;
    Ok(Flat { ino, p, fk, after, gone, allocated, starts, need: (res, blocks, kind) })
}

/// Blocks and log bytes for the tree of an attribute fork of `cap` bytes that `k` edits touch: none while the list fits.
pub(crate) fn tree_need<D: LogDev>(xl: &XLog<D>, fk: &Fork, cap: usize, k: usize) -> (u64, u32) {
    let b = crate::resv::fork_need(xl, fk, cap, k as u64);
    if b == 0 && fk.bmbt.is_empty() { (0, 0) } else { (b, fork_res_of(xl, fk, 0, k)) }
}

impl Flat {
    fn exec<D: LogDev>(self, a: &mut Alloc<D>, d: &mut Dfops, now: Now) -> Result<Option<LogError>> {
        let Flat { ino, mut p, mut fk, mut after, mut gone, mut allocated, mut starts, .. } = self;
        let sb = a.xl.sb.clone();
        let bs = sb.blocksize as usize;
        let bb = (sb.blocksize / 512) as u32;
        let brk = a.xl.attr_brk;
        // ---- allocation first: a failure here is undone before anything else changed
        let mut ok = true;
        let mut alloc_run = |a: &mut Alloc<D>, d: &mut Dfops, fk: &mut Fork, off: u64, n: u32| -> Result<bool> {
            let owner = Owner::File { ino, off, flags: RMAP_ATTR_FORK };
            let req = Req { minlen: n, maxlen: n, near: None, exact: false, owner };
            match a.alloc_vextent(d, sb.ino_agno(ino), &req)? {
                Some(e) => {
                    let fsb = ((e.agno as u64) << sb.agblklog) | e.agbno as u64;
                    let x = Ext { off, fsb, len: e.len, unw: false };
                    fk.insert(x)?;
                    allocated.push((x, off));
                    Ok(true)
                }
                None => Ok(false),
            }
        };
        // free ranges are unmapped later; for the placement they count as mapped (their blocks stay
        // until the transaction's frees finish), so new values never reuse a block number of this change
        if p.new_leaf {
            ok = alloc_run(a, d, &mut fk, 0, 1)?;
        }
        if ok {
            for &i in &p.fresh_remote {
                let n = rmt_blocks(bs, p.ents[i].value.len()) as u32;
                let l = first_fit(&fk, n as u64);
                if l + n as u64 > u32::MAX as u64 {
                    ok = false;
                    break;
                }
                if !alloc_run(a, d, &mut fk, l, n)? {
                    ok = false;
                    break;
                }
                starts.push((i, l as u32));
            }
        }
        // the extent list the fork will hold
        after.exts.extend_from_slice(&fk.exts);
        if ok {
            for &(l, n) in &p.freed {
                after.cut_into(l as u64, n as u64, &mut gone)?;
            }
            if p.free_leaf {
                after.cut_into(0, 1, &mut gone)?;
            }
        }
        if !ok {
            // give back what was taken: nothing else of this transaction changed anything
            for (x, off) in allocated {
                a.free_extent(d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off, flags: RMAP_ATTR_FORK })?;
            }
            return Ok(Some(LogError::NoSpace));
        }
        for &(i, l) in &starts {
            p.ents[i].rem = Some(l);
        }
        // ---- the blocks that go
        let mut freed_blocks = 0i64;
        for &(l, n) in &p.freed {
            fk.cut_into(l as u64, n as u64, &mut gone)?;
            for x in &gone {
                for k in 0..x.len as u64 {
                    a.xl.buf_inval(a.tp, sb.fsb_daddr(x.fsb + k), bb, BLFT_ATTR_RMT)?;
                }
                a.free_extent(d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off: x.off, flags: RMAP_ATTR_FORK })?;
                freed_blocks += x.len as i64;
            }
        }
        if p.free_leaf {
            fk.cut_into(0, 1, &mut gone)?;
            for x in &gone {
                a.xl.buf_inval(a.tp, sb.fsb_daddr(x.fsb), bb, BLFT_ATTR_LEAF)?;
                a.free_extent(d, ext_of(&sb, x.fsb, x.len), Owner::File { ino, off: x.off, flags: RMAP_ATTR_FORK })?;
                freed_blocks += x.len as i64;
            }
        }
        let added: i64 = allocated.iter().map(|(x, _)| x.len as i64).sum();
        if p.form != AForm::Leaf {
            // the tree of the extent list goes with the last extent
            freed_blocks += free_tree(a, d, ino, &fk)?;
        }
        let delta = if brk & ATTR_BREAK_NO_NBLOCKS != 0 { 0 } else { added - freed_blocks };
        // ---- the inode
        {
            let ip = a.xl.inode_mut(a.tp, ino)?;
            let isz = ip.len();
            let old_fo = ip[82] as usize;
            let old_start = if old_fo == 0 { isz } else { DINODE_CORE_SIZE + old_fo * 8 };
            let big = nr64(ip);
            if p.form != AForm::Leaf {
                let nb = be64(ip, 64) as i64 + delta;
                ip[64..72].copy_from_slice(&(nb as u64).to_be_bytes());
            }
            match p.form {
                AForm::None => {
                    ip[old_start.min(isz)..].fill(0);
                    ip[82] = p.forkoff;
                    ip[83] = FMT_EXTENTS;
                    if big { ip[76..80].fill(0) } else { ip[80..82].fill(0) }
                }
                f => {
                    let new_start = DINODE_CORE_SIZE + p.forkoff as usize * 8;
                    ip[old_start.min(new_start)..].fill(0);
                    ip[82] = p.forkoff;
                    if f == AForm::Sf {
                        let sfb = sf_bytes(&p.ents);
                        if new_start + sfb.len() > isz {
                            return Err(LogError::Corrupt("attr: short form does not fit the fork"));
                        }
                        ip[83] = FMT_LOCAL;
                        if big { ip[76..80].fill(0) } else { ip[80..82].fill(0) }
                        ip[new_start..new_start + sfb.len()].copy_from_slice(&sfb);
                    }
                }
            }
        }
        if p.form == AForm::Leaf {
            store(a, d, ino, &mut fk, delta)?;
        } else {
            a.xl.log_inode_afork(a.tp, ino)?;
        }
        stamp(a, ino, now, &[48])?;
        // ---- the block images
        if p.form == AForm::Leaf {
            let uuid = sb.block_uuid();
            let lfsb = after.lookup(0).ok_or(LogError::Corrupt("attr: leaf not mapped"))?.fsb;
            let daddr = sb.fsb_daddr(lfsb);
            let img = render_leaf(bs, daddr, ino, &uuid, &p.ents, brk);
            let b = a.xl.buf_get_new(a.tp, daddr, bb, BLFT_ATTR_LEAF)?;
            b.copy_from_slice(&img);
            a.xl.log_buf(a.tp, daddr, 0, bs)?;
            for &(i, l) in &starts {
                let v = &p.ents[i].value;
                let n = rmt_blocks(bs, v.len());
                for k in 0..n {
                    let lb = l as u64 + k as u64;
                    let e = after.lookup(lb).ok_or(LogError::Corrupt("attr: value block not mapped"))?;
                    let daddr = sb.fsb_daddr(e.fsb + (lb - e.off));
                    let off = k * rmt_payload(bs);
                    let part = &v[off..(off + rmt_payload(bs)).min(v.len())];
                    let img = render_rmt(bs, daddr, ino, &uuid, off as u32, part, brk);
                    let b = a.xl.buf_get_new(a.tp, daddr, bb, BLFT_ATTR_RMT)?;
                    b.copy_from_slice(&img);
                    a.xl.log_buf(a.tp, daddr, 0, bs)?;
                }
            }
        }
        Ok(None)
    }
}

fn sf_bytes(ents: &[XAttr]) -> Vec<u8> {
    let mut b = vec![0u8; 4];
    for e in ents {
        b.push(e.name.len() as u8);
        b.push(e.value.len() as u8);
        b.push(e.flags & (NSMASK | ATTR_PARENT));
        b.extend_from_slice(&e.name);
        b.extend_from_slice(&e.value);
    }
    let t = b.len() as u16;
    b[0..2].copy_from_slice(&t.to_be_bytes());
    b[2] = ents.len() as u8;
    b
}

pub(crate) fn render_rmt(bs: usize, daddr: u64, ino: u64, uuid: &[u8; 16], off: u32, part: &[u8], brk: u32) -> Vec<u8> {
    let mut b = vec![0u8; bs];
    b[0..4].copy_from_slice(&ATTR_RMT_MAGIC.to_be_bytes());
    let o = if brk & ATTR_BREAK_RMT_OFFSET != 0 { 0 } else { off };
    b[4..8].copy_from_slice(&o.to_be_bytes());
    b[8..12].copy_from_slice(&(part.len() as u32).to_be_bytes());
    b[16..32].copy_from_slice(uuid);
    b[32..40].copy_from_slice(&ino.to_be_bytes());
    b[40..48].copy_from_slice(&daddr.to_be_bytes());
    b[48..56].fill(0xff);
    b[RMT_HDR..RMT_HDR + part.len()].copy_from_slice(part);
    update_cksum(&mut b, RMT_CRC_OFF);
    b
}

/// The leaf block of `ents` (hash order, names packed from the end, one free region).
fn render_leaf(bs: usize, daddr: u64, ino: u64, uuid: &[u8; 16], ents: &[XAttr], brk: u32) -> Vec<u8> {
    let mut b = vec![0u8; bs];
    b[8..10].copy_from_slice(&ATTR3_LEAF_MAGIC.to_be_bytes());
    b[16..24].copy_from_slice(&daddr.to_be_bytes());
    b[32..48].copy_from_slice(uuid);
    b[48..56].copy_from_slice(&ino.to_be_bytes());
    let mut order: Vec<(u32, &XAttr)> = ents.iter().map(|e| (attr_hash(e.flags, &e.name, &e.value), e)).collect();
    if brk & ATTR_BREAK_UNSORTED == 0 {
        order.sort_by_key(|(h, _)| *h);
    }
    let mut top = bs;
    let mut used = 0usize;
    for (i, (h, e)) in order.iter().enumerate() {
        let (sz, flags) = match e.rem {
            None => (local_size(e.name.len(), e.value.len()), ATTR_LOCAL | e.flags),
            Some(_) => (remote_size(e.name.len()), e.flags),
        };
        top -= sz;
        used += sz;
        match e.rem {
            None => {
                b[top..top + 2].copy_from_slice(&(e.value.len() as u16).to_be_bytes());
                b[top + 2] = e.name.len() as u8;
                b[top + 3..top + 3 + e.name.len()].copy_from_slice(&e.name);
                b[top + 3 + e.name.len()..top + 3 + e.name.len() + e.value.len()].copy_from_slice(&e.value);
            }
            Some(l) => {
                b[top..top + 4].copy_from_slice(&l.to_be_bytes());
                b[top + 4..top + 8].copy_from_slice(&(e.value.len() as u32).to_be_bytes());
                b[top + 8] = e.name.len() as u8;
                b[top + 9..top + 9 + e.name.len()].copy_from_slice(&e.name);
            }
        }
        let o = LEAF_HDR + i * ENT;
        b[o..o + 4].copy_from_slice(&h.to_be_bytes());
        b[o + 4..o + 6].copy_from_slice(&(top as u16).to_be_bytes());
        b[o + 6] = flags;
    }
    let n = order.len();
    b[56..58].copy_from_slice(&(n as u16).to_be_bytes());
    let u = if brk & ATTR_BREAK_BAD_USED != 0 { used + 4 } else { used };
    b[58..60].copy_from_slice(&(u as u16).to_be_bytes());
    b[60..62].copy_from_slice(&(top as u16).to_be_bytes());
    // holes 0, freemap[0] = the gap between the entry table and the names
    let base = LEAF_HDR + n * ENT;
    b[64..66].copy_from_slice(&(base as u16).to_be_bytes());
    b[66..68].copy_from_slice(&((top - base) as u16).to_be_bytes());
    update_cksum(&mut b, DA3_CRC_OFF);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sf_bytes_layout() {
        let e = vec![XAttr::new(0, b"a", b"xy"), XAttr::new(NS_ROOT, b"bb", b"")];
        let b = sf_bytes(&e);
        assert_eq!(be16(&b, 0) as usize, b.len());
        assert_eq!(b[2], 2);
        let sf = SfAttrs::parse(&b).unwrap();
        let v: Vec<_> = sf.iter().map(|a| a.unwrap()).collect();
        assert_eq!((v[0].name, v[0].value, v[0].flags), (&b"a"[..], &b"xy"[..], 0));
        assert_eq!((v[1].name, v[1].value, v[1].flags), (&b"bb"[..], &b""[..], ATTR_ROOT));
    }

    #[test]
    fn sizes() {
        assert_eq!(local_size(1, 1), 8);
        assert_eq!(remote_size(1), 12);
        assert_eq!(remote_size(3), 16);
        assert_eq!(rmt_blocks(4096, 65536), 17);
        assert_eq!(rmt_blocks(1024, 1), 1);
    }

    #[test]
    fn leaf_layout_prefers_remote_for_big_values() {
        let mut e = vec![XAttr::new(0, b"small", b"v"), XAttr::new(0, b"big", &[7u8; 3000])];
        let mut fresh = vec![];
        assert!(leaf_layout(4096, &mut e, Some(1), &mut fresh));
        assert_eq!(fresh, vec![1]);
        assert!(e[1].rem.is_some() && e[0].rem.is_none());
        // everything remote still does not fit: refused
        let mut many: Vec<XAttr> = (0..400).map(|i| XAttr::new(0, alloc::format!("n{:04}", i).as_bytes(), &[1u8; 300])).collect();
        assert!(!leaf_layout(1024, &mut many, Some(0), &mut vec![]));
    }
}
