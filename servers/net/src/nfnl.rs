//! NETLINK_NETFILTER / NFNL_SUBSYS_NFTABLES control plane.
//! `fwd` and `fwd6` evaluate the rules for forwarded packets and translation,
//! `nfhook` for what the stacks receive and send.
//!
//! Objects (tables, chains, rules, anonymous/named sets and their elements) are
//! stored per network namespace in their RESOLVED form: the IDs `nft` uses to
//! refer to objects created earlier in the same batch (CHAIN_ID, SET_ID,
//! POSITION_ID, the `__set%d` naming) are rewritten to names/handles at
//! commit, so a dump decodes back exactly like the Linux kernel's. Rule
//! expressions are kept as the raw NFTA_RULE_EXPRESSIONS bytes (after that
//! rewrite); the dump re-emits them, `nft` decompiles them. `nfeval` compiles
//! and evaluates them; what it does not know is refused (EOPNOTSUPP).
//!
//! A batch is applied to a shadow copy of the namespace state and swapped in at
//! BATCH_END (generation +1); the first error discards it. The state is an
//! immutable `Arc`: writers build the next one and readers evaluate the current
//! one without the `NF` lock, which only covers the lookup and the swap.
//! `finish` checks the limits and the jump graph before a state is swapped in
//! and prepares what the datapath needs from it.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{Bound, Deref};
use core::sync::atomic::Ordering::Relaxed;
use spin::Mutex;

use crate::nfeval::{self, Counter, Cx, Flow, Op};
pub use crate::nfeval::{ct_state, Ifc, Nat, Pkt, CT_EST, CT_REL, H_FWD, H_OUT, H_POST, H_PRE};

pub const NETLINK_NETFILTER: usize = 12;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_ROOT: u16 = 0x100;
const NLM_F_MATCH: u16 = 0x200;
const NLM_F_DUMP: u16 = NLM_F_ROOT | NLM_F_MATCH;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const NLM_F_APPEND: u16 = 0x800;
const NLA_F_NESTED: u16 = 0x8000;

const BATCH_BEGIN: u16 = 0x10;
const BATCH_END: u16 = 0x11;
const SUBSYS_NFTABLES: u16 = 10;

const NEWTABLE: u16 = 0;
const GETTABLE: u16 = 1;
const DELTABLE: u16 = 2;
const NEWCHAIN: u16 = 3;
const GETCHAIN: u16 = 4;
const DELCHAIN: u16 = 5;
const NEWRULE: u16 = 6;
const GETRULE: u16 = 7;
const DELRULE: u16 = 8;
const NEWSET: u16 = 9;
const GETSET: u16 = 10;
const DELSET: u16 = 11;
const NEWSETELEM: u16 = 12;
const GETSETELEM: u16 = 13;
const DELSETELEM: u16 = 14;
const NEWGEN: u16 = 15;
const GETGEN: u16 = 16;
const GETOBJ: u16 = 19;
const GETFLOWTABLE: u16 = 23;
const DESTROY_BASE: u16 = 26; // DESTROYTABLE..DESTROYOBJ = DEL* + 24 (table 26, chain 27, rule 28, set 29, elem 30)

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EBUSY: i32 = 16;
const EEXIST: i32 = 17;
const EINVAL: i32 = 22;
const EFBIG: i32 = 27;
const ENOSPC: i32 = 28;
const EMLINK: i32 = 31;
const ELOOP: i32 = 40;
const ENOMEM: i32 = 12;
const EOPNOTSUPP: i32 = 95;
const ERESTART: i32 = 85;

const DGRAM_MAX: usize = 4096;

// ---- attribute helpers ----------------------------------------------------

pub(crate) fn pad4(n: usize) -> usize { (n + 3) & !3 }

/// Top-level attributes of a message body as (type without flags, payload).
#[derive(Clone, Copy)]
pub(crate) struct Attrs<'a>(&'a [u8]);

pub(crate) fn attrs(b: &[u8]) -> Attrs<'_> { Attrs(b) }

impl<'a> Iterator for Attrs<'a> {
    type Item = (u16, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        let b = self.0;
        if b.len() < 4 { return None; }
        let l = u16::from_ne_bytes([b[0], b[1]]) as usize;
        let t = u16::from_ne_bytes([b[2], b[3]]) & 0x3fff;
        if l < 4 || l > b.len() { self.0 = &[]; return None; }
        self.0 = b.get(pad4(l)..).unwrap_or(&[]);
        Some((t, &b[4..l]))
    }
}

pub(crate) fn find<'a>(a: &Attrs<'a>, t: u16) -> Option<&'a [u8]> {
    let mut a = *a;
    a.find(|x| x.0 == t).map(|x| x.1)
}

// ---- memory ----------------------------------------------------------------
//
// How much a request needs is the program's choice, and no lock is held while it is handled. What may be large answers
// ENOMEM (`push`, `copy`, `gather`, `Buf`, `own`); what is kept has bounded pieces, and a small allocation waits for memory.

fn push<T>(v: &mut Vec<T>, x: T) -> Result<(), i32> {
    v.try_reserve(1).map_err(|_| ENOMEM)?;
    v.push(x);
    Ok(())
}

fn copy(b: &[u8]) -> Result<Vec<u8>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(b.len()).map_err(|_| ENOMEM)?;
    v.extend_from_slice(b);
    Ok(v)
}

fn gather<T>(it: impl Iterator<Item = T>) -> Result<Vec<T>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(it.size_hint().0).map_err(|_| ENOMEM)?;
    for x in it { push(&mut v, x)?; }
    Ok(v)
}

/// The copy of an attribute to keep; EINVAL above `MAX_ATTR`.
fn keep(b: &[u8]) -> Result<Vec<u8>, i32> { if b.len() > MAX_ATTR { Err(EINVAL) } else { copy(b) } }
fn keep_opt(b: Option<&[u8]>) -> Result<Option<Vec<u8>>, i32> { b.map(keep).transpose() }

/// The name of a new object.
fn new_name(n: &[u8]) -> Result<Vec<u8>, i32> { if n.is_empty() || n.len() > 255 { Err(EINVAL) } else { copy(n) } }

/// Bytes being written; `done` is ENOMEM when some did not fit.
#[derive(Default)]
struct Buf { v: Vec<u8>, short: bool }
impl Buf {
    fn new() -> Buf { Buf::default() }
    fn add(&mut self, b: &[u8]) {
        if self.short || self.v.try_reserve(b.len()).is_err() { self.short = true; return; }
        self.v.extend_from_slice(b);
    }
    fn pad(&mut self) { self.add(&[0; 3][..pad4(self.v.len()) - self.v.len()]); }
    fn done(self) -> Result<Vec<u8>, i32> { if self.short { Err(ENOMEM) } else { Ok(self.v) } }
}

/// The copy of an object that a batch changes.
trait Dup: Sized { fn dup(&self) -> Result<Self, i32>; }

/// `Arc::make_mut` that can answer ENOMEM.
fn own<T: Dup>(a: &mut Arc<T>) -> Result<&mut T, i32> {
    if Arc::get_mut(a).is_none() { *a = Arc::new(a.dup()?); }
    Arc::get_mut(a).ok_or(ENOMEM)
}

fn put(o: &mut Buf, t: u16, body: &[u8]) {
    o.add(&((4 + body.len()) as u16).to_ne_bytes());
    o.add(&t.to_ne_bytes());
    o.add(body);
    o.pad();
}

/// A nested attribute.
fn put_buf(o: &mut Buf, t: u16, body: Buf) {
    o.short |= body.short;
    put(o, t | NLA_F_NESTED, &body.v);
}

fn put_str(o: &mut Buf, t: u16, s: &[u8]) {
    o.add(&((5 + s.len()) as u16).to_ne_bytes());
    o.add(&t.to_ne_bytes());
    o.add(s);
    o.add(&[0]);
    o.pad();
}

fn put_be32(o: &mut Buf, t: u16, v: u32) { put(o, t, &v.to_be_bytes()); }
fn put_be64(o: &mut Buf, t: u16, v: u64) { put(o, t, &v.to_be_bytes()); }

pub(crate) fn be32(b: &[u8]) -> Option<u32> { if b.len() >= 4 { Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]])) } else { None } }
pub(crate) fn be64(b: &[u8]) -> Option<u64> {
    if b.len() >= 8 { let mut x = [0u8; 8]; x.copy_from_slice(&b[..8]); Some(u64::from_be_bytes(x)) } else { None }
}

/// NUL-terminated string payload without the NUL.
pub(crate) fn cstr(b: &[u8]) -> &[u8] {
    match b.iter().position(|&c| c == 0) { Some(i) => &b[..i], None => b }
}

fn nlmsg(ty: u16, flags: u16, seq: u32, pid: u32, family: u8, res_id: u16, body: Buf) -> Result<Vec<u8>, i32> {
    let mut m = Buf::new();
    m.short = body.short || m.v.try_reserve_exact(20 + pad4(body.v.len())).is_err();
    m.add(&((20 + body.v.len()) as u32).to_ne_bytes());
    m.add(&ty.to_ne_bytes());
    m.add(&flags.to_ne_bytes());
    m.add(&seq.to_ne_bytes());
    m.add(&pid.to_ne_bytes());
    m.add(&[family, 0]);
    m.add(&res_id.to_be_bytes());
    m.add(&body.v);
    m.pad();
    m.done()
}

/// NLMSG_ERROR for the request header `h` (16 bytes); errno 0 is an ACK.
fn nlerr(h: &[u8], pid: u32, errno: i32) -> Vec<u8> {
    let mut m = Vec::with_capacity(36);
    m.extend_from_slice(&36u32.to_ne_bytes());
    m.extend_from_slice(&NLMSG_ERROR.to_ne_bytes());
    m.extend_from_slice(&0u16.to_ne_bytes());
    m.extend_from_slice(&h[8..12]);
    m.extend_from_slice(&pid.to_ne_bytes());
    m.extend_from_slice(&(-errno).to_ne_bytes());
    m.extend_from_slice(&h[..16]);
    m
}

/// Pack reply messages into datagrams of at most DGRAM_MAX bytes.
fn pack(msgs: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>, i32> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    for m in msgs {
        match out.last_mut() {
            Some(d) if d.len() + m.len() <= DGRAM_MAX => { d.try_reserve(m.len()).map_err(|_| ENOMEM)?; d.extend_from_slice(&m); }
            _ => push(&mut out, m)?,
        }
    }
    Ok(out)
}

// ---- state ----------------------------------------------------------------

// Limits of one network namespace (Linux charges the memory to the cgroup
// instead). Exceeding a count is ENOSPC, the bytes ENOMEM.
const MAX_TABLES: usize = 256;
const MAX_CHAINS: usize = 8192;
const MAX_SETS: usize = 4096;
const MAX_RULES: usize = 65536;
const MAX_ELEMS: usize = 65536;
const MAX_BYTES_INIT: usize = 32 << 20;
const MAX_BYTES_NS: usize = 4 << 20;
/// Charged per object on top of its variable parts.
const OBJ_COST: usize = 256;
/// Linux NFT_RULE_MAXEXPRS (EINVAL above).
const MAX_EXPRS: usize = 128;
/// Expression bytes of one rule (EFBIG above).
const MAX_RULE_BYTES: usize = 16384;
/// Bytes of an attribute or set element that is kept (EINVAL above). Linux takes 256 of user data and 64 of a value.
const MAX_ATTR: usize = 4096;
/// Linux NFT_JUMP_STACK_SIZE: chains on the longest path from a base chain.
pub(crate) const MAX_LEVELS: u32 = 16;
/// Jumps a namespace's base chains expand to when every one is taken.
const MAX_EXPANDED_JUMPS: u64 = 65536;
/// Reply bytes of one send after which a further dump is EBUSY.
const MAX_REPLY: usize = 1 << 20;
/// Attempts at a commit while others change the same namespace.
const COMMIT_TRIES: u32 = 16;

pub(crate) struct Rule {
    handle: u64, id: u32, exprs: Vec<u8>, userdata: Option<Vec<u8>>,
    /// Chains the verdicts of `exprs` jump or go to, one entry each time.
    jumps: Vec<Vec<u8>>,
    /// Sets its lookups name.
    sets: Vec<Vec<u8>>,
    /// `exprs` as they are evaluated.
    pub(crate) ops: Vec<Op>,
    /// Has a verdict that drops.
    drops: bool,
}

pub(crate) struct Chain {
    name: Vec<u8>, handle: u64, id: u32,
    /// Raw NFTA_CHAIN_HOOK body, TYPE string, POLICY (base chains only).
    hook: Option<Vec<u8>>, ctype: Option<Vec<u8>>, policy: Option<u32>,
    flags: Option<u32>, userdata: Option<Vec<u8>>,
    pub(crate) rules: Vec<Arc<Rule>>,
}

/// The elements of a set: in insertion order for dumps, by identity for add and
/// delete, by value for lookups.
#[derive(Clone, Default)]
struct Elems {
    next: u64,
    /// Raw NFTA_SET_ELEM_LIST_ELEMENTS entries (bodies of each LIST_ELEM).
    list: BTreeMap<u64, Vec<u8>>,
    keys: BTreeMap<Vec<u8>, u64>,
    /// Key values with the number of elements that have them: (elements or
    /// interval starts, interval ends).
    vals: BTreeMap<Vec<u8>, (u32, u32)>,
    /// Lengths `vals` has or had, as bits: normally the set's key length only.
    /// A value longer than the registers never matches and has no bit.
    lens: u128,
    bytes: usize,
}

/// The key value a lookup compares with, and whether it ends an interval
/// (NFT_SET_ELEM_INTERVAL_END).
fn elem_val(e: &[u8]) -> Option<(&[u8], bool)> {
    let a = attrs(e);
    let v = find(&a, 1).and_then(|k| find(&attrs(k), 1))?;
    Some((v, find(&a, 3).and_then(be32).unwrap_or(0) & 1 != 0))
}

impl Elems {
    /// False when an element with the same identity is there. `e` is not longer than `MAX_ATTR`.
    fn insert(&mut self, e: &[u8]) -> Result<bool, i32> {
        let k = elem_key(e)?;
        if self.keys.contains_key(&k) { return Ok(false); }
        let (list, val) = (keep(e)?, match elem_val(e) { Some((v, end)) => Some((copy(v)?, end)), None => None });
        self.next += 1;
        self.keys.insert(k, self.next);
        if let Some((v, end)) = val {
            if v.len() <= 64 { self.lens |= 1 << v.len(); }
            let n = self.vals.entry(v).or_insert((0, 0));
            if end { n.1 += 1; } else { n.0 += 1; }
        }
        self.bytes += OBJ_COST + e.len();
        self.list.insert(self.next, list);
        Ok(true)
    }
    /// False when no element has the identity of `e`.
    fn remove(&mut self, e: &[u8]) -> Result<bool, i32> {
        let Some(n) = self.keys.remove(&elem_key(e)?) else { return Ok(false) };
        let Some(old) = self.list.remove(&n) else { return Ok(false) };
        self.bytes -= OBJ_COST + old.len();
        if let Some((v, end)) = elem_val(&old) {
            let left = self.vals.get_mut(v).map_or((0, 0), |n| { if end { n.1 -= 1; } else { n.0 -= 1; } *n });
            if left == (0, 0) { self.vals.remove(v); }
        }
        Ok(true)
    }
    /// Is some element's value what the registers hold from byte `o` on? In an
    /// `interval` set: is the greatest value up to it the start of an interval
    /// (the end is the first value past it)?
    fn hit(&self, regs: &[u8; 64], o: usize, interval: bool) -> bool {
        let mut left = self.lens;
        while left != 0 {
            let len = left.trailing_zeros() as usize;
            left &= left - 1;
            if o + len > 64 { continue; }
            let key = &regs[o..o + len];
            if interval {
                // Values of one set have one length, so byte order is their order.
                let below = self.vals.range::<[u8], _>((Bound::Unbounded, Bound::Included(key))).next_back();
                if below.map_or(false, |(_, n)| n.0 > 0) { return true; }
            } else if self.vals.contains_key(key) { return true; }
        }
        false
    }
}

pub(crate) struct Set {
    name: Vec<u8>, handle: u64, id: u32,
    /// Remaining NFTA_SET_* attributes (flags, key/data type+len, policy, desc, userdata ...), raw, by type.
    attrs: Vec<(u16, Vec<u8>)>,
    /// NFT_SET_ANONYMOUS: goes with the last rule that uses it.
    anon: bool,
    /// NFT_SET_INTERVAL: the elements are the starts and ends of ranges.
    interval: bool,
    elems: Elems,
}

pub(crate) struct Table {
    family: u8, name: Vec<u8>, handle: u64, flags: u32, userdata: Option<Vec<u8>>,
    next_h: u64, chains: Vec<Arc<Chain>>, sets: Vec<Arc<Set>>,
    /// Position of each chain and set by name, as of the last commit.
    names: Arc<Names>,
}

impl Dup for Chain {
    fn dup(&self) -> Result<Chain, i32> {
        let opt = |o: &Option<Vec<u8>>| keep_opt(o.as_deref());
        Ok(Chain {
            name: copy(&self.name)?, handle: self.handle, id: self.id, hook: opt(&self.hook)?, ctype: opt(&self.ctype)?, policy: self.policy,
            flags: self.flags, userdata: opt(&self.userdata)?, rules: gather(self.rules.iter().cloned())?,
        })
    }
}

impl Dup for Set {
    fn dup(&self) -> Result<Set, i32> {
        let mut attrs = Vec::new();
        for (t, b) in &self.attrs { push(&mut attrs, (*t, copy(b)?))?; }
        // bounded: the elements are small pieces in trees (`Elems::insert`)
        let elems = self.elems.clone();
        Ok(Set { name: copy(&self.name)?, handle: self.handle, id: self.id, attrs, anon: self.anon, interval: self.interval, elems })
    }
}

impl Dup for Table {
    fn dup(&self) -> Result<Table, i32> {
        Ok(Table {
            family: self.family, name: copy(&self.name)?, handle: self.handle, flags: self.flags, userdata: keep_opt(self.userdata.as_deref())?,
            next_h: self.next_h, chains: gather(self.chains.iter().cloned())?, sets: gather(self.sets.iter().cloned())?, names: self.names.clone(),
        })
    }
}

impl Table {
    pub(crate) fn chain(&self, name: &[u8]) -> Option<&Chain> { self.chains.get(*self.names.chains.get(name)? as usize).map(|c| &**c) }
    pub(crate) fn set(&self, name: &[u8]) -> Option<&Set> { self.sets.get(*self.names.sets.get(name)? as usize).map(|s| &**s) }
}

impl Set {
    /// Is what the registers hold from byte `o` on in the set?
    pub(crate) fn hit(&self, regs: &[u8; 64], o: usize) -> bool { self.elems.hit(regs, o, self.interval) }
}

#[derive(Default)]
struct Names { chains: BTreeMap<Vec<u8>, u32>, sets: BTreeMap<Vec<u8>, u32> }

/// A base chain: where it hooks and where it is.
#[derive(Clone, Copy)]
struct Base {
    hook: u32, prio: i32, table: u32, chain: u32,
    /// Type `nat`: sees the first packet of a flow only.
    nat: bool,
    /// Can do more than accept and translate: it drops, counts or marks flows.
    acts: bool,
    /// Translates destinations.
    dnat: bool,
}

#[derive(Default)]
pub struct NfState {
    gen: u32, next_table: u64, tables: Vec<Table>,
    /// The base chains by priority, as of the last commit.
    base: Vec<Base>,
    /// See `dnat_ports`.
    dnat: Vec<(u16, u16)>,
    /// Why the batch being applied is refused, if more can be said than the errno.
    why: Option<&'static str>,
}

impl NfState {
    /// The shadow copy for a batch; `finish` makes the lists for the datapath.
    fn shadow(&self) -> Result<NfState, i32> {
        let mut tables = Vec::new();
        for t in &self.tables { push(&mut tables, t.dup()?)?; }
        Ok(NfState { gen: self.gen, next_table: self.next_table, tables, ..NfState::default() })
    }
}

/// The states by namespace.
static NF: Mutex<Vec<(u16, Arc<NfState>)>> = Mutex::new(Vec::new());

fn state_in(g: &[(u16, Arc<NfState>)], ns: u16) -> Option<&Arc<NfState>> {
    g.binary_search_by_key(&ns, |x| x.0).ok().map(|i| &g[i].1)
}

/// Replaced states. A packet may still be evaluated on one, under a lock of the datapath; the reference here is the last,
/// so that the state is not freed there but by [`free_old`].
static OLD: Mutex<Vec<Arc<NfState>>> = Mutex::new(Vec::new());
static OLD_ANY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// `old` is no longer the state of a namespace. Not under a lock: it is freed here when nobody reads it.
fn retire(old: Arc<NfState>) {
    {
        let mut g = OLD.lock();
        // No memory for the list: whoever reads it last frees it.
        if g.try_reserve(1).is_ok() { g.push(old); OLD_ANY.store(true, core::sync::atomic::Ordering::Release); }
    }
    free_old();
}

/// Free the replaced states nobody reads any more. The network thread calls it on every pass, without a lock.
pub fn free_old() {
    if !OLD_ANY.load(core::sync::atomic::Ordering::Acquire) { return; }
    loop {
        let one = {
            let mut g = OLD.lock();
            // Nobody can get another reference to a state whose only one is here.
            let i = g.iter().position(|s| Arc::strong_count(s) == 1);
            if g.is_empty() { OLD_ANY.store(false, core::sync::atomic::Ordering::Release); }
            i.map(|i| g.swap_remove(i))
        };
        let Some(one) = one else { return };
        drop(one); // outside the lock
    }
}

/// The committed state of `ns`; it does not change under the reader.
pub(crate) fn state(ns: u16) -> Option<Arc<NfState>> { state_in(&NF.lock(), ns).cloned() }

impl NfState {
    /// Can evaluating `hook` for what a stack receives or sends have an effect?
    pub(crate) fn acts(&self, hook: u32) -> bool { self.base.iter().any(|b| b.hook == hook && b.acts) }
    /// Does a chain at `hook` translate destinations?
    pub(crate) fn dnats(&self, hook: u32) -> bool { self.base.iter().any(|b| b.hook == hook && b.dnat) }
}

/// Any namespace has a table: lets the datapath skip the NF lock when nothing is configured.
/// Refreshed under the NF lock after every change (`refresh_any`).
static NF_ANY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn refresh_any(g: &[(u16, Arc<NfState>)]) {
    NF_ANY.store(g.iter().any(|(_, s)| !s.tables.is_empty()), core::sync::atomic::Ordering::Release);
}

/// False while no namespace has a table.
#[inline]
pub fn any_tables() -> bool { NF_ANY.load(core::sync::atomic::Ordering::Acquire) }

/// True when netns `ns` has at least one table.
pub fn has_tables(ns: u16) -> bool {
    if !any_tables() { return false; }
    state_in(&NF.lock(), ns).map_or(false, |s| !s.tables.is_empty())
}

/// Can a destination be translated for what netns `ns` sends itself?
pub fn translates_out(ns: u16) -> bool { state(ns).is_some_and(|s| s.dnats(H_OUT)) }

/// Drop a dead namespace's rules.
pub fn forget(ns: u16) {
    let mut g = NF.lock();
    let old = g.binary_search_by_key(&ns, |x| x.0).ok().map(|i| g.remove(i));
    refresh_any(&g);
    drop(g);
    if let Some((_, old)) = old { retire(old); } // outside the lock
    crate::nftrack::forget(ns);
}

fn find_table<'a>(st: &'a mut NfState, family: u8, name: &[u8]) -> Option<&'a mut Table> {
    st.tables.iter_mut().find(|t| t.family == family && t.name == name)
}

/// What a rule's resolved expressions refer to: the chains its verdicts jump to
/// and the sets its lookups name; and whether a verdict drops.
fn refs(exprs: &[u8]) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>, bool), i32> {
    let (mut jumps, mut sets, mut drops) = (Vec::new(), Vec::new(), false);
    for (_, e) in attrs(exprs) {
        let ea = attrs(e);
        let Some(d) = find(&ea, 2) else { continue };
        match find(&ea, 1).map(cstr) {
            Some(b"immediate") => {
                let Some(data) = find(&attrs(d), 2) else { continue };
                let Some(vd) = find(&attrs(data), 2) else { continue };
                let va = attrs(vd);
                if let Some(n) = find(&va, 2) { push(&mut jumps, copy(cstr(n))?)?; }
                drops |= find(&va, 1).and_then(be32) == Some(0);
            }
            Some(b"lookup") => if let Some(n) = find(&attrs(d), 1) { push(&mut sets, copy(cstr(n))?)?; },
            _ => {}
        }
    }
    Ok((jumps, sets, drops))
}

// ---- expression resolution -----------------------------------------------

/// Rewrite ID references in one rule's NFTA_RULE_EXPRESSIONS body to names.
fn resolve_exprs(body: &[u8], t: &Table) -> Result<Vec<u8>, i32> {
    let mut out = Buf::new();
    let list = attrs(body);
    if list.count() > MAX_EXPRS { return Err(EINVAL); }
    for (ty, e) in list {
        let _ = ty; // libnftnl numbers list entries 1,2,3...; the kernel ignores the type
        let ea = attrs(e);
        let name = find(&ea, 1).map(cstr).ok_or(EINVAL)?;
        let data = find(&ea, 2);
        let mut ne = Buf::new();
        put_str(&mut ne, 1, name);
        if let Some(d) = data {
            match name {
                b"lookup" => put_buf(&mut ne, 2, resolve_lookup(d, t)?),
                b"immediate" => put_buf(&mut ne, 2, resolve_immediate(d, t)?),
                _ => put(&mut ne, 2 | NLA_F_NESTED, d),
            }
        }
        put_buf(&mut out, 1, ne);
        if out.v.len() > MAX_RULE_BYTES { return Err(EFBIG); }
    }
    out.done()
}

fn resolve_lookup(d: &[u8], t: &Table) -> Result<Buf, i32> {
    let da = attrs(d);
    if find(&da, 3).is_some() { return Err(EOPNOTSUPP); } // DREG: maps and verdict maps are not evaluated
    let mut set_name = find(&da, 1).map(cstr);
    if let Some(id) = find(&da, 4).and_then(be32) {
        let s = t.sets.iter().find(|s| s.id == id && id != 0).ok_or(ENOENT)?;
        set_name = Some(&s.name);
    }
    let sn = set_name.ok_or(EINVAL)?;
    if !t.sets.iter().any(|s| s.name == sn) { return Err(ENOENT); }
    // Ordered by type, as the kernel's dump.
    let mut o = Buf::new();
    put_str(&mut o, 1, sn);
    for (ty, b) in by_type(da)? { if ty != 1 && ty != 4 { put(&mut o, ty, b); } }
    Ok(o)
}

fn resolve_immediate(d: &[u8], t: &Table) -> Result<Buf, i32> {
    let mut o = Buf::new();
    let da = attrs(d);
    let Some(vd) = find(&da, 2).and_then(|data| find(&attrs(data), 2)) else { o.add(d); return Ok(o) };
    let va = attrs(vd);
    let mut chain = find(&va, 2).map(cstr);
    if let Some(id) = find(&va, 3).and_then(be32) {
        let c = t.chains.iter().find(|c| c.id == id && id != 0).ok_or(ENOENT)?;
        chain = Some(&c.name);
    }
    let mut nv = Buf::new();
    for (ty, b) in va { if ty == 1 { put(&mut nv, 1, b); } }
    // Linux nft_verdict_init: jump and goto need a chain, other verdicts ignore one.
    if matches!(find(&va, 1).and_then(be32).map(|c| c as i32), Some(-3 | -4)) {
        let cn = chain.ok_or(EINVAL)?;
        let c = t.chains.iter().find(|c| c.name == cn).ok_or(ENOENT)?;
        if c.hook.is_some() { return Err(EOPNOTSUPP); } // a base chain is not a target
        put_str(&mut nv, 2, cn);
    }
    let mut ndata = Buf::new();
    put_buf(&mut ndata, 2, nv);
    for (ty, b) in da {
        if ty == 2 { o.short |= ndata.short; put(&mut o, 2 | NLA_F_NESTED, &ndata.v); } else { put(&mut o, ty, b); }
    }
    Ok(o)
}

/// The attributes ordered by type, equal ones as they came.
fn by_type(a: Attrs<'_>) -> Result<Vec<(u16, &[u8])>, i32> {
    let mut v = gather(a)?;
    v.sort_unstable_by_key(|x| (x.0, x.1.as_ptr() as usize)); // a stable sort allocates
    Ok(v)
}

// ---- emitters -------------------------------------------------------------

fn fam_res(_f: u8) -> u16 { 0 }

fn table_msg(t: &Table, ty: u16, flags: u16, seq: u32, pid: u32) -> Result<Vec<u8>, i32> {
    let mut b = Buf::new();
    put_str(&mut b, 1, &t.name);
    put_be32(&mut b, 2, t.flags);
    put_be32(&mut b, 3, t.chains.len() as u32);
    put_be64(&mut b, 4, t.handle);
    if let Some(u) = &t.userdata { put(&mut b, 6, u); }
    nlmsg((SUBSYS_NFTABLES << 8) | ty, flags, seq, pid, t.family, fam_res(t.family), b)
}

fn chain_use(t: &Table, c: &Chain) -> u32 {
    c.rules.len() as u32 + t.chains.iter().flat_map(|oc| &oc.rules).filter(|r| r.jumps.contains(&c.name)).count() as u32
}

/// Rules of `t` that jump to each chain.
fn jump_counts(t: &Table) -> BTreeMap<&[u8], u32> {
    let mut m = BTreeMap::new();
    for r in t.chains.iter().flat_map(|c| &c.rules) {
        for (i, j) in r.jumps.iter().enumerate() { if !r.jumps[..i].contains(j) { *m.entry(&j[..]).or_insert(0) += 1; } }
    }
    m
}

fn chain_msg(t: &Table, c: &Chain, uses: u32, ty: u16, flags: u16, seq: u32, pid: u32) -> Result<Vec<u8>, i32> {
    let mut b = Buf::new();
    put_str(&mut b, 1, &t.name);
    put_be64(&mut b, 2, c.handle);
    put_str(&mut b, 3, &c.name);
    if let Some(h) = &c.hook { put(&mut b, 4 | NLA_F_NESTED, h); }
    if let Some(p) = c.policy { put_be32(&mut b, 5, p); }
    put_be32(&mut b, 6, uses);
    if let Some(ty) = &c.ctype { put_str(&mut b, 7, ty); }
    if let Some(f) = c.flags { put_be32(&mut b, 10, f); }
    if let Some(u) = &c.userdata { put(&mut b, 12, u); }
    nlmsg((SUBSYS_NFTABLES << 8) | ty, flags, seq, pid, t.family, fam_res(t.family), b)
}

/// The expressions of a rule that counts, with what it has counted.
fn with_counts(r: &Rule) -> Option<Buf> {
    let mut counts = r.ops.iter().filter_map(|o| match o { Op::Count(c) => Some(c), _ => None });
    let mut next: Option<&Counter> = Some(counts.next()?);
    let mut o = Buf::new();
    for (ty, e) in attrs(&r.exprs) {
        match next {
            Some(c) if find(&attrs(e), 1).map(cstr) == Some(b"counter") => {
                let (mut d, mut ne) = (Buf::new(), Buf::new());
                put_be64(&mut d, 1, c.1.load(Relaxed));
                put_be64(&mut d, 2, c.0.load(Relaxed));
                put_str(&mut ne, 1, b"counter");
                put_buf(&mut ne, 2, d);
                put_buf(&mut o, ty, ne);
                next = counts.next();
            }
            _ => put(&mut o, ty | NLA_F_NESTED, e),
        }
    }
    Some(o)
}

fn rule_msg(t: &Table, c: &Chain, r: &Rule, ty: u16, flags: u16, seq: u32, pid: u32) -> Result<Vec<u8>, i32> {
    let mut b = Buf::new();
    put_str(&mut b, 1, &t.name);
    put_str(&mut b, 2, &c.name);
    put_be64(&mut b, 3, r.handle);
    match with_counts(r) { Some(e) => put_buf(&mut b, 4, e), None => put(&mut b, 4 | NLA_F_NESTED, &r.exprs) }
    if let Some(u) = &r.userdata { put(&mut b, 7, u); }
    nlmsg((SUBSYS_NFTABLES << 8) | ty, flags, seq, pid, t.family, fam_res(t.family), b)
}

fn set_msg(t: &Table, s: &Set, ty: u16, flags: u16, seq: u32, pid: u32) -> Result<Vec<u8>, i32> {
    let mut b = Buf::new();
    put_str(&mut b, 1, &t.name);
    put_str(&mut b, 2, &s.name);
    let (low, high) = s.attrs.split_at(s.attrs.partition_point(|x| x.0 < 15));
    let raw = |b: &mut Buf, l: &[(u16, Vec<u8>)]| for (ty, p) in l { put(b, if matches!(*ty, 9 | 16 | 17) { *ty | NLA_F_NESTED } else { *ty }, p); };
    raw(&mut b, low);
    put_be64(&mut b, 15, s.handle);
    raw(&mut b, high);
    nlmsg((SUBSYS_NFTABLES << 8) | ty, flags, seq, pid, t.family, fam_res(t.family), b)
}

fn setelem_msg(t: &Table, s: &Set, elems: &[&[u8]], flags: u16, seq: u32, pid: u32) -> Result<Vec<u8>, i32> {
    let mut b = Buf::new();
    put_str(&mut b, 1, &t.name);
    put_str(&mut b, 2, &s.name);
    let mut l = Buf::new();
    for e in elems { put(&mut l, 1 | NLA_F_NESTED, e); }
    put_buf(&mut b, 3, l);
    nlmsg((SUBSYS_NFTABLES << 8) | NEWSETELEM, flags, seq, pid, t.family, fam_res(t.family), b)
}

// ---- request processing ---------------------------------------------------

struct Hdr<'a> { ty: u16, flags: u16, seq: u32, family: u8, whole: &'a [u8], body: &'a [u8] }

fn is_mutating(msg: u16) -> bool {
    matches!(msg, NEWTABLE | DELTABLE | NEWCHAIN | DELCHAIN | NEWRULE | DELRULE | NEWSET | DELSET | NEWSETELEM | DELSETELEM)
        || (DESTROY_BASE..=DESTROY_BASE + 4).contains(&msg)
}

/// Handle one send(2) worth of netlink data from netns `ns`; returns reply datagrams. ENOMEM: nothing was changed and
/// there was no room to say so.
pub fn handle(ns: u16, pid: u32, admin: bool, data: &[u8]) -> Result<Vec<Vec<u8>>, i32> {
    crate::vif::claim(ns); // the rules of a dead namespace that had this id go first
    let mut msgs: Vec<Hdr> = Vec::new();
    let mut off = 0usize;
    while off + 16 <= data.len() {
        let len = u32::from_ne_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        if len < 16 || off + len > data.len() { break; }
        let ty = u16::from_ne_bytes([data[off + 4], data[off + 5]]);
        let flags = u16::from_ne_bytes([data[off + 6], data[off + 7]]);
        let seq = u32::from_ne_bytes([data[off + 8], data[off + 9], data[off + 10], data[off + 11]]);
        let family = if len >= 17 { data[off + 16] } else { 0 };
        let body = if len >= 20 { &data[off + 20..off + len] } else { &data[off + 16..off + 16] };
        push(&mut msgs, Hdr { ty, flags, seq, family, whole: &data[off..off + len], body })?;
        off += pad4(len);
    }

    for _ in 0..COMMIT_TRIES {
        let base = state(ns);
        let empty = NfState::default();
        let (replies, next) = run(base.as_deref().unwrap_or(&empty), ns, pid, admin, &msgs)?;
        let replies = pack(replies)?;
        let Some(next) = next else { return Ok(replies) };
        let next = Arc::new(next);
        let mut g = NF.lock();
        let unchanged = match (state_in(&g, ns), &base) { (Some(a), Some(b)) => Arc::ptr_eq(a, b), (None, None) => true, _ => false };
        if !unchanged { drop(g); continue; } // somebody else committed: again, on their state
        let old = match g.binary_search_by_key(&ns, |x| x.0) {
            Ok(i) => Some(core::mem::replace(&mut g[i].1, next)),
            Err(i) => {
                if g.try_reserve(1).is_err() { drop(g); return Err(ENOMEM); }
                g.insert(i, (ns, next));
                None
            }
        };
        refresh_any(&g);
        drop(g);
        drop(base); // our own reference, or it would wait for the network thread
        if let Some(old) = old { retire(old); } // outside the lock
        return Ok(replies);
    }
    msgs.first().map_or(Ok(Vec::new()), |m| pack(alloc::vec![nlerr(m.whole, pid, ERESTART)]))
}

/// Process the messages of one send against `real`: the replies, and the state to
/// commit if a batch changed something.
fn run(real: &NfState, ns: u16, pid: u32, admin: bool, msgs: &[Hdr]) -> Result<(Vec<Vec<u8>>, Option<NfState>), i32> {
    let mut replies: Vec<Vec<u8>> = Vec::new();
    // The batch: its BATCH_BEGIN and the shadow copy it changes.
    let mut batch: Option<(&Hdr, NfState)> = None;
    let (mut dirty, mut ended) = (false, false);
    let mut bytes = 0usize;

    for m in msgs {
        if m.ty == BATCH_BEGIN {
            if batch.is_some() { batch = None; break; } // malformed: nothing is applied
            let a = attrs(m.body);
            if let Some(g) = find(&a, 1).and_then(be32) {
                if g != real.gen { push(&mut replies, nlerr(m.whole, pid, ERESTART))?; break; }
            }
            match real.shadow() {
                Ok(st) => batch = Some((m, st)),
                Err(e) => { push(&mut replies, nlerr(m.whole, pid, e))?; break; }
            }
            continue;
        }
        if m.ty == BATCH_END {
            if batch.is_some() { ended = true; break; } // as Linux: one batch a send
            continue;
        }
        if m.ty >> 8 != SUBSYS_NFTABLES {
            if m.flags & NLM_F_ACK != 0 || m.flags & NLM_F_REQUEST != 0 { push(&mut replies, nlerr(m.whole, pid, EOPNOTSUPP))?; }
            continue;
        }
        if !admin { push(&mut replies, nlerr(m.whole, pid, EPERM))?; batch = None; break; }
        let msg = m.ty & 0xff;
        let res = if is_mutating(msg) {
            match &mut batch {
                Some((_, st)) => { let r = apply(st, msg, m); dirty |= r.is_ok(); r }
                None => { push(&mut replies, nlerr(m.whole, pid, EINVAL))?; continue; } // as Linux: changes come in a batch
            }
        } else {
            query(real, msg, m, pid, bytes > MAX_REPLY).and_then(|r| {
                bytes += r.iter().map(|x| x.len()).sum::<usize>();
                replies.try_reserve(r.len()).map_err(|_| ENOMEM)?;
                replies.extend(r);
                Ok(())
            })
        };
        match res {
            Ok(()) => if m.flags & NLM_F_ACK != 0 { push(&mut replies, nlerr(m.whole, pid, 0))?; },
            Err(e) => {
                if is_mutating(msg) { if let Some((_, st)) = &batch { log_refused(ns, e, st.why); } }
                push(&mut replies, nlerr(m.whole, pid, e))?;
                batch = None; // abort the whole batch
                break;
            }
        }
    }
    let Some((begin, mut st)) = batch else { return Ok((replies, None)) };
    if !dirty { return Ok((replies, None)); }
    match finish(&mut st, ns) {
        // As Linux: a batch without BATCH_END (`nft -c`) is checked and discarded.
        Ok(()) => Ok((replies, ended.then_some(st))),
        // As Linux: a refused commit is reported on the batch's first message.
        Err(e) => {
            log_refused(ns, e, st.why);
            replies.try_reserve(1).map_err(|_| ENOMEM)?;
            replies.insert(0, nlerr(begin.whole, pid, e));
            Ok((replies, None))
        }
    }
}

/// Turn the shadow copy into a state to commit, or refuse it as a whole: unused
/// anonymous sets go, the limits and the jump graph are checked, the names, base
/// chains and DNAT ports are indexed for the datapath, the batch ids end and the
/// generation moves on.
fn finish(st: &mut NfState, ns: u16) -> Result<(), i32> {
    if st.tables.len() > MAX_TABLES { return Err(ENOSPC); }
    let max_bytes = if ns == 0 { MAX_BYTES_INIT } else { MAX_BYTES_NS };
    let (mut chains, mut sets, mut rules, mut elems, mut bytes) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let opt = |o: &Option<Vec<u8>>| o.as_ref().map_or(0, |v| v.len());
    let mut jumps = 0u64;
    st.base.clear();
    st.dnat.clear();
    for (ti, t) in st.tables.iter_mut().enumerate() {
        if t.sets.iter().any(|s| s.anon) {
            let mut used: BTreeSet<&[u8]> = BTreeSet::new(); // (`collect` would build a list first)
            for n in t.chains.iter().flat_map(|c| &c.rules).flat_map(|r| &r.sets) { used.insert(n); }
            t.sets.retain(|s| !s.anon || used.contains(&s.name[..]));
        }
        chains += t.chains.len();
        sets += t.sets.len();
        rules += t.chains.iter().map(|c| c.rules.len()).sum::<usize>();
        elems += t.sets.iter().map(|s| s.elems.list.len()).sum::<usize>();
        if chains > MAX_CHAINS || sets > MAX_SETS || rules > MAX_RULES || elems > MAX_ELEMS { return Err(ENOSPC); }
        bytes += OBJ_COST + t.name.len() + opt(&t.userdata);
        for c in &t.chains {
            bytes += OBJ_COST + c.name.len() + opt(&c.hook) + opt(&c.ctype) + opt(&c.userdata);
            for r in &c.rules {
                bytes += OBJ_COST + r.exprs.len() + nfeval::ops_bytes(&r.ops) + opt(&r.userdata)
                    + r.jumps.iter().chain(&r.sets).map(|n| 32 + n.len()).sum::<usize>();
            }
        }
        for s in &t.sets {
            bytes += OBJ_COST + s.name.len() + s.elems.bytes + s.attrs.iter().map(|(_, a)| 32 + a.len()).sum::<usize>();
        }
        if bytes > max_bytes { return Err(ENOMEM); }
        let mut names = Names::default();
        for (i, c) in t.chains.iter().enumerate() { names.chains.insert(c.name.clone(), i as u32); }
        for (i, s) in t.sets.iter().enumerate() { names.sets.insert(s.name.clone(), i as u32); }
        let g = check_jumps(t, &names)?;
        jumps = jumps.saturating_add(g.expanded);
        if jumps > MAX_EXPANDED_JUMPS { return Err(EMLINK); }
        t.names = Arc::new(names);
        for (ci, c) in t.chains.iter_mut().enumerate() {
            if let Some(h) = &c.hook {
                let ha = attrs(h);
                if let Some(hook) = find(&ha, 1).and_then(be32) {
                    let prio = find(&ha, 2).and_then(be32).unwrap_or(0) as i32;
                    let drops = g.drops[ci] || c.policy == Some(0);
                    let nat = c.ctype.as_deref() == Some(b"nat");
                    if drops && !drop_works(t.family) {
                        st.why = Some("a chain that drops in a family other than inet, ip and ip6");
                        return Err(EOPNOTSUPP);
                    }
                    push(&mut st.base, Base { hook, prio, table: ti as u32, chain: ci as u32, nat, acts: drops || (!nat && g.effects[ci]), dnat: nat && g.dnats[ci] })?;
                }
            }
            for r in &c.rules { rule_dnat_ports(&r.exprs, &mut st.dnat)?; }
            // Only objects of this batch have an id, and those are not shared.
            if c.id != 0 || c.rules.iter().any(|r| r.id != 0) {
                let c = own(c)?;
                c.id = 0;
                for r in &mut c.rules { if let Some(r) = Arc::get_mut(r) { r.id = 0; } }
            }
        }
        for s in &mut t.sets { if s.id != 0 { own(s)?.id = 0; } }
    }
    st.base.sort_unstable_by_key(|b| (b.prio, b.table, b.chain)); // (a stable sort allocates)
    st.gen = st.gen.wrapping_add(1);
    Ok(())
}

/// Is a base chain of `family` evaluated for every packet it is for? Forwarded
/// packets pass prerouting, forward and postrouting in `fwd`, what the stacks
/// receive prerouting and input, what they send output and postrouting, in
/// `nfhook`. A chain of another family (arp, bridge, netdev) that drops is
/// refused instead of loaded without effect; one that only accepts is taken.
fn drop_works(family: u8) -> bool { matches!(family, 1 | 2 | 10) }

/// Say on the console why a ruleset was refused (nft shows the errno only). Errors that
/// tools expect while they look for what is there are not worth a line.
fn log_refused(ns: u16, errno: i32, why: Option<&'static str>) {
    let why = match (why, errno) {
        (Some(w), _) => w,
        (None, ENOENT | EEXIST | EBUSY | EPERM) => return,
        (None, ELOOP) => "a chain that reaches itself",
        (None, EMLINK) => "too many jumps from one chain to the next",
        (None, ENOSPC) => "too many tables, chains, rules, sets or elements",
        (None, ENOMEM) => "too much memory",
        (None, EFBIG) => "a rule that is too long",
        (None, EOPNOTSUPP) => "something that is not supported (maps, ranges over several fields, jumps to base chains, other hooks)",
        _ => "a malformed request",
    };
    crate::console_line(&alloc::format!("nftables: ruleset of network namespace {} refused (errno {}): {}", ns, errno, why));
}

/// What `check_jumps` finds out about the chains of a table.
struct Graph {
    /// Jumps the base chains expand to.
    expanded: u64,
    /// By chain: a drop verdict is in it or in a chain it reaches.
    drops: Vec<bool>,
    /// The same for a counter and for setting the mark of a flow.
    effects: Vec<bool>,
    /// The same for a translation of the destination.
    dnats: Vec<bool>,
}

/// `n` times `x`, or ENOMEM: a program decides how many chains there are.
fn filled<T: Clone>(x: T, n: usize) -> Result<Vec<T>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    v.resize(n, x);
    Ok(v)
}

/// The jump graph of a table: ELOOP when a chain reaches itself, EMLINK when a
/// path from a base chain has more than `MAX_LEVELS` chains. No recursion: chains are taken in topological order.
fn check_jumps(t: &Table, names: &Names) -> Result<Graph, i32> {
    let n = t.chains.len();
    let mut out: Vec<Vec<u32>> = filled(Vec::new(), n)?;
    let mut into = filled(0u32, n)?;
    for (i, c) in t.chains.iter().enumerate() {
        for j in c.rules.iter().flat_map(|r| &r.jumps) {
            let Some(&to) = names.chains.get(j) else { return Err(ENOENT) };
            push(&mut out[i], to)?;
            into[to as usize] += 1;
        }
    }
    let mut order: Vec<usize> = gather((0..n).filter(|&i| into[i] == 0))?;
    let mut level: Vec<u32> = gather(t.chains.iter().map(|c| c.hook.is_some() as u32))?;
    let mut at = 0;
    let mut deepest = 0;
    while at < order.len() {
        let i = order[at];
        at += 1;
        deepest = deepest.max(level[i]);
        for &to in &out[i] {
            let to = to as usize;
            if level[i] > 0 { level[to] = level[to].max(level[i] + 1); }
            into[to] -= 1;
            if into[to] == 0 { push(&mut order, to)?; }
        }
    }
    if order.len() < n { return Err(ELOOP); }
    if deepest > MAX_LEVELS { return Err(EMLINK); }
    let mut expanded = filled(0u64, n)?;
    let mut total = 0u64;
    let mut drops = gather(t.chains.iter().map(|c| c.rules.iter().any(|r| r.drops)))?;
    let mut effects = gather(t.chains.iter().map(|c| c.rules.iter().any(|r| nfeval::has_effect(&r.ops))))?;
    let mut dnats = gather(t.chains.iter().map(|c| c.rules.iter().any(|r| r.ops.iter().any(|o| matches!(o, Op::Dnat { .. })))))?;
    for &i in order.iter().rev() {
        if out[i].iter().any(|&to| drops[to as usize]) { drops[i] = true; }
        if out[i].iter().any(|&to| effects[to as usize]) { effects[i] = true; }
        if out[i].iter().any(|&to| dnats[to as usize]) { dnats[i] = true; }
        expanded[i] = out[i].iter().fold(0u64, |s, &to| s.saturating_add(expanded[to as usize]).saturating_add(1));
        if t.chains[i].hook.is_some() { total = total.saturating_add(expanded[i]); }
    }
    Ok(Graph { expanded: total, drops, effects, dnats })
}


fn dump_done(h: &Hdr, pid: u32) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(&20u32.to_ne_bytes());
    m.extend_from_slice(&NLMSG_DONE.to_ne_bytes());
    m.extend_from_slice(&NLM_F_MULTI.to_ne_bytes());
    m.extend_from_slice(&h.seq.to_ne_bytes());
    m.extend_from_slice(&pid.to_ne_bytes());
    m.extend_from_slice(&0u32.to_ne_bytes());
    m
}

/// `full`: the replies of this send reached `MAX_REPLY`.
fn query(st: &NfState, msg: u16, h: &Hdr, pid: u32, full: bool) -> Result<Vec<Vec<u8>>, i32> {
    let dump = h.flags & NLM_F_DUMP == NLM_F_DUMP;
    if full { return Err(EBUSY); }
    let a = attrs(h.body);
    let fam_ok = |f: u8| h.family == 0 || h.family == f;
    let mut out = Vec::new();
    let mf = if dump { NLM_F_MULTI } else { 0 };
    let a_table = find(&a, 1).map(cstr);
    match msg {
        GETGEN => {
            let mut b = Buf::new();
            put_be32(&mut b, 1, st.gen);
            put_be32(&mut b, 2, pid);
            put_str(&mut b, 3, b"nft");
            push(&mut out, nlmsg((SUBSYS_NFTABLES << 8) | NEWGEN, 0, h.seq, pid, h.family, 0, b)?)?;
            return Ok(out);
        }
        GETOBJ | GETFLOWTABLE => {
            if dump { push(&mut out, dump_done(h, pid))?; return Ok(out); }
            return Err(ENOENT);
        }
        GETTABLE => {
            for t in &st.tables {
                if !fam_ok(t.family) { continue; }
                if !dump && Some(&t.name[..]) != a_table { continue; }
                push(&mut out, table_msg(t, NEWTABLE, mf, h.seq, pid)?)?;
            }
        }
        GETCHAIN => {
            let a_chain = find(&a, 3).map(cstr);
            for t in &st.tables {
                if !fam_ok(t.family) { continue; }
                if let Some(n) = a_table { if t.name != n { continue; } }
                let uses = if dump { jump_counts(t) } else { BTreeMap::new() };
                for c in &t.chains {
                    if !dump && Some(&c.name[..]) != a_chain { continue; }
                    let n = if dump { c.rules.len() as u32 + uses.get(&c.name[..]).copied().unwrap_or(0) } else { chain_use(t, c) };
                    push(&mut out, chain_msg(t, c, n, NEWCHAIN, mf, h.seq, pid)?)?;
                }
            }
        }
        GETRULE => {
            let a_chain = find(&a, 2).map(cstr);
            let a_handle = find(&a, 3).and_then(be64);
            for t in &st.tables {
                if !fam_ok(t.family) { continue; }
                if let Some(n) = a_table { if t.name != n { continue; } }
                for c in &t.chains {
                    if let Some(n) = a_chain { if c.name != n { continue; } }
                    for r in &c.rules {
                        if !dump && Some(r.handle) != a_handle { continue; }
                        push(&mut out, rule_msg(t, c, r, NEWRULE, mf, h.seq, pid)?)?;
                    }
                }
            }
        }
        GETSET => {
            let a_set = find(&a, 2).map(cstr);
            for t in &st.tables {
                if !fam_ok(t.family) { continue; }
                if let Some(n) = a_table { if t.name != n { continue; } }
                for s in &t.sets {
                    if !dump && Some(&s.name[..]) != a_set { continue; }
                    push(&mut out, set_msg(t, s, NEWSET, mf, h.seq, pid)?)?;
                }
            }
        }
        GETSETELEM => {
            let a_set = find(&a, 2).map(cstr);
            for t in &st.tables {
                if !fam_ok(t.family) { continue; }
                if let Some(n) = a_table { if t.name != n { continue; } }
                for s in &t.sets {
                    if Some(&s.name[..]) != a_set { continue; }
                    // all elements of the set in datagram-sized messages
                    let mut chunk: Vec<&[u8]> = Vec::new();
                    let mut sz = 0usize;
                    for e in s.elems.list.values() {
                        if sz + e.len() + 8 > 1800 && !chunk.is_empty() {
                            push(&mut out, setelem_msg(t, s, &chunk, mf, h.seq, pid)?)?;
                            chunk.clear(); sz = 0;
                        }
                        sz += e.len() + 8;
                        chunk.push(e);
                    }
                    if !chunk.is_empty() || dump { push(&mut out, setelem_msg(t, s, &chunk, mf, h.seq, pid)?)?; }
                }
            }
            if !dump && out.is_empty() { return Err(ENOENT); }
        }
        _ => return Err(EOPNOTSUPP),
    }
    if dump { push(&mut out, dump_done(h, pid))?; } else if out.is_empty() { return Err(ENOENT); }
    Ok(out)
}

fn apply(st: &mut NfState, msg: u16, h: &Hdr) -> Result<(), i32> {
    let destroy = (DESTROY_BASE..=DESTROY_BASE + 4).contains(&msg);
    let msg = if destroy { [DELTABLE, DELCHAIN, DELRULE, DELSET, DELSETELEM][(msg - DESTROY_BASE) as usize] } else { msg };
    let r = apply_inner(st, msg, h);
    if destroy && r == Err(ENOENT) { return Ok(()); }
    r
}

fn apply_inner(st: &mut NfState, msg: u16, h: &Hdr) -> Result<(), i32> {
    let a = attrs(h.body);
    let fam = h.family;
    let tname = find(&a, 1).map(cstr);
    match msg {
        NEWTABLE => {
            let n = tname.ok_or(EINVAL)?;
            if let Some(t) = find_table(st, fam, n) {
                if h.flags & NLM_F_EXCL != 0 { return Err(EEXIST); }
                if let Some(f) = find(&a, 2).and_then(be32) { t.flags = f; }
                return Ok(());
            }
            st.next_table += 1;
            let handle = st.next_table;
            push(&mut st.tables, Table {
                family: fam, name: new_name(n)?, handle, flags: find(&a, 2).and_then(be32).unwrap_or(0),
                userdata: keep_opt(find(&a, 6))?, next_h: 0, chains: Vec::new(), sets: Vec::new(),
                names: Arc::default(),
            })
        }
        DELTABLE => {
            let hd = find(&a, 4).and_then(be64);
            if tname.is_none() && hd.is_none() {
                // flush ruleset: every table of this family (all when UNSPEC)
                st.tables.retain(|t| fam != 0 && t.family != fam);
                return Ok(());
            }
            let pos = st.tables.iter().position(|t| (fam == 0 || t.family == fam)
                && (hd.map_or(true, |x| x == t.handle)) && (tname.map_or(true, |n| n == &t.name[..])));
            match pos { Some(p) => { st.tables.remove(p); Ok(()) } None => Err(ENOENT) }
        }
        NEWCHAIN => {
            let t = find_table(st, fam, tname.ok_or(EINVAL)?).ok_or(ENOENT)?;
            let name = find(&a, 3).map(cstr);
            let hd = find(&a, 2).and_then(be64);
            let id = find(&a, 11).and_then(be32).unwrap_or(0);
            let existing = t.chains.iter().position(|c| name.map_or(false, |n| c.name == n) || hd.map_or(false, |x| x == c.handle));
            if let Some(i) = existing {
                if h.flags & NLM_F_EXCL != 0 { return Err(EEXIST); }
                let c = own(&mut t.chains[i])?;
                if c.hook.is_some() { if let Some(p) = find(&a, 5).and_then(be32) { c.policy = Some(policy(p)?); } }
                if id != 0 { c.id = id; }
                return Ok(());
            }
            let name = new_name(name.ok_or(EINVAL)?)?;
            let hook = keep_opt(find(&a, 4))?;
            let ctype = keep_opt(find(&a, 7).map(cstr))?;
            if hook.is_some() && ctype.is_none() { return Err(EINVAL); }
            if let Some(h) = &hook {
                // Linux: a hook the chain type does not have.
                if find(&attrs(h), 1).and_then(be32).ok_or(ENOENT)? > H_POST { return Err(EOPNOTSUPP); }
            }
            let policy = if hook.is_some() { Some(policy(find(&a, 5).and_then(be32).unwrap_or(1))?) } else { None };
            t.next_h += 1;
            push(&mut t.chains, Arc::new(Chain {
                name, handle: t.next_h, id, hook, ctype, policy,
                flags: find(&a, 10).and_then(be32), userdata: keep_opt(find(&a, 12))?, rules: Vec::new(),
            }))
        }
        DELCHAIN => {
            let t = find_table(st, fam, tname.ok_or(EINVAL)?).ok_or(ENOENT)?;
            let hd = find(&a, 2).and_then(be64);
            let name = find(&a, 3).map(cstr);
            let id = find(&a, 11).and_then(be32).unwrap_or(0);
            let i = t.chains.iter().position(|c| name.map_or(false, |n| c.name == n)
                || hd.map_or(false, |x| x == c.handle) || (id != 0 && c.id == id)).ok_or(ENOENT)?;
            // Like nf_tables_delchain: the chain's own rules go with it (nft_delrule_by_chain);
            // only jumps from other chains keep it busy.
            let cn = &t.chains[i].name;
            let jumped = t.chains.iter().enumerate().any(|(j, oc)| j != i && oc.rules.iter().any(|r| r.jumps.contains(cn)));
            if jumped { return Err(EBUSY); }
            t.chains.remove(i);
            Ok(())
        }
        NEWRULE => {
            let t = find_table(st, fam, tname.ok_or(EINVAL)?).ok_or(ENOENT)?;
            let ci = if let Some(cid) = find(&a, 11).and_then(be32) {
                t.chains.iter().position(|c| c.id == cid && cid != 0)
            } else {
                let n = find(&a, 2).map(cstr).ok_or(EINVAL)?;
                t.chains.iter().position(|c| c.name == n)
            }.ok_or(ENOENT)?;
            let exprs = resolve_exprs(find(&a, 4).unwrap_or(&[]), t)?;
            let ops = match nfeval::compile(&exprs) { Ok(o) => o, Err((e, why)) => { st.why = Some(why); return Err(e); } };
            let (jumps, sets, drops) = refs(&exprs)?;
            let rid = find(&a, 9).and_then(be32).unwrap_or(0);
            let userdata = keep_opt(find(&a, 7))?;
            let mut pos = find(&a, 6).and_then(be64);
            if let Some(pid) = find(&a, 10).and_then(be32) {
                pos = t.chains[ci].rules.iter().find(|r| r.id == pid && pid != 0).map(|r| r.handle);
                if pos.is_none() { return Err(ENOENT); }
            }
            let hd_given = find(&a, 3).and_then(be64);
            // replace an existing rule by handle
            if h.flags & NLM_F_REPLACE != 0 {
                let hd = hd_given.ok_or(EINVAL)?;
                let c = own(&mut t.chains[ci])?;
                let i = c.rules.iter().position(|r| r.handle == hd).ok_or(ENOENT)?;
                c.rules[i] = Arc::new(Rule { handle: hd, id: rid, exprs, userdata, jumps, sets, ops, drops });
                return Ok(());
            }
            t.next_h += 1;
            let nr = Arc::new(Rule { handle: t.next_h, id: rid, exprs, userdata, jumps, sets, ops, drops });
            let c = own(&mut t.chains[ci])?;
            let at = match pos {
                Some(p) => {
                    let i = c.rules.iter().position(|r| r.handle == p).ok_or(ENOENT)?;
                    if h.flags & NLM_F_APPEND != 0 { i + 1 } else { i }
                }
                None => if h.flags & NLM_F_APPEND != 0 { c.rules.len() } else { 0 },
            };
            c.rules.try_reserve(1).map_err(|_| ENOMEM)?;
            c.rules.insert(at, nr);
            Ok(())
        }
        DELRULE => {
            let t = find_table(st, fam, tname.ok_or(EINVAL)?).ok_or(ENOENT)?;
            let cname = find(&a, 2).map(cstr);
            let hd = find(&a, 3).and_then(be64);
            let rid = find(&a, 9).and_then(be32).unwrap_or(0);
            if hd.is_none() && rid == 0 {
                // flush one chain, or every chain of the table
                let mut hit = cname.is_none();
                for c in &mut t.chains {
                    if cname.map_or(true, |n| c.name == n) { if !c.rules.is_empty() { own(c)?.rules.clear(); } hit = true; }
                }
                return if hit { Ok(()) } else { Err(ENOENT) };
            }
            for c in &mut t.chains {
                if cname.map_or(false, |n| c.name != n) { continue; }
                if let Some(i) = c.rules.iter().position(|r| hd.map_or(false, |x| x == r.handle) || (rid != 0 && r.id == rid)) {
                    own(c)?.rules.remove(i);
                    return Ok(());
                }
            }
            Err(ENOENT)
        }
        NEWSET => {
            let t = find_table(st, fam, tname.ok_or(EINVAL)?).ok_or(ENOENT)?;
            let name = find(&a, 2).map(cstr);
            let id = find(&a, 10).and_then(be32).unwrap_or(0);
            if find(&a, 5).is_none() { return Err(EINVAL); } // KEY_LEN
            if let Some(n) = name {
                if let Some(s) = t.sets.iter_mut().find(|s| s.name == n) {
                    if h.flags & NLM_F_EXCL != 0 { return Err(EEXIST); }
                    if id != 0 { own(s)?.id = id; }
                    return Ok(());
                }
            }
            let mut nm = new_name(name.ok_or(EINVAL)?)?;
            if let Some(p) = nm.windows(2).position(|w| w == b"%d") {
                // The lowest number no set of this name pattern has.
                let (head, tail) = (&nm[..p], &nm[p + 2..]);
                let mut used: BTreeSet<&[u8]> = BTreeSet::new();
                for n in t.sets.iter().filter_map(|s| s.name.strip_prefix(head)?.strip_suffix(tail)) { used.insert(n); }
                let k = (0..=t.sets.len()).map(|k| alloc::format!("{}", k)).find(|k| !used.contains(k.as_bytes())).ok_or(ENOSPC)?;
                nm = [head, k.as_bytes(), tail].concat();
            }
            t.next_h += 1;
            let mut at: Vec<(u16, Vec<u8>)> = Vec::new();
            for (ty, p) in by_type(a)? { if !matches!(ty, 1 | 2 | 10 | 15) { push(&mut at, (ty, keep(p)?))?; } }
            let sf = find(&a, 3).and_then(be32).unwrap_or(0);
            push(&mut t.sets, Arc::new(Set { name: nm, handle: t.next_h, id, attrs: at, anon: sf & 1 != 0, interval: sf & 4 != 0, elems: Elems::default() }))
        }
        DELSET => {
            let t = find_table(st, fam, tname.ok_or(EINVAL)?).ok_or(ENOENT)?;
            let name = find(&a, 2).map(cstr);
            let hd = find(&a, 15).and_then(be64);
            let id = find(&a, 10).and_then(be32).unwrap_or(0);
            let i = t.sets.iter().position(|s| name.map_or(false, |n| s.name == n)
                || hd.map_or(false, |x| x == s.handle) || (id != 0 && s.id == id)).ok_or(ENOENT)?;
            if set_in_use(t, &t.sets[i].name) { return Err(EBUSY); }
            t.sets.remove(i);
            Ok(())
        }
        NEWSETELEM | DELSETELEM => {
            let t = find_table(st, fam, tname.ok_or(EINVAL)?).ok_or(ENOENT)?;
            let sid = find(&a, 4).and_then(be32).unwrap_or(0);
            let sname = find(&a, 2).map(cstr);
            let si = t.sets.iter().position(|s| sname.map_or(false, |n| s.name == n) || (sid != 0 && s.id == sid)).ok_or(ENOENT)?;
            let list = find(&a, 3);
            let elems = attrs(list.unwrap_or(&[])).map(|x| x.1);
            let s = own(&mut t.sets[si])?;
            if msg == NEWSETELEM {
                for e in elems {
                    if e.len() > MAX_ATTR { return Err(EINVAL); }
                    // KEY_END: ranges over several fields are not evaluated.
                    if find(&attrs(e), 10).is_some() { return Err(EOPNOTSUPP); }
                    if !s.elems.insert(e)? && h.flags & NLM_F_EXCL != 0 { return Err(EEXIST); }
                }
            } else if list.is_none() {
                s.elems = Elems::default();
            } else {
                for e in elems { if !s.elems.remove(e)? { return Err(ENOENT); } }
            }
            Ok(())
        }
        _ => Err(EOPNOTSUPP),
    }
}

/// A base chain's policy: drop (0) or accept (1), nothing else.
fn policy(p: u32) -> Result<u32, i32> { if p <= 1 { Ok(p) } else { Err(EINVAL) } }

/// Identity of a set element for add/delete: KEY (1) + FLAGS (3: interval end) attributes.
fn elem_key(e: &[u8]) -> Result<Vec<u8>, i32> {
    let a = attrs(e);
    let mut o = Buf::new();
    if let Some(k) = find(&a, 1) { o.add(k); }
    if let Some(f) = find(&a, 3) { o.add(&[0xfe]); o.add(f); }
    o.done()
}

fn set_in_use(t: &Table, name: &[u8]) -> bool {
    t.chains.iter().flat_map(|c| &c.rules).any(|r| r.sets.iter().any(|n| n == name))
}

#[allow(dead_code)]
const _: u16 = NLM_F_CREATE;

// ---- evaluation ------------------------------------------------------------

/// Run every base chain of `ns` at `hook` in priority order. (accepted, nat action).
/// A packet that uses up `EVAL_BUDGET` is dropped.
pub fn eval(ns: u16, hook: u32, m: &mut Pkt) -> (bool, Nat) {
    match state(ns) { Some(st) => { let r = eval_in(&st, hook, m, nfeval::EVAL_BUDGET); (r.0, r.1) } None => (true, Nat::None) }
}

/// A packet to be forwarded, before anything is translated: through prerouting,
/// forward and postrouting in this order, out of `oif`. None: it is dropped,
/// else what postrouting asks for. A translation of the destination has to be
/// asked for by the caller (`eval` on prerouting, then [`routed`]): one that comes
/// up here is for a destination that is not translated, and drops the packet.
pub fn forward(ns: u16, m: &mut Pkt, oif: Ifc) -> Option<Nat> {
    match eval(ns, H_PRE, m) { (true, Nat::None) => routed(ns, m, oif), _ => None }
}

/// Prerouting for the first packet to an address of this host, if it translates
/// the destination: whether it accepts, and the translation, which is in `m` then.
/// None leaves the packet to the stack, where `nfhook` takes it through
/// prerouting: here it was only looked at.
pub fn publish(ns: u16, m: &mut Pkt) -> Option<(bool, Nat)> {
    let st = state(ns)?;
    let mut look = Pkt { again: true, ..*m };
    if eval_in(&st, H_PRE, &mut look, nfeval::EVAL_BUDGET).1 == Nat::None { return None; }
    let (ok, nat, _) = eval_in(&st, H_PRE, m, nfeval::EVAL_BUDGET);
    Some((ok, nat))
}

/// The rest of the way for a packet that has passed prerouting: forward, with
/// the TTL already lower as on Linux, and postrouting.
pub fn routed(ns: u16, m: &mut Pkt, oif: Ifc) -> Option<Nat> {
    m.oif = oif;
    m.aged = 1;
    let Some(st) = state(ns) else { return Some(Nat::None) };
    if !eval_in(&st, H_FWD, m, nfeval::EVAL_BUDGET).0 { return None; }
    match eval_in(&st, H_POST, m, nfeval::EVAL_BUDGET) { (true, nat, _) => Some(nat), _ => None }
}

/// A packet of a known flow on its way: prerouting sees it as it came, the
/// others with the destination `to` that the flow gives it (None: its own).
/// False: dropped. `ct mark` is in `m` afterwards, to be kept.
pub fn follow(ns: u16, m: &mut Pkt, to: Option<Nat>, oif: Ifc) -> bool {
    m.tracked = true;
    if !eval(ns, H_PRE, m).0 { return false; }
    if let Some(n) = to { redirect(m, n); }
    routed(ns, m, oif).is_some()
}

/// Give the packet the destination of `n`; port 0 keeps its own.
fn redirect(m: &mut Pkt, n: Nat) {
    let p = match n {
        Nat::Dnat(a, p) => { m.dst = a; p }
        Nat::Dnat6(a, p) => { if let Some(v) = &mut m.v6 { v.1 = a; } p }
        _ => return,
    };
    if p != 0 { m.dport = p; }
    m.local = false; // a container's address
}

/// All base chains of the hook. A destination translation is in `m` afterwards.
/// `budget`: what it may cost; the last value is what is left of it.
pub(crate) fn eval_in(st: &NfState, hook: u32, m: &mut Pkt, budget: u32) -> (bool, Nat, u32) {
    let fam = if m.v6.is_some() { 10 } else { 2 };
    let mut nat = Nat::None;
    let mut left = budget;
    for b in st.base.iter().filter(|b| b.hook == hook) {
        if b.nat && (m.tracked || nat != Nat::None) { continue; }
        let t = &st.tables[b.table as usize];
        if t.family != 1 && t.family != fam { continue; }
        let c = &t.chains[b.chain as usize];
        let mut cx = Cx { t, m: &mut *m, nat, depth: 0, left };
        let f = nfeval::run_rules(&mut cx, c);
        if cx.nat != nat { nat = cx.nat; left = cx.left; redirect(m, nat); } else { left = cx.left; }
        if f == Flow::Drop || (f == Flow::Fall && c.policy == Some(0)) { return (false, nat, left); }
    }
    (true, nat, left)
}

/// Destination ports that some DNAT rule matches (any protocol): the SNAT allocator must not hand them out.
/// Holds the state: they are asked for under a lock, where a copy may find no memory.
pub fn dnat_ports(ns: u16) -> DnatPorts { DnatPorts(if any_tables() { state(ns) } else { None }) }
pub struct DnatPorts(Option<Arc<NfState>>);
impl DnatPorts {
    /// For [`DnatPorts::ask`]. Declare it before the guard of a lock: when the rules are replaced meanwhile, this is what holds
    /// the old ones last, and they are freed where it goes out of scope.
    pub const NONE: DnatPorts = DnatPorts(None);
    /// `dnat_ports`, kept until `self` goes.
    pub fn ask(&mut self, ns: u16) -> &[(u16, u16)] { *self = dnat_ports(ns); self }
}
impl Deref for DnatPorts {
    type Target = [(u16, u16)];
    fn deref(&self) -> &[(u16, u16)] { self.0.as_ref().map_or(&[], |s| &s.dnat) }
}

/// Add the ports one rule contributes to `dnat_ports`.
fn rule_dnat_ports(exprs: &[u8], out: &mut Vec<(u16, u16)>) -> Result<(), i32> {
    let dval = |d| find(&attrs(d), 1);
    let ex = attrs(exprs).map(|(_, e)| attrs(e));
    if !ex.clone().any(|ea| find(&ea, 1).map(cstr) == Some(b"nat")) { return Ok(()); }
    for ea in ex {
        let nm = find(&ea, 1).map(cstr).unwrap_or(b"");
        let Some(d) = find(&ea, 2).map(attrs) else { continue };
        let two = |v: &[u8]| if v.len() == 2 { Some(u16::from_be_bytes([v[0], v[1]])) } else { None };
        if nm == b"cmp" {
            if let Some(p) = find(&d, 3).and_then(dval).and_then(two) { push(out, (p, p))?; }
        } else if nm == b"range" {
            if let (Some(a), Some(b)) = (find(&d, 3).and_then(dval).and_then(two), find(&d, 4).and_then(dval).and_then(two)) { push(out, (a, b))?; }
        }
    }
    Ok(())
}
