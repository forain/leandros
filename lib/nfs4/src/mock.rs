//! A small NFS 4.2 server in memory, for host tests: no threads of its own, each request is handled while the client sends it.
//!
//! It keeps what matters for a client: sessions with a reply cache, open state, a grace period, unstable data that a restart loses,
//! and faults on demand. It checks the client as well: a request that breaks the protocol panics the test.
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::attr::{at, has, Mask};
use crate::env::{Conn, Env, Event};
use crate::proto::*;
use crate::xdr::{Dec, Enc};

/// Applied once, to the next request that contains the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The connection ends before the request is handled.
    DropBefore,
    /// The request is handled, the reply is lost with the connection.
    DropAfter,
    /// The request is handled, the reply never comes.
    Silent,
    /// The operation fails with this status.
    Status(u32),
    /// One bit of the reply is flipped (position modulo its length).
    Flip(usize),
    /// The reply ends after this many bytes (the record mark is right).
    Cut(usize),
}

#[derive(Clone, Default)]
pub struct Inode {
    pub ftype: u32, pub mode: u32, pub uid: u32, pub gid: u32, pub nlink: u32, pub change: u64, pub mtime: i64, pub atime: i64,
    pub data: Vec<u8>, stable: Vec<u8>, pub entries: BTreeMap<Vec<u8>, u64>, pub xattrs: BTreeMap<Vec<u8>, Vec<u8>>, dev: (u32, u32),
}
struct Slot { seq: u32, reply: Vec<u8>, cached: bool }
struct Sess { client: u64, slots: Vec<Slot> }
struct Clnt { owner: Vec<u8>, confirmed: bool, cs_seq: u32, reclaimed: bool }
struct OpenS { ino: u64, access: u32, client: u64, revoked: bool, seqid: u32, owner: Vec<u8> }
/// The state of a lock owner at one open file.
struct LockS { open: [u8; 12], client: u64, owner: Vec<u8>, revoked: bool, seqid: u32 }
/// One lock: file, client (0: somebody else, see `Server::foreign_lock`), owner, range, exclusive.
#[derive(Clone, Debug, PartialEq)]
pub struct Held { pub ino: u64, pub client: u64, pub owner: Vec<u8>, pub start: u64, pub end: u64, pub exclusive: bool }

pub struct Srv {
    pub files: BTreeMap<u64, Inode>, next: u64,
    sessions: BTreeMap<[u8; 16], Sess>, clients: BTreeMap<u64, Clnt>, opens: BTreeMap<[u8; 12], OpenS>, known: BTreeSet<Vec<u8>>, lock_states: BTreeMap<[u8; 12], LockS>, pub locks: Vec<Held>,
    boot: u64, pub grace: bool, ids: u64,
    pub faults: VecDeque<(u32, Fault)>,
    /// How often each operation was carried out (replays do not count).
    pub done: BTreeMap<u32, u64>,
    pub slots: u32, pub delegate: bool, pub delegs: u64, pub unstable_only: bool, pub short_io: Option<usize>, pub refuse: bool, pub hangup: bool, /** answers nothing, does nothing */ pub mute: bool, /** ms before every answer */ pub slow: u64,
    pub max_io: u32, pub no_grace: bool, pub fileids: BTreeMap<u64, u64>,
    /// READDIR: the cookies given out, by directory and name.
    cookies: BTreeMap<(u64, Vec<u8>), u64>,
}
pub struct Server { m: Mutex<Srv>, conns: Mutex<Vec<Arc<MockConn>>> }

struct Pipe { q: Mutex<(VecDeque<u8>, bool)>, cv: Condvar }
struct MockConn { srv: Arc<Server>, inb: Mutex<Vec<u8>>, out: Pipe }

pub const ROOT_INO: u64 = 2;
const FHGEN: u32 = 0x1234_5678;

impl Server {
    pub fn new() -> Arc<Server> {
        let mut files = BTreeMap::new();
        files.insert(ROOT_INO, Inode { ftype: ft::DIR, mode: 0o755, nlink: 2, change: 1, ..Inode::default() });
        Arc::new(Server { m: Mutex::new(Srv { files, next: 100, sessions: BTreeMap::new(), clients: BTreeMap::new(), opens: BTreeMap::new(), known: BTreeSet::new(), lock_states: BTreeMap::new(), locks: Vec::new(),
            boot: 1, grace: false, ids: 1, faults: VecDeque::new(), done: BTreeMap::new(), slots: 16, delegate: false, delegs: 0, unstable_only: false,
            short_io: None, refuse: false, hangup: false, mute: false, slow: 0, max_io: 65536, no_grace: false, fileids: BTreeMap::new(), cookies: BTreeMap::new() }), conns: Mutex::new(Vec::new()) })
    }
    pub fn lock(&self) -> MutexGuard<'_, Srv> { self.m.lock().unwrap_or_else(|e| e.into_inner()) }
    pub fn env(self: &Arc<Server>) -> Arc<HostEnv> { Arc::new(HostEnv { srv: self.clone(), t0: Instant::now(), m: Mutex::new(()), cv: Condvar::new(), logs: Mutex::new(Vec::new()) }) }
    pub fn fault(&self, op: u32, f: Fault) { self.lock().faults.push_back((op, f)); }
    pub fn count(&self, op: u32) -> u64 { *self.lock().done.get(&op).unwrap_or(&0) }
    pub fn drop_connections(&self) { for c in self.conns.lock().unwrap().drain(..) { c.shutdown(); } }
    /// Crash and start again: all state and everything unstable is gone, reclaims are allowed.
    pub fn restart(&self) {
        {
            let mut s = self.lock();
            s.boot += 1;
            s.sessions.clear();
            s.known = s.clients.values().map(|c| c.owner.clone()).collect();
            s.clients.clear();
            s.opens.clear();
            s.lock_states.clear();
            s.locks.clear();
            s.grace = !s.no_grace;
            for f in s.files.values_mut() { f.data = f.stable.clone(); }
        }
        self.drop_connections();
    }
    /// The lease of every client ran out: opens are revoked, sessions stay.
    pub fn revoke_opens(&self) {
        let mut s = self.lock();
        for o in s.opens.values_mut() { o.revoked = true; }
        for l in s.lock_states.values_mut() { l.revoked = true; }
        s.locks.retain(|l| l.client == 0);
    }
    /// Only the locks are taken away.
    pub fn revoke_locks(&self) { let mut s = self.lock(); for l in s.lock_states.values_mut() { l.revoked = true; } s.locks.retain(|l| l.client == 0); }
    /// Another client locks `[start, end)`.
    pub fn foreign_lock(&self, ino: u64, start: u64, end: u64, exclusive: bool) { self.lock().locks.push(Held { ino, client: 0, owner: b"other".to_vec(), start, end, exclusive }); }
    pub fn foreign_unlock(&self) { self.lock().locks.retain(|l| l.client != 0); }
    /// What our clients have locked in a file: (start, end, exclusive), sorted.
    pub fn locked(&self, ino: u64) -> Vec<(u64, u64, bool)> {
        let mut v: Vec<_> = self.lock().locks.iter().filter(|l| l.ino == ino && l.client != 0).map(|l| (l.start, l.end, l.exclusive)).collect();
        v.sort();
        v
    }
    pub fn forget_sessions(&self) { self.lock().sessions.clear(); }
    pub fn live_opens(&self) -> usize { self.lock().opens.len() }
    pub fn live_clients(&self) -> usize { self.lock().clients.len() }
    /// Make an object behind the client's back.
    pub fn put(&self, dir: u64, name: &[u8], ftype: u32, mode: u32, data: &[u8]) -> u64 { self.lock().add(dir, name, Inode { ftype, mode, nlink: 1, data: data.to_vec(), stable: data.to_vec(), ..Inode::default() }) }
    pub fn write_file(&self, ino: u64, data: &[u8]) { let mut s = self.lock(); let f = s.files.get_mut(&ino).unwrap(); f.data = data.to_vec(); f.stable = data.to_vec(); f.change += 1; f.mtime += 1; }
    pub fn stable(&self, ino: u64) -> Vec<u8> { self.lock().files[&ino].stable.clone() }
    pub fn find(&self, dir: u64, name: &[u8]) -> Option<u64> { self.lock().files[&dir].entries.get(name).copied() }
}

fn fh_of(ino: u64) -> Vec<u8> { let mut v = ino.to_be_bytes().to_vec(); v.extend_from_slice(&FHGEN.to_be_bytes()); v }

struct Cx { uid: u32, gids: Vec<u32>, cur: Option<u64>, saved: Option<u64>, client: u64, sid: Option<Stateid> }
type R = Result<(), u32>;

fn lock_range(off: u64, len: u64) -> Result<(u64, u64), u32> {
    if len == 0 { return Err(st::INVAL); }
    if len == u64::MAX { return Ok((off, len)); }
    off.checked_add(len).map(|e| (off, e)).ok_or(st::INVAL)
}
fn denied(e: &mut Enc, l: &Held) {
    e.u64(l.start);
    e.u64(if l.end == u64::MAX { l.end } else { l.end - l.start });
    e.u32(if l.exclusive { WRITE_LT } else { READ_LT });
    e.u64(l.client);
    e.opaque(&l.owner);
}

impl Srv {
    fn add(&mut self, dir: u64, name: &[u8], mut n: Inode) -> u64 {
        let ino = self.next;
        self.next += 1;
        n.change = 1;
        if n.ftype == ft::DIR { n.nlink = 2; }
        self.files.insert(ino, n);
        let d = self.files.get_mut(&dir).unwrap();
        d.entries.insert(name.to_vec(), ino);
        d.change += 1;
        ino
    }
    fn may(&self, cx: &Cx, ino: u64, want: u32) -> bool {
        let f = &self.files[&ino];
        if cx.uid == 0 { return want & 1 == 0 || f.ftype == ft::DIR || f.mode & 0o111 != 0; }
        let bits = if cx.uid == f.uid { f.mode >> 6 } else if cx.gids.contains(&f.gid) { f.mode >> 3 } else { f.mode };
        bits & want == want
    }
    fn attrs(&self, ino: u64, want: &Mask, e: &mut Enc) {
        let f = &self.files[&ino];
        let mut m = *want;
        for i in 0..3 { m[i] &= !0u32; }
        m[1] &= !(1 << (at::TIME_CREATE - 32));
        e.bitmap(&m);
        let pos = e.len();
        e.u32(0);
        for bit in 0..96 {
            if !has(&m, bit) { continue; }
            match bit {
                at::TYPE => e.u32(f.ftype),
                at::CHANGE => e.u64(f.change),
                at::SIZE => e.u64(f.data.len() as u64),
                at::FSID => { e.u64(7); e.u64(0); }
                at::LEASE_TIME => e.u32(90),
                at::RDATTR_ERROR => e.u32(0),
                at::FILEHANDLE => e.opaque(&fh_of(ino)),
                at::FILEID | at::MOUNTED_ON_FILEID => e.u64(*self.fileids.get(&ino).unwrap_or(&ino)),
                at::FILES_AVAIL | at::FILES_FREE | at::FILES_TOTAL => e.u64(1000),
                at::MAXNAME => e.u32(255),
                at::MAXREAD | at::MAXWRITE => e.u64(self.max_io as u64),
                at::MODE => e.u32(f.mode),
                at::NUMLINKS => e.u32(f.nlink),
                at::OWNER => e.opaque(f.uid.to_string().as_bytes()),
                at::OWNER_GROUP => e.opaque(f.gid.to_string().as_bytes()),
                at::RAWDEV => { e.u32(f.dev.0); e.u32(f.dev.1); }
                at::SPACE_AVAIL | at::SPACE_FREE | at::SPACE_TOTAL => e.u64(1 << 30),
                at::SPACE_USED => e.u64(f.data.len() as u64),
                at::TIME_ACCESS => { e.i64(f.atime); e.u32(0); }
                at::TIME_METADATA | at::TIME_MODIFY => { e.i64(f.mtime); e.u32(5); }
                at::XATTR_SUPPORT => e.bool(true),
                b => panic!("attribute {b} asked"),
            }
        }
        let n = e.len() - pos - 4;
        e.patch(pos, n as u32);
    }
    /// Decode `fattr4` and set it; the bitmap set.
    fn set(&mut self, ino: Option<u64>, d: &mut Dec, node: &mut Inode) -> Result<Mask, u32> {
        let m = d.bitmap().unwrap();
        let mut v = Dec::new(d.opaque(4096).unwrap());
        let mut n = match ino { Some(i) => self.files[&i].clone(), None => node.clone() };
        for bit in 0..96 {
            if !has(&m, bit) { continue; }
            match bit {
                at::SIZE => { let s = v.u64().unwrap() as usize; if s > 1 << 30 { return Err(st::FBIG); } n.data.resize(s, 0); n.stable = n.data.clone(); n.mtime += 1; }
                at::MODE => n.mode = v.u32().unwrap(),
                at::OWNER | at::OWNER_GROUP => { let id = std::str::from_utf8(v.opaque(64).unwrap()).unwrap().parse().unwrap(); if bit == at::OWNER { n.uid = id } else { n.gid = id } }
                at::TIME_ACCESS_SET | at::TIME_MODIFY_SET => { let t = if v.u32().unwrap() == 1 { let s = v.i64().unwrap(); v.u32().unwrap(); s } else { 1_000_000 }; if bit == at::TIME_ACCESS_SET { n.atime = t } else { n.mtime = t } }
                b => panic!("attribute {b} set"),
            }
        }
        assert_eq!(v.left(), 0, "fattr4 length");
        n.change += 1;
        match ino { Some(i) => { self.files.insert(i, n); } None => *node = n }
        Ok(m)
    }
    fn state(&self, sid: &Stateid, ino: u64, cx: &Cx, write: bool) -> R {
        if *sid == Stateid::ANON { return Ok(()); }
        let o = self.opens.get(&sid.other).ok_or(st::BAD_STATEID)?;
        assert_eq!(o.client, cx.client);
        if o.revoked { return Err(st::ADMIN_REVOKED); }
        if o.ino != ino { return Err(st::BAD_STATEID); }
        if o.access & if write { OPEN_WRITE } else { OPEN_READ } == 0 && write { return Err(st::OPENMODE); }
        Ok(())
    }
    fn lock_conflict(&self, ino: u64, client: u64, owner: &[u8], start: u64, end: u64, exclusive: bool) -> Option<Held> {
        self.locks.iter().find(|l| l.ino == ino && !(l.client == client && l.owner == owner) && l.start < end && start < l.end && (exclusive || l.exclusive)).cloned()
    }
    /// Replace what the owner has in the range by `h`, or by nothing.
    fn lock_set(&mut self, h: Held, on: bool) {
        for l in std::mem::take(&mut self.locks) {
            if l.ino != h.ino || l.client != h.client || l.owner != h.owner || l.end <= h.start || h.end <= l.start { self.locks.push(l); continue; }
            if l.start < h.start { self.locks.push(Held { end: h.start, ..l.clone() }); }
            if h.end < l.end { self.locks.push(Held { start: h.end, ..l }); }
        }
        if on { self.locks.push(h); }
    }
    fn cinfo(&self, e: &mut Enc, dir: u64) { let c = self.files[&dir].change; e.bool(true); e.u64(c - 1); e.u64(c); }
    fn unlink_ino(&mut self, ino: u64) {
        let f = self.files.get_mut(&ino).unwrap();
        f.nlink = f.nlink.saturating_sub(if f.ftype == ft::DIR { 2 } else { 1 });
        f.change += 1;
        if f.nlink != 0 { return; }
        // Open files do not keep it (OPEN says so: no OPEN4_RESULT_PRESERVE_UNLINKED). Its state goes with it: nobody could give that back
        // by a file handle that is stale.
        self.files.remove(&ino);
        self.opens.retain(|_, o| o.ino != ino);
        let opens = &self.opens;
        self.lock_states.retain(|_, l| opens.contains_key(&l.open));
        self.locks.retain(|l| l.ino != ino);
    }

    fn one(&mut self, o: u32, d: &mut Dec, e: &mut Enc, cx: &mut Cx) -> R {
        let cur = |cx: &Cx, s: &Srv| -> Result<u64, u32> { let i = cx.cur.ok_or(10020u32)?; if s.files.contains_key(&i) { Ok(i) } else { Err(st::STALE) } };
        match o {
            op::PUTROOTFH => cx.cur = Some(ROOT_INO),
            op::PUTFH => {
                let fh = d.opaque(128).unwrap();
                if fh.len() != 12 || fh[8..] != FHGEN.to_be_bytes() { return Err(st::BADHANDLE); }
                let i = u64::from_be_bytes(fh[..8].try_into().unwrap());
                if !self.files.contains_key(&i) { return Err(st::STALE); }
                cx.cur = Some(i);
            }
            op::SAVEFH => cx.saved = Some(cur(cx, self)?),
            op::GETFH => { let i = cur(cx, self)?; e.opaque(&fh_of(i)); }
            op::GETATTR => { let m = d.bitmap().unwrap(); let i = cur(cx, self)?; self.attrs(i, &m, e); }
            op::LOOKUP => {
                let n = d.opaque(255).unwrap();
                let i = cur(cx, self)?;
                if self.files[&i].ftype != ft::DIR { return Err(st::NOTDIR); }
                if !self.may(cx, i, 1) { return Err(st::ACCESS); }
                cx.cur = Some(*self.files[&i].entries.get(n).ok_or(st::NOENT)?);
            }
            op::ACCESS => {
                let (w, i) = (d.u32().unwrap(), cur(cx, self)?);
                let mut ok = 0;
                if self.may(cx, i, 4) { ok |= acc::READ; }
                if self.may(cx, i, 2) { ok |= acc::MODIFY | acc::EXTEND | acc::DELETE; }
                if self.may(cx, i, 1) { ok |= acc::LOOKUP | acc::EXECUTE; }
                e.u32(w);
                e.u32(ok & w);
            }
            op::READLINK => { let i = cur(cx, self)?; e.opaque(&self.files[&i].data); }
            op::READDIR => {
                let (cookie, _verf, _dc, max) = (d.u64().unwrap(), d.fixed(8).unwrap(), d.u32().unwrap(), d.u32().unwrap() as usize);
                let (m, i) = (d.bitmap().unwrap(), cur(cx, self)?);
                assert!(cookie == 0 || cookie > 2);
                if !self.may(cx, i, 4) { return Err(st::ACCESS); }
                e.fixed(&[9; 8]);
                let start = e.len();
                let mut eof = true;
                // A name keeps its cookie: `rm -r` removes what it has listed, and the rest must still come.
                let next = self.cookies.len() as u64 + 3;
                let new: Vec<_> = self.files[&i].entries.keys().map(|n| (i, n.clone())).filter(|k| !self.cookies.contains_key(k)).collect();
                self.cookies.extend(new.into_iter().zip(next..));
                let mut list: Vec<_> = self.files[&i].entries.iter().map(|(n, ino)| (self.cookies[&(i, n.clone())], n, ino)).filter(|x| x.0 > cookie).collect();
                list.sort();
                for (k, name, ino) in list {
                    if e.len() - start + name.len() + 300 > max { eof = false; break; }
                    e.bool(true);
                    e.u64(k);
                    e.opaque(name);
                    self.attrs(*ino, &m, e);
                }
                e.bool(false);
                e.bool(eof);
            }
            op::CREATE => {
                let ftype = d.u32().unwrap();
                let mut n = Inode { ftype, nlink: 1, uid: cx.uid, gid: cx.gids[0], ..Inode::default() };
                match ftype { ft::LNK => n.data = d.opaque(4096).unwrap().to_vec(), ft::BLK | ft::CHR => n.dev = (d.u32().unwrap(), d.u32().unwrap()), ft::DIR | ft::SOCK | ft::FIFO => {}, _ => return Err(st::BADTYPE) }
                n.stable = n.data.clone();
                let name = d.opaque(255).unwrap().to_vec();
                let i = cur(cx, self)?;
                let m = self.set(None, d, &mut n)?;
                if !self.may(cx, i, 3) { return Err(st::ACCESS); }
                if self.files[&i].entries.contains_key(&name) { return Err(st::EXIST); }
                cx.cur = Some(self.add(i, &name, n));
                self.cinfo(e, i);
                e.bitmap(&m);
            }
            op::OPEN => return self.open(d, e, cx),
            op::CLOSE => {
                d.u32().unwrap();
                let s = Stateid::dec(d).unwrap();
                let o = self.opens.remove(&s.other).ok_or(st::BAD_STATEID)?;
                // The locks set through an open end with it; a client that still wants them must not close it.
                let gone: Vec<Vec<u8>> = self.lock_states.values().filter(|l| l.open == s.other).map(|l| l.owner.clone()).collect();
                self.lock_states.retain(|_, l| l.open != s.other);
                self.locks.retain(|l| !(l.ino == o.ino && l.client == o.client && gone.contains(&l.owner)));
                Stateid { seqid: u32::MAX, other: [0; 12] }.enc(e);
            }
            op::LOCK => {
                let (kind, reclaim, off, len) = (d.u32().unwrap(), d.bool().unwrap(), d.u64().unwrap(), d.u64().unwrap());
                assert!(kind == READ_LT || kind == WRITE_LT, "no callback channel to announce a free lock on");
                let i = cur(cx, self)?;
                let (open, owner, other) = if d.bool().unwrap() {
                    assert_eq!(d.u32().unwrap(), 0);
                    let s = Stateid::dec(d).unwrap();
                    assert_eq!((d.u32().unwrap(), d.u64().unwrap()), (0, cx.client));
                    (s.other, d.opaque(1024).unwrap().to_vec(), None)
                } else {
                    let s = Stateid::dec(d).unwrap();
                    assert_eq!(d.u32().unwrap(), 0);
                    let l = self.lock_states.get(&s.other).ok_or(st::BAD_STATEID)?;
                    if l.revoked { return Err(st::ADMIN_REVOKED); }
                    (l.open, l.owner.clone(), Some(s.other))
                };
                let o = self.opens.get(&open).ok_or(st::BAD_STATEID)?;
                if o.revoked { return Err(st::ADMIN_REVOKED); }
                if o.ino != i || o.client != cx.client { return Err(st::BAD_STATEID); }
                if self.grace != reclaim { return Err(if reclaim { st::NO_GRACE } else { st::GRACE }); }
                let exclusive = kind == WRITE_LT;
                if o.access & if exclusive { OPEN_WRITE } else { OPEN_READ } == 0 { return Err(st::OPENMODE); }
                let (start, end) = lock_range(off, len)?;
                if let Some(l) = self.lock_conflict(i, cx.client, &owner, start, end, exclusive) { denied(e, &l); return Err(st::DENIED); }
                self.lock_set(Held { ino: i, client: cx.client, owner: owner.clone(), start, end, exclusive }, true);
                let other = other.or_else(|| self.lock_states.iter().find(|(_, l)| l.open == open && l.owner == owner).map(|(k, _)| *k))
                    .unwrap_or_else(|| { let mut b = [2u8; 12]; b[4..].copy_from_slice(&self.ids.to_be_bytes()); self.ids += 1; b });
                let s = self.lock_states.entry(other).or_insert(LockS { open, client: cx.client, owner, revoked: false, seqid: 0 });
                s.seqid += 1;
                Stateid { seqid: s.seqid, other }.enc(e);
            }
            op::LOCKU => {
                d.u32().unwrap();
                assert_eq!(d.u32().unwrap(), 0);
                let s = Stateid::dec(d).unwrap();
                let (start, end) = lock_range(d.u64().unwrap(), d.u64().unwrap())?;
                let i = cur(cx, self)?;
                let l = self.lock_states.get_mut(&s.other).ok_or(st::BAD_STATEID)?;
                if l.revoked { return Err(st::ADMIN_REVOKED); }
                assert_eq!(l.client, cx.client);
                l.seqid += 1;
                Stateid { seqid: l.seqid, other: s.other }.enc(e);
                let owner = l.owner.clone();
                self.lock_set(Held { ino: i, client: cx.client, owner, start, end, exclusive: false }, false);
            }
            op::LOCKT => {
                let (kind, off, len) = (d.u32().unwrap(), d.u64().unwrap(), d.u64().unwrap());
                assert_eq!(d.u64().unwrap(), cx.client);
                let owner = d.opaque(1024).unwrap().to_vec();
                let (start, end) = lock_range(off, len)?;
                let i = cur(cx, self)?;
                if let Some(l) = self.lock_conflict(i, cx.client, &owner, start, end, kind == WRITE_LT) { denied(e, &l); return Err(st::DENIED); }
            }
            op::DELEGRETURN => { Stateid::dec(d).unwrap(); self.delegs -= 1; }
            op::READ => {
                let (s, off, n) = (Stateid::dec(d).unwrap(), d.u64().unwrap() as usize, d.u32().unwrap() as usize);
                let i = cur(cx, self)?;
                self.state(&s, i, cx, false)?;
                let f = &self.files[&i].data;
                let a = off.min(f.len());
                let b = (a + n.min(self.short_io.unwrap_or(n))).min(f.len());
                e.bool(b == f.len());
                e.opaque(&f[a..b]);
            }
            op::WRITE => {
                let (s, off, how) = (Stateid::dec(d).unwrap(), d.u64().unwrap() as usize, d.u32().unwrap());
                let data = d.opaque(1 << 21).unwrap();
                let i = cur(cx, self)?;
                self.state(&s, i, cx, true)?;
                let data = &data[..data.len().min(self.short_io.unwrap_or(usize::MAX))];
                let f = self.files.get_mut(&i).unwrap();
                if f.data.len() < off + data.len() { f.data.resize(off + data.len(), 0); }
                f.data[off..off + data.len()].copy_from_slice(data);
                f.change += 1;
                f.mtime += 1;
                if how == FILE_SYNC { f.stable = f.data.clone(); }
                e.u32(data.len() as u32);
                e.u32(how);
                e.fixed(&self.boot.to_be_bytes());
            }
            op::COMMIT => {
                d.u64().unwrap();
                d.u32().unwrap();
                let i = cur(cx, self)?;
                let f = self.files.get_mut(&i).unwrap();
                f.stable = f.data.clone();
                e.fixed(&self.boot.to_be_bytes());
            }
            op::SETATTR => {
                let s = Stateid::dec(d).unwrap();
                let i = cur(cx, self)?;
                self.state(&s, i, cx, true)?;
                if cx.uid != 0 && cx.uid != self.files[&i].uid && s == Stateid::ANON { return Err(st::PERM); }
                let m = self.set(Some(i), d, &mut Inode::default())?;
                e.bitmap(&m);
            }
            op::REMOVE => {
                let n = d.opaque(255).unwrap().to_vec();
                let i = cur(cx, self)?;
                if !self.may(cx, i, 3) { return Err(st::ACCESS); }
                let t = *self.files[&i].entries.get(&n).ok_or(st::NOENT)?;
                if !self.files[&t].entries.is_empty() { return Err(st::NOTEMPTY); }
                let dir = self.files.get_mut(&i).unwrap();
                dir.entries.remove(&n);
                dir.change += 1;
                self.unlink_ino(t);
                self.cinfo(e, i);
            }
            op::RENAME => {
                let (a, b) = (d.opaque(255).unwrap().to_vec(), d.opaque(255).unwrap().to_vec());
                let (from, to) = (cx.saved.unwrap(), cur(cx, self)?);
                let t = *self.files[&from].entries.get(&a).ok_or(st::NOENT)?;
                let old = self.files[&to].entries.get(&b).copied();
                if old != Some(t) {
                    if let Some(o) = old { if !self.files[&o].entries.is_empty() { return Err(st::EXIST); } self.unlink_ino(o); }
                    self.files.get_mut(&from).unwrap().entries.remove(&a);
                    self.files.get_mut(&to).unwrap().entries.insert(b, t);
                    for x in [from, to, t] { self.files.get_mut(&x).unwrap().change += 1; }
                }
                self.cinfo(e, from);
                self.cinfo(e, to);
            }
            op::LINK => {
                let n = d.opaque(255).unwrap().to_vec();
                let (t, i) = (cx.saved.unwrap(), cur(cx, self)?);
                if self.files[&i].entries.contains_key(&n) { return Err(st::EXIST); }
                self.files.get_mut(&i).unwrap().entries.insert(n, t);
                self.files.get_mut(&i).unwrap().change += 1;
                let f = self.files.get_mut(&t).unwrap();
                f.nlink += 1;
                f.change += 1;
                self.cinfo(e, i);
            }
            op::SEEK => {
                // A hole is a 4 KiB block of zeros.
                let (s, off, hole) = (Stateid::dec(d).unwrap(), d.u64().unwrap() as usize, d.u32().unwrap() == 1);
                let i = cur(cx, self)?;
                self.state(&s, i, cx, false)?;
                let f = &self.files[&i].data;
                if off >= f.len() { return Err(st::NXIO); }
                let empty = |p: usize| f[p / 4096 * 4096..f.len().min((p / 4096 + 1) * 4096)].iter().all(|b| *b == 0);
                let mut p = off;
                while p < f.len() && empty(p) != hole { p = (p / 4096 + 1) * 4096; }
                e.bool(p >= f.len());
                e.u64(p.min(f.len()) as u64);
            }
            op::ALLOCATE | op::DEALLOCATE => {
                let (s, off, len) = (Stateid::dec(d).unwrap(), d.u64().unwrap() as usize, d.u64().unwrap() as usize);
                let i = cur(cx, self)?;
                self.state(&s, i, cx, true)?;
                let f = self.files.get_mut(&i).unwrap();
                if o == op::ALLOCATE { if f.data.len() < off + len { f.data.resize(off + len, 0); } } else { let n = f.data.len(); f.data[off.min(n)..(off + len).min(n)].fill(0); }
                f.stable = f.data.clone();
                f.change += 1;
            }
            op::COPY | op::CLONE => {
                let (a, b) = (Stateid::dec(d).unwrap(), Stateid::dec(d).unwrap());
                let (so, dof, n) = (d.u64().unwrap() as usize, d.u64().unwrap() as usize, d.u64().unwrap() as usize);
                let (s, t) = (cx.saved.unwrap(), cur(cx, self)?);
                self.state(&a, s, cx, false)?;
                self.state(&b, t, cx, true)?;
                let src = self.files[&s].data.clone();
                let part = &src[so.min(src.len())..(so + n).min(src.len())];
                let f = self.files.get_mut(&t).unwrap();
                if f.data.len() < dof + part.len() { f.data.resize(dof + part.len(), 0); }
                f.data[dof..dof + part.len()].copy_from_slice(part);
                f.change += 1;
                if o == op::CLONE { f.stable = f.data.clone(); return Ok(()); }
                assert!(d.bool().unwrap() && d.bool().unwrap() && d.u32().unwrap() == 0);
                e.u32(0);
                e.u64(part.len() as u64);
                e.u32(UNSTABLE);
                e.fixed(&self.boot.to_be_bytes());
                e.bool(true);
                e.bool(true);
            }
            op::GETXATTR => { let n = d.opaque(255).unwrap(); let i = cur(cx, self)?; e.opaque(self.files[&i].xattrs.get(n).ok_or(st::NOXATTR)?); }
            op::SETXATTR => {
                let (how, n, v) = (d.u32().unwrap(), d.opaque(255).unwrap().to_vec(), d.opaque(65536).unwrap().to_vec());
                let i = cur(cx, self)?;
                let have = self.files[&i].xattrs.contains_key(&n);
                if how == 1 && have { return Err(st::EXIST); }
                if how == 2 && !have { return Err(st::NOXATTR); }
                let f = self.files.get_mut(&i).unwrap();
                f.xattrs.insert(n, v);
                f.change += 1;
                self.cinfo(e, i);
            }
            op::REMOVEXATTR => {
                let n = d.opaque(255).unwrap();
                let i = cur(cx, self)?;
                let f = self.files.get_mut(&i).unwrap();
                f.xattrs.remove(n).ok_or(st::NOXATTR)?;
                f.change += 1;
                self.cinfo(e, i);
            }
            op::LISTXATTRS => {
                let (c, _) = (d.u64().unwrap() as usize, d.u32().unwrap());
                let i = cur(cx, self)?;
                // One name per reply, so that the client has to go on.
                let k: Vec<_> = self.files[&i].xattrs.keys().skip(c).take(1).cloned().collect();
                e.u64((c + k.len()) as u64);
                e.u32(k.len() as u32);
                for n in &k { e.opaque(n); }
                e.bool(c + k.len() >= self.files[&i].xattrs.len());
            }
            op::TEST_STATEID => {
                let n = d.u32().unwrap();
                e.u32(n);
                for _ in 0..n { let s = Stateid::dec(d).unwrap(); e.u32(match self.opens.get(&s.other).map(|o| o.revoked).or(self.lock_states.get(&s.other).map(|l| l.revoked)) { None => st::BAD_STATEID, Some(true) => st::ADMIN_REVOKED, _ => 0 }); }
            }
            op::FREE_STATEID => { let s = Stateid::dec(d).unwrap();
                if let Some(l) = self.lock_states.get(&s.other) { if !l.revoked { return Err(st::LOCKS_HELD); } self.lock_states.remove(&s.other); return Ok(()); }
                if !self.opens.get(&s.other).ok_or(st::BAD_STATEID)?.revoked { return Err(10037); } self.opens.remove(&s.other); }
            op::RECLAIM_COMPLETE => {
                assert!(!d.bool().unwrap());
                let c = self.clients.get_mut(&cx.client).unwrap();
                if c.reclaimed { return Err(st::COMPLETE_ALREADY); }
                c.reclaimed = true;
                self.grace = false;
            }
            _ => panic!("operation {o}"),
        }
        Ok(())
    }

    fn open(&mut self, d: &mut Dec, e: &mut Enc, cx: &mut Cx) -> R {
        assert_eq!(d.u32().unwrap(), 0);
        let (access, deny) = (d.u32().unwrap(), d.u32().unwrap());
        assert_eq!((access & !3, deny), (WANT_NO_DELEG, 0));
        let access = access & 3;
        assert_ne!(access, 0);
        assert_eq!(d.u64().unwrap(), cx.client, "open owner of another client ID");
        let owner = d.opaque(1024).unwrap().to_vec();
        let i = cx.cur.unwrap();
        let mut node = Inode { ftype: ft::REG, mode: 0, nlink: 1, uid: cx.uid, gid: cx.gids[0], ..Inode::default() };
        let mut set = [0; 3];
        let create = d.u32().unwrap() == 1;
        let how = if create { let h = d.u32().unwrap(); set = self.set(None, d, &mut node)?; h } else { 0 };
        let claim = d.u32().unwrap();
        if self.grace != (claim == 1) { return Err(if self.grace { st::GRACE } else { st::NO_GRACE }); }
        let mut made = false;
        let ino = match claim {
            0 => {
                let name = d.opaque(255).unwrap().to_vec();
                if !self.may(cx, i, 1) { return Err(st::ACCESS); }
                match self.files[&i].entries.get(&name).copied() {
                    Some(_) if create && how == 1 => return Err(st::EXIST),
                    Some(t) => t,
                    None if create => { if !self.may(cx, i, 2) { return Err(st::ACCESS); } made = true; self.add(i, &name, node) }
                    None => return Err(st::NOENT),
                }
            }
            1 => { assert_eq!(d.u32().unwrap(), 0); if !self.known.contains(&self.clients[&cx.client].owner) { return Err(st::RECLAIM_BAD); } i }
            4 => i,
            c => panic!("claim {c}"),
        };
        match self.files[&ino].ftype { ft::REG => {} ft::DIR => return Err(st::ISDIR), ft::LNK => return Err(st::SYMLINK), _ => return Err(st::WRONG_TYPE) }
        if !made && (access & 1 != 0 && !self.may(cx, ino, 4) || access & 2 != 0 && !self.may(cx, ino, 2)) { return Err(st::ACCESS); }
        cx.cur = Some(ino);
        let known = self.opens.iter().find(|(_, o)| o.owner == owner && o.ino == ino && o.client == cx.client && !o.revoked).map(|(k, _)| *k);
        let other = known.unwrap_or_else(|| { let mut b = [1u8; 12]; b[4..].copy_from_slice(&self.ids.to_be_bytes()); self.ids += 1; b });
        let s = self.opens.entry(other).or_insert(OpenS { ino, access, client: cx.client, revoked: false, seqid: 0, owner });
        s.seqid += 1;
        let sid = Stateid { seqid: s.seqid, other };
        cx.sid = Some(sid);
        sid.enc(e);
        self.cinfo(e, i);
        e.u32(0);
        e.bitmap(&set);
        if self.delegate {
            self.delegs += 1;
            e.u32(2);
            Stateid { seqid: 1, other: [3; 12] }.enc(e);
            e.bool(false);
            e.u32(1);
            e.u64(1 << 20);
            for v in [0, 0, 0] { e.u32(v); }
            e.opaque(b"EVERYONE@");
        } else { e.u32(3); e.u32(0); }
        Ok(())
    }

    /// The operations that run without a session.
    fn control(&mut self, o: u32, d: &mut Dec, e: &mut Enc) -> R {
        match o {
            op::EXCHANGE_ID => {
                let verf = d.fixed(8).unwrap().to_vec();
                let owner = d.opaque(1024).unwrap().to_vec();
                assert_eq!(d.u32().unwrap(), 0x10000);
                assert_eq!((d.u32().unwrap(), d.u32().unwrap()), (0, 0));
                let _ = verf;
                let id = match self.clients.iter().find(|(_, c)| c.owner == owner) {
                    Some((k, _)) => *k,
                    None => { let id = self.boot << 32 | self.ids; self.ids += 1; self.clients.insert(id, Clnt { owner, confirmed: false, cs_seq: 1, reclaimed: false }); id }
                };
                let c = &self.clients[&id];
                e.u64(id);
                e.u32(c.cs_seq);
                e.u32(0x10000 | if c.confirmed { 0x8000_0000 } else { 0 });
                e.u32(0);
                e.u64(0);
                e.opaque(b"mock");
                e.opaque(b"mock");
                e.u32(0);
            }
            op::CREATE_SESSION => {
                let (id, seq) = (d.u64().unwrap(), d.u32().unwrap());
                d.u32().unwrap();
                let f: Vec<u32> = (0..14).map(|_| d.u32().unwrap()).collect();
                let c = self.clients.get_mut(&id).ok_or(st::STALE_CLIENTID)?;
                if seq != c.cs_seq { return Err(st::SEQ_MISORDERED); }
                c.cs_seq += 1;
                c.confirmed = true;
                let mut sid = [0u8; 16];
                sid[..8].copy_from_slice(&id.to_be_bytes());
                sid[8..].copy_from_slice(&self.ids.to_be_bytes());
                self.ids += 1;
                let n = f[5].min(self.slots);
                self.sessions.insert(sid, Sess { client: id, slots: (0..n).map(|_| Slot { seq: 0, reply: Vec::new(), cached: false }).collect() });
                e.fixed(&sid);
                e.u32(seq);
                e.u32(0);
                for v in [0, f[1].min(self.max_io + 4096), f[2].min(self.max_io + 4096), f[3], f[4], n, 0] { e.u32(v); }
                for v in &f[7..14] { e.u32(*v); }
                // The callback program and one AUTH_SYS entry for it.
                for want in [0x4000_0000, 1, 1, 0] { assert_eq!(d.u32().unwrap(), want); }
                d.opaque(255).unwrap();
                for _ in 0..3 { assert_eq!(d.u32().unwrap(), 0); }
            }
            op::DESTROY_SESSION => { let s: [u8; 16] = d.fixed(16).unwrap().try_into().unwrap(); self.sessions.remove(&s).ok_or(st::BADSESSION)?; }
            op::DESTROY_CLIENTID => {
                let id = d.u64().unwrap();
                if self.opens.values().any(|o| o.client == id) || self.sessions.values().any(|s| s.client == id) { return Err(10074); }
                self.clients.remove(&id).ok_or(st::STALE_CLIENTID)?;
            }
            _ => panic!("operation {o} outside a session"),
        }
        Ok(())
    }

    /// One COMPOUND: status, tag, results. `None` = a fault swallowed it.
    fn compound(&mut self, d: &mut Dec, uid: u32, gids: Vec<u32>) -> (Vec<u8>, Option<Fault>) {
        assert_eq!(d.opaque(0).unwrap().len(), 0);
        assert_eq!(d.u32().unwrap(), 2, "minor version");
        let n = d.u32().unwrap();
        assert!((1..=16).contains(&n));
        let mut cx = Cx { uid, gids, cur: None, saved: None, client: 0, sid: None };
        let mut e = Enc::new();
        for v in [0, 0, 0] { e.u32(v); }
        let (mut status, mut count, mut fault) = (0, 0, None);
        let mut slot: Option<([u8; 16], usize)> = None;
        for k in 0..n {
            let o = d.u32().unwrap();
            let hit = self.faults.iter().position(|f| f.0 == o);
            let f = hit.and_then(|i| self.faults.remove(i)).map(|f| f.1);
            count += 1;
            e.u32(o);
            let stat = e.len();
            e.u32(0);
            let r = match f {
                Some(Fault::DropBefore) => {
                    // As if the request had never arrived.
                    if let Some((sid, sl)) = slot { let x = &mut self.sessions.get_mut(&sid).unwrap().slots[sl]; x.seq = x.seq.wrapping_sub(1); x.cached = false; }
                    return (Vec::new(), f);
                }
                Some(Fault::Status(s)) => Err(s),
                _ => {
                    if f.is_some() { fault = f; }
                    if o == op::SEQUENCE {
                        assert_eq!(k, 0);
                        let sid: [u8; 16] = d.fixed(16).unwrap().try_into().unwrap();
                        let (seq, sl, high, cache) = (d.u32().unwrap(), d.u32().unwrap() as usize, d.u32().unwrap(), d.bool().unwrap());
                        let nopens = self.opens.values().filter(|o| o.revoked).count();
                        match self.sessions.get_mut(&sid) {
                            None => Err(st::BADSESSION),
                            Some(s) => {
                                assert!(sl < s.slots.len() && high as usize >= sl);
                                cx.client = s.client;
                                let ns = s.slots.len() as u32;
                                let x = &mut s.slots[sl];
                                if seq == x.seq { if x.cached { return (x.reply.clone(), fault); } Err(st::RETRY_UNCACHED_REP) }
                                else if seq != x.seq.wrapping_add(1) { Err(st::SEQ_MISORDERED) }
                                else {
                                    x.seq = seq;
                                    x.cached = cache;
                                    slot = Some((sid, sl));
                                    e.fixed(&sid);
                                    for v in [seq, sl as u32, ns - 1, ns - 1, if nopens > 0 { 0x10 } else { 0 }] { e.u32(v); }
                                    Ok(())
                                }
                            }
                        }
                    } else if slot.is_none() { assert_eq!(n, 1); self.control(o, d, &mut e) } else { self.one(o, d, &mut e, &mut cx) }
                }
            };
            match r {
                Ok(()) => { *self.done.entry(o).or_default() += 1; }
                Err(s) => { status = s; if s == st::DENIED { e.patch(stat, s); break; } e.buf.truncate(stat); e.u32(s); if o == op::SETATTR { e.u32(0); } break; }
            }
        }
        if status == 0 { assert_eq!(d.left(), 0, "bytes after the last operation"); }
        e.patch(0, status);
        e.patch(8, count);
        if let Some((sid, sl)) = slot { let x = &mut self.sessions.get_mut(&sid).unwrap().slots[sl]; if x.cached { x.reply = e.buf.clone(); } }
        (e.buf, fault)
    }
}

impl MockConn {
    fn handle(&self, rec: &[u8]) -> bool {
        let mut d = Dec::new(rec);
        let xid = d.u32().unwrap();
        for want in [0, 2, 100_003, 4, 1, 1] { assert_eq!(d.u32().unwrap(), want, "call header"); }
        let mut c = Dec::new(d.opaque(400).unwrap());
        c.u32().unwrap();
        c.opaque(255).unwrap();
        let (uid, gid, n) = (c.u32().unwrap(), c.u32().unwrap(), c.u32().unwrap());
        assert!(n <= 16);
        let mut gids = vec![gid];
        for _ in 0..n { gids.push(c.u32().unwrap()); }
        assert_eq!((c.left(), d.u32().unwrap(), d.u32().unwrap()), (0, 0, 0));
        let slow = { let s = self.srv.lock(); if s.mute { return true; } s.slow };
        if slow != 0 { std::thread::sleep(Duration::from_millis(slow)); }
        let (body, fault) = self.srv.lock().compound(&mut d, uid, gids);
        match fault { Some(Fault::DropBefore | Fault::DropAfter) => return false, Some(Fault::Silent) => return true, _ => {} }
        let mut e = Enc::new();
        for v in [xid, 1, 0, 0, 0, 0] { e.u32(v); }
        e.raw(&body);
        let mut b = e.buf;
        match fault {
            Some(Fault::Flip(i)) => { let bit = i % ((b.len() - 4) * 8); b[4 + bit / 8] ^= 1 << (bit % 8); }
            Some(Fault::Cut(n)) => b.truncate(n.max(4)),
            _ => {}
        }
        // Two fragments, to exercise the record marking.
        let cut = if b.len() > 64 { 40 } else { b.len() };
        let mut q = self.out.q.lock().unwrap();
        if cut < b.len() { q.0.extend((cut as u32).to_be_bytes()); q.0.extend(&b[..cut]); }
        let rest = if cut < b.len() { &b[cut..] } else { &b[..] };
        q.0.extend((rest.len() as u32 | 1 << 31).to_be_bytes());
        q.0.extend(rest);
        self.out.cv.notify_all();
        true
    }
}
impl Conn for MockConn {
    fn send(&self, b: &[u8], _deadline: u64) -> Result<(), i32> {
        if self.out.q.lock().unwrap().1 { return Err(32); }
        let mut i = self.inb.lock().unwrap_or_else(|e| e.into_inner());
        i.extend_from_slice(b);
        while i.len() >= 4 {
            let m = u32::from_be_bytes(i[..4].try_into().unwrap());
            assert!(m >> 31 == 1);
            let n = (m & 0x7fff_ffff) as usize;
            if i.len() < 4 + n { break; }
            let rec: Vec<u8> = i.drain(..4 + n).skip(4).collect();
            if !self.handle(&rec) { self.shutdown(); return Err(32); }
        }
        Ok(())
    }
    fn recv(&self, b: &mut [u8]) -> Result<usize, i32> {
        let mut q = self.out.q.lock().unwrap();
        while q.0.is_empty() { if q.1 { return Ok(0); } q = self.out.cv.wait(q).unwrap(); }
        let n = b.len().min(q.0.len()).min(1000);
        for x in &mut b[..n] { *x = q.0.pop_front().unwrap(); }
        Ok(n)
    }
    fn shutdown(&self) { self.out.q.lock().unwrap().1 = true; self.out.cv.notify_all(); }
}

thread_local! {
    static KILLED: Cell<bool> = const { Cell::new(false) };
    static LEAVING: Cell<bool> = const { Cell::new(false) };
    static PROCESS: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}
/// Pretend that the calling thread's process was killed.
pub fn set_killed(on: bool) { KILLED.with(|k| k.set(on)); }
/// Pretend that the calling thread is in the exit of a killed process.
pub fn set_leaving(on: bool) { LEAVING.with(|k| k.set(on)); }
/// The calling thread belongs to a process that others kill by setting `killed`, also while the thread is in a call.
pub fn in_process(killed: Arc<AtomicBool>) { PROCESS.with(|p| *p.borrow_mut() = Some(killed)); }

pub struct HostEnv { srv: Arc<Server>, t0: Instant, m: Mutex<()>, cv: Condvar, pub logs: Mutex<Vec<String>> }
impl Env for HostEnv {
    fn now_ns(&self) -> u64 { self.t0.elapsed().as_nanos() as u64 + 1_000_000_000 }
    fn connect(&self) -> Result<Arc<dyn Conn>, i32> {
        if self.srv.lock().refuse { return Err(111); }
        let c = Arc::new(MockConn { srv: self.srv.clone(), inb: Mutex::new(Vec::new()), out: Pipe { q: Mutex::new((VecDeque::new(), self.srv.lock().hangup)), cv: Condvar::new() } });
        self.srv.conns.lock().unwrap().push(c.clone());
        Ok(c)
    }
    fn wait(&self, ev: &Event, seen: u64, deadline: u64) {
        let mut g = self.m.lock().unwrap();
        while ev.seq() == seen {
            let now = self.now_ns();
            if now >= deadline { return; }
            g = self.cv.wait_timeout(g, Duration::from_nanos(deadline - now)).unwrap().0;
        }
    }
    fn wake(&self, _ev: &Event) { drop(self.m.lock().unwrap()); self.cv.notify_all(); }
    fn killed(&self) -> bool { KILLED.with(|k| k.get()) || PROCESS.with(|p| p.borrow().as_ref().is_some_and(|k| k.load(Ordering::Acquire))) }
    fn leaving(&self) -> bool { LEAVING.with(|k| k.get()) }
    fn spawn(&self, name: &'static str, f: Box<dyn FnOnce() + Send>) -> bool { std::thread::Builder::new().name(name.into()).spawn(f).is_ok() }
    fn log(&self, msg: &str) { self.logs.lock().unwrap().push(msg.into()); }
}
