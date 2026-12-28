//! The connection, the session and the open files: exactly-once requests, lease renewal and recovery.
//!
//! Two service threads run per client: `rx_loop` reads replies, `state_loop` renews the lease, finishes requests whose caller gave up, and is
//! the only one that recovers the session and the opens after a server restart. Every other task sends its own request and waits.
//!
//! Locks: `st` and `Open::m` are spin locks held for a few assignments; never both, never across a wait, a wake-up or a send.
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::attr::Attrs;
use crate::env::{errno::*, signal, Conn, Env, Event};
use crate::proto::*;
use crate::rpc::{self, Cred, LAST_FRAG};
use crate::xdr::{Dec, Enc};

mod locks;
pub use locks::Locks;

const MS: u64 = 1_000_000;
const SEC: u64 = 1000 * MS;
/// Requests in flight at most; slot 0 belongs to the state thread.
pub const MAX_SLOTS: usize = 64;
/// Place of the requests that run outside a session.
const CTL: usize = MAX_SLOTS;
/// Room for everything of a request or reply that is not file data.
pub const OVERHEAD: usize = 4096;
/// A reply record longer than this ends the connection.
const MAX_RECORD: usize = (1 << 20) + 65536;
const DELAY_MAX: u64 = 15 * SEC;

#[derive(Clone, Debug)]
pub struct Config {
    /// Names this mount to the server; must be unique among all clients and mounts.
    pub owner: Vec<u8>,
    /// Differs after every boot, so the server drops the state of the former one.
    pub verifier: [u8; 8],
    pub machine: Vec<u8>,
    /// How long to wait for a reply before the connection is given up.
    pub timeo_ns: u64,
    /// `soft`: give up with ETIMEDOUT after this many further tries. `None` = `hard`.
    pub soft: Option<u32>,
    pub rsize: u32,
    pub wsize: u32,
    /// How long the exit of a killed process waits for a server that sends nothing (`Client::must_leave`).
    pub leave_ns: u64,
}

#[derive(Default)]
pub struct Stats { pub calls: AtomicU64, pub resent: AtomicU64, pub connects: AtomicU64, pub recoveries: AtomicU64, pub late: AtomicU64 }

/// One request. It owns its bytes until a reply came, so it can be sent again on another connection by anyone.
struct Call { xid: u32, sgen: u64, seq: u32, sid: [u8; 16], req: Vec<u8>, m: Mutex<CallSt>, ev: Event, kind: Kind }
/// What an answer that nobody waits for any more has done.
enum Kind { Plain, Open(Cred), Lock(Arc<Locks>, Arc<Open>),
    /// It changes the data of this file: see [`Client::settled`].
    Data(FileHandle) }
#[derive(Clone, Copy)]
pub(crate) enum Late<'a> { Open, Lock(&'a Arc<Locks>, &'a Arc<Open>), Data(&'a FileHandle) }
impl Drop for Call {
    /// Now nobody can send it again.
    fn drop(&mut self) { if let (Kind::Lock(l, _), true) = (&self.kind, self.m.get_mut().orphan) { l.late.fetch_sub(1, Ordering::AcqRel); } }
}
struct CallSt { reply: Vec<u8>, cap: usize, done: Option<Result<(), i32>>, sent: u64, sent_at: u64, orphan: bool }

struct Unclosed { fh: FileHandle, sid: Stateid, cred: Cred }

mod need { pub const SESSION: u32 = 1; pub const CLIENT: u32 = 2; pub const RECLAIM: u32 = 4; pub const CHECK: u32 = 8; }

struct St {
    conn: Option<Arc<dyn Conn>>, gen: u64, connecting: bool, next_try: u64, back: u64,
    /// This connection has brought a reply. Otherwise the next one has to wait, as after a refused one.
    good: bool,
    /// Set by `finish_within`: without a reply for the first, and in any case at the second, requests are given up.
    heard: u64, last: Option<(u64, u64)>,
    /// When the silent server was last given up by a killed process, and until when none waits because single requests hang
    /// (`must_leave`).
    down: u64, stuck: u64,
    sending: bool, xid: u32,
    calls: Vec<Option<Arc<Call>>>, busy: [bool; MAX_SLOTS], seq: [u32; MAX_SLOTS], nslots: usize, limit: usize,
    sid: Option<[u8; 16]>, sgen: u64, clientid: u64, cs_seq: u32,
    need: u32, up: bool, renewed: u64, checked: u64,
    opens: Vec<Arc<Open>>, locks: Vec<Arc<Locks>>, late: Vec<Unclosed>,
    /// 0 = running, 1 = the state thread ends, 2 = everything ends.
    stop: u8,
}

impl St { fn later(&mut self, now: u64) { self.next_try = now + self.back; self.back = (self.back * 2).min(30 * SEC); } }

/// An open file on the server.
pub struct Open { pub fh: FileHandle, pub access: u32, cred: Cred, owner: u64, m: Mutex<OpenSt> }
/// `lock`: the state of the locks set through it (`locks`).
struct OpenSt { sid: Stateid, lock: Option<Stateid>, gen: u32, suspect: bool, closed: bool, dead: bool }
impl Open {
    fn get(&self) -> Res<(Stateid, u32)> {
        let m = self.m.lock();
        if m.dead { Err(Error::IO) } else { Ok((m.sid.latest(), m.gen)) }
    }
    pub fn cred(&self) -> &Cred { &self.cred }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Who { User, State, Final(u64) }

/// Properties of the server and the session, fixed after the mount.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits { pub rsize: u32, pub wsize: u32, pub lease_ns: u64, pub name_max: u32, pub xattr: bool }

pub struct Client {
    pub env: Arc<dyn Env>, pub cfg: Config, pub stats: Stats,
    st: Mutex<St>, lim: Mutex<Limits>,
    /// A slot, the session, the connection or an open changed.
    chg: Event, gate: Event, work: Event, rx: Event, nap: Event,
    threads: AtomicU32, state_runs: AtomicBool, owners: AtomicU64,
}

/// Builds the operations of a COMPOUND.
pub struct Ops { pub e: Enc, n: u32 }
impl Ops {
    pub fn op(&mut self, o: u32) -> &mut Enc { self.n += 1; self.e.u32(o); &mut self.e }
    pub fn putfh(&mut self, fh: &FileHandle) { self.op(op::PUTFH).opaque(fh.as_bytes()); }
    pub fn getattr(&mut self, m: &crate::attr::Mask) { self.op(op::GETATTR).bitmap(m); }
    pub fn name(&mut self, o: u32, n: &[u8]) { self.op(o).opaque(n); }
}

/// Reads the results of a COMPOUND.
pub struct Rd<'a> { pub d: Dec<'a>, left: u32, status: u32 }
impl<'a> Rd<'a> {
    fn new(b: &'a [u8], xid: u32) -> Res<Rd<'a>> {
        let mut d = Dec::new(b);
        rpc::reply_header(&mut d, xid).map_err(Error::Os)?;
        let status = d.u32()?;
        d.opaque(1024)?;
        let left = d.u32()?;
        Ok(Rd { d, left, status })
    }
    /// The next result must be `want` and successful.
    pub fn op(&mut self, want: u32) -> Res<()> {
        if self.left == 0 { return Err(if self.status != 0 { Error::Nfs(self.status) } else { Error::IO }); }
        self.left -= 1;
        let (o, s) = (self.d.u32()?, self.d.u32()?);
        if o != want && o != st::OP_ILLEGAL { return Err(Error::IO); }
        if s != 0 { Err(Error::Nfs(s)) } else if o != want { Err(Error::IO) } else { Ok(()) }
    }
    pub fn getattr(&mut self) -> Res<Attrs> { self.op(op::GETATTR)?; Ok(Attrs::dec(&mut self.d)?) }
    pub fn getfh(&mut self) -> Res<FileHandle> { self.op(op::GETFH)?; Ok(FileHandle::dec(&mut self.d)?) }
    pub fn stateid(&mut self) -> Res<Stateid> { Ok(Stateid::dec(&mut self.d)?) }
    /// `change_info4`: (before, after) if nothing else changed the directory in between.
    pub fn cinfo(&mut self) -> Res<Option<(u64, u64)>> {
        let (a, b, c) = (self.d.bool()?, self.d.u64()?, self.d.u64()?);
        Ok(a.then_some((b, c)))
    }
}

/// The shape of a request.
#[derive(Clone, Copy)]
pub struct Shape { pub cache: bool, pub send: usize, pub reply: usize }
impl Shape {
    /// Changes nothing on the server: may simply be repeated.
    pub const READ: Shape = Shape { cache: false, send: 0, reply: 0 };
    /// Must not run twice: the server keeps the reply.
    pub const ONCE: Shape = Shape { cache: true, send: 0, reply: 0 };
}

/// Not an answer about this one file: recovery has to be repeated.
fn transient(e: Error) -> bool { match e { Error::Nfs(s) => s == st::BADSESSION, Error::Os(e) => e != EIO } }

enum Once<T> { Done(Res<T>), Again }

/// What OPEN returned.
pub struct Opened { pub open: Arc<Open>, pub cinfo: Option<(u64, u64)>, pub fh: FileHandle, pub attrs: Option<Attrs>, pub keeps_unlinked: bool }

pub(crate) struct OpenRes { sid: Stateid, cinfo: Option<(u64, u64)>, rflags: u32, deleg: Option<Stateid> }

fn dec_open(r: &mut Rd) -> Res<OpenRes> {
    r.op(op::OPEN)?;
    let sid = r.stateid()?;
    let cinfo = r.cinfo()?;
    let rflags = r.d.u32()?;
    r.d.bitmap()?;
    let kind = r.d.u32()?;
    let deleg = match kind {
        0 => None,
        1 | 2 => {
            let s = r.stateid()?;
            r.d.bool()?;
            if kind == 2 { match r.d.u32()? { 1 | 2 => { r.d.u64()?; } _ => return Err(Error::IO) } }
            r.d.fixed(12)?;
            r.d.opaque(1024)?;
            Some(s)
        }
        3 => { if matches!(r.d.u32()?, 1 | 2) { r.d.bool()?; } None }
        _ => return Err(Error::IO),
    };
    Ok(OpenRes { sid, cinfo, rflags, deleg })
}

impl Client {
    /// Connect, set up client ID and session, start the service threads.
    pub fn start(env: Arc<dyn Env>, cfg: Config) -> Res<Arc<Client>> {
        let mut calls = Vec::new();
        calls.try_reserve_exact(MAX_SLOTS + 1).map_err(|_| Error::NOMEM)?;
        calls.resize_with(MAX_SLOTS + 1, || None);
        let xid = u32::from_be_bytes([cfg.verifier[4], cfg.verifier[5], cfg.verifier[6], cfg.verifier[7]]);
        let c = Arc::new(Client {
            env, cfg, stats: Stats::default(), lim: Mutex::new(Limits::default()),
            st: Mutex::new(St { conn: None, gen: 0, connecting: false, next_try: 0, back: SEC, good: false, heard: 0, last: None, down: 0, stuck: 0, sending: false, xid, calls, busy: [false; MAX_SLOTS], seq: [1; MAX_SLOTS],
                nslots: 0, limit: 0, sid: None, sgen: 0, clientid: 0, cs_seq: 0, need: 0, up: false, renewed: 0, checked: 0, opens: Vec::new(), locks: Vec::new(), late: Vec::new(), stop: 0 }),
            chg: Event::new(), gate: Event::new(), work: Event::new(), rx: Event::new(), nap: Event::new(),
            threads: AtomicU32::new(0), state_runs: AtomicBool::new(false), owners: AtomicU64::new(1),
        });
        // The first connection is made here, so that a wrong address is reported instead of retried.
        let r = c.first_connect().and_then(|()| c.spawn_loop("nfs-rx", Client::rx_loop)).and_then(|()| {
            let end = c.env.now_ns() + c.cfg.timeo_ns.min(60 * SEC) * 2;
            c.establish(Who::Final(end))
        }).and_then(|()| { { let mut s = c.st.lock(); s.up = true; s.need = 0; } c.state_runs.store(true, Ordering::Release); c.spawn_loop("nfs-state", Client::state_loop) });
        if let Err(e) = r { c.state_runs.store(false, Ordering::Release); c.stop(); return Err(e); }
        Ok(c)
    }

    fn spawn_loop(self: &Arc<Client>, name: &'static str, f: fn(&Client)) -> Res<()> {
        let c = self.clone();
        self.threads.fetch_add(1, Ordering::AcqRel);
        if self.env.spawn(name, Box::new(move || { f(&c); c.threads.fetch_sub(1, Ordering::AcqRel); signal(&*c.env, &c.chg); })) { return Ok(()); }
        self.threads.fetch_sub(1, Ordering::AcqRel);
        Err(Error::NOMEM)
    }

    pub fn limits(&self) -> Limits { *self.lim.lock() }
    pub(crate) fn set_limits(&self, f: impl FnOnce(&mut Limits)) { f(&mut self.lim.lock()) }

    /// End everything: bounded, also when the server is gone.
    pub fn stop(&self) {
        self.st.lock().stop = 1;
        self.wake_all();
        let end = self.env.now_ns() + 15 * SEC;
        while self.state_runs.load(Ordering::Acquire) && self.env.now_ns() < end {
            let seen = self.chg.seq();
            if !self.state_runs.load(Ordering::Acquire) { break; }
            self.env.wait(&self.chg, seen, end.min(self.env.now_ns() + SEC));
        }
        if !self.state_runs.load(Ordering::Acquire) {
            let (sid, clid) = { let s = self.st.lock(); (s.sid, s.clientid) };
            let end = self.env.now_ns() + 5 * SEC;
            // A request the state thread left behind still occupies the slot needed here.
            loop {
                let seen = self.work.seq();
                if !self.finish_orphans() || self.env.now_ns() >= end || self.env.killed() { break; }
                self.env.wait(&self.work, seen, self.env.now_ns() + 100 * MS);
            }
            let who = Who::Final(end);
            // A server gives the client ID back only when nothing is open any more.
            while self.give_up(who, u64::MAX).is_ok() {
                let l = { let mut s = self.st.lock(); match s.late.pop() { Some(l) => Ok(l), None => Err(s.opens.pop()) } };
                let l = match l {
                    Ok(l) => l,
                    Err(None) => break,
                    Err(Some(o)) => { let m = o.m.lock(); if m.dead { continue; } Unclosed { fh: o.fh, sid: m.sid.latest(), cred: o.cred } }
                };
                self.send_close(who, &l);
            }
            if let Some(sid) = sid {
                let r = self.control(who, &|o| o.op(op::DESTROY_SESSION).fixed(&sid), &|r| r.op(op::DESTROY_SESSION));
                if r.is_ok() { let _ = self.control(who, &|o| o.op(op::DESTROY_CLIENTID).u64(clid), &|r| r.op(op::DESTROY_CLIENTID)); }
            }
        }
        let conn = { let mut s = self.st.lock(); s.stop = 2; s.sid = None; s.opens = Vec::new(); s.conn.take() };
        if let Some(c) = conn { c.shutdown(); }
        self.wake_all();
        let end = self.env.now_ns() + 5 * SEC;
        while self.threads.load(Ordering::Acquire) != 0 && self.env.now_ns() < end {
            let seen = self.chg.seq();
            if self.threads.load(Ordering::Acquire) == 0 { break; }
            self.env.wait(&self.chg, seen, self.env.now_ns() + SEC);
        }
    }

    fn wake_calls(&self) {
        for i in 0..=MAX_SLOTS {
            let c = self.st.lock().calls[i].clone();
            if let Some(c) = c { signal(&*self.env, &c.ev); }
        }
    }
    fn wake_all(&self) {
        self.wake_calls();
        for e in [&self.chg, &self.gate, &self.work, &self.rx, &self.nap] { signal(&*self.env, e); }
    }

    /// Why `who`, who began to wait at `since`, must not wait any longer.
    fn give_up(&self, who: Who, since: u64) -> Res<()> { self.give_up_as(who, since, true) }
    fn give_up_as(&self, who: Who, since: u64, asked: bool) -> Res<()> {
        let (stop, heard, last) = { let s = self.st.lock(); (s.stop, s.heard, s.last) };
        if stop == 2 || (stop == 1 && who == Who::State) { return Err(Error::Os(ENOTCONN)); }
        if let Who::Final(end) = who { if self.env.now_ns() >= end { return Err(Error::Os(ETIMEDOUT)); } }
        if let (Who::User, Some((quiet, end))) = (who, last) {
            let now = self.env.now_ns();
            if now >= end || now >= heard.saturating_add(quiet) { return Err(Error::Os(ETIMEDOUT)); }
        }
        if who != Who::State && self.env.killed() { return Err(Error::Os(EINTR)); }
        if who == Who::User && self.must_leave(since, asked) { return Err(Error::Os(EINTR)); }
        Ok(())
    }
    /// The caller closes the files of a killed process and has waited since `since` for long enough: the server has sent nothing for
    /// `leave_ns`, or it answers others but not this request for six times that. What is not written stays dirty, for the
    /// file system to write later. The next wait does not begin again: a silent server costs a process one such time, not
    /// one for each file. `asked`: a reply is due now.
    pub fn must_leave(&self, since: u64, asked: bool) -> bool {
        let (now, quiet) = (self.env.now_ns(), self.cfg.leave_ns);
        let hung = quiet.saturating_mul(6);
        let (known, silent) = {
            let s = self.st.lock();
            ((s.down != 0 && s.heard <= s.down) || now < s.stuck, asked && now >= s.heard.max(since).saturating_add(quiet))
        };
        if !(known || silent || now >= since.saturating_add(hung)) || !self.env.leaving() { return false; }
        if !known { let mut s = self.st.lock(); if silent { s.down = now; } else { s.stuck = now.saturating_add(hung); } }
        true
    }
    /// The end of a mount, in a thread that nobody can kill: from now on requests are given up once the server has sent no reply for
    /// `quiet` ns, and all of them after `total` ns.
    pub fn finish_within(&self, quiet: u64, total: u64) {
        let now = self.env.now_ns();
        { let mut s = self.st.lock(); s.heard = now; s.last = Some((quiet, now.saturating_add(total))); }
        self.wake_all();
    }
    /// The time of [`finish_within`](Self::finish_within) is up, or the client is stopped: no request of a program is waited for any more.
    pub fn is_over(&self) -> bool {
        let now = self.env.now_ns();
        let s = self.st.lock();
        s.stop != 0 || s.last.is_some_and(|(quiet, end)| now >= end || now >= s.heard.saturating_add(quiet))
    }
    /// Sleep `ns` unless there is a reason to give up.
    pub(crate) fn pause(&self, who: Who, ns: u64) -> Res<()> { self.pause_in(who, ns, self.env.now_ns()) }
    /// [`pause`](Self::pause) as a part of a wait that began at `since`.
    pub(crate) fn pause_in(&self, who: Who, ns: u64, since: u64) -> Res<()> {
        let end = self.env.now_ns() + ns;
        loop {
            let seen = self.nap.seq();
            self.give_up_as(who, since, false)?;
            let now = self.env.now_ns();
            if now >= end { return Ok(()); }
            self.env.wait(&self.nap, seen, end.min(now + SEC));
        }
    }

    // ---- connection ----

    fn first_connect(&self) -> Res<()> {
        let c = self.env.connect().map_err(Error::Os)?;
        self.install(c);
        Ok(())
    }
    fn install(&self, c: Arc<dyn Conn>) {
        { let mut s = self.st.lock(); s.conn = Some(c); s.gen += 1; s.connecting = false; s.good = false; s.sending = false; }
        self.stats.connects.fetch_add(1, Ordering::Relaxed);
        self.wake_calls();
        for e in [&self.rx, &self.chg, &self.gate, &self.work] { signal(&*self.env, e); }
    }

    /// The live connection, making a new one if needed. `Ok(None)`: something changed, look again.
    fn connection(&self, deadline: u64) -> Result<Option<(Arc<dyn Conn>, u64)>, i32> {
        let seen = self.chg.seq();
        let now = self.env.now_ns();
        let wait_to = {
            let mut s = self.st.lock();
            if s.stop == 2 { return Err(ENOTCONN); }
            if let Some(c) = &s.conn { return Ok(Some((c.clone(), s.gen))); }
            if !s.connecting && now >= s.next_try { s.connecting = true; None } else { Some(if s.connecting { deadline } else { s.next_try.min(deadline) }) }
        };
        if let Some(t) = wait_to { self.env.wait(&self.chg, seen, t.min(now + SEC)); return Ok(None); }
        match self.env.connect() {
            Ok(c) => {
                self.install(c.clone());
                let mut s = self.st.lock();
                if s.stop == 2 { s.conn = None; drop(s); c.shutdown(); return Err(ENOTCONN); }
            }
            Err(_) => {
                // (Not for a caller that was killed meanwhile: that says nothing about the server.)
                let killed = self.env.killed();
                { let mut s = self.st.lock(); s.connecting = false; if !killed { s.later(self.env.now_ns()); } }
                signal(&*self.env, &self.chg);
            }
        }
        Ok(None)
    }

    /// Give up connection number `gen` (no-op if it is already replaced).
    fn drop_conn(&self, gen: u64) {
        let now = self.env.now_ns();
        let c = {
            let mut s = self.st.lock();
            let c = if s.gen == gen { s.conn.take() } else { None };
            // A server that accepts and then closes, sends nonsense or says nothing is not asked again at once.
            if c.is_some() && !s.good { s.later(now); }
            c
        };
        let Some(c) = c else { return };
        c.shutdown();
        self.wake_calls();
        for e in [&self.gate, &self.chg, &self.work] { signal(&*self.env, e); }
    }

    /// Send the request on connection `gen`; whole records only, one sender at a time.
    fn send(&self, call: &Call, conn: &Arc<dyn Conn>, gen: u64, who: Who, deadline: u64) -> Res<()> {
        let start = self.env.now_ns();
        let deadline = if who == Who::User && self.env.leaving() { deadline.min(start.saturating_add(self.cfg.leave_ns.saturating_mul(3))) } else { deadline };
        loop {
            let seen = self.gate.seq();
            {
                let mut s = self.st.lock();
                if s.gen != gen || s.conn.is_none() { return Ok(()); }
                if !s.sending { s.sending = true; break; }
            }
            self.give_up(who, start)?;
            if self.env.now_ns() >= deadline { return Ok(()); }
            self.env.wait(&self.gate, seen, deadline.min(self.env.now_ns() + SEC));
        }
        let again = { let now = self.env.now_ns(); let mut m = call.m.lock(); m.sent_at = now; core::mem::replace(&mut m.sent, gen) != 0 };
        if again { self.stats.resent.fetch_add(1, Ordering::Relaxed); }
        let r = conn.send(&call.req, deadline);
        // A new connection already reset the flag for its own senders.
        { let mut s = self.st.lock(); if s.gen == gen { s.sending = false; } }
        signal(&*self.env, &self.gate);
        if r.is_err() { self.drop_conn(gen); }
        Ok(())
    }

    fn rx_loop(&self) {
        loop {
            let seen = self.rx.seq();
            let (c, gen) = { let s = self.st.lock(); if s.stop == 2 { return; } (s.conn.clone(), s.gen) };
            match c {
                None => self.env.wait(&self.rx, seen, self.env.now_ns() + 5 * SEC),
                Some(c) => {
                    while self.rx_record(&*c).is_ok() {}
                    self.drop_conn(gen);
                }
            }
        }
    }

    /// One reply record, into the buffer its caller provided. An error means the stream is unusable.
    fn rx_record(&self, c: &dyn Conn) -> Result<(), i32> {
        fn full(c: &dyn Conn, mut b: &mut [u8]) -> Result<(), i32> {
            while !b.is_empty() {
                let n = c.recv(b)?;
                if n == 0 || n > b.len() { return Err(EIO); }
                b = &mut b[n..];
            }
            Ok(())
        }
        fn skip(c: &dyn Conn, mut n: usize) -> Result<(), i32> {
            let mut b = [0u8; 512];
            while n > 0 { let k = n.min(512); full(c, &mut b[..k])?; n -= k; }
            Ok(())
        }
        let mut h = [0u8; 8];
        full(c, &mut h)?;
        let word = |i: usize| u32::from_be_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
        let (mark, xid) = (word(0), word(4));
        let mut frag = (mark & !LAST_FRAG) as usize;
        let mut last = mark & LAST_FRAG != 0;
        if !(4..=MAX_RECORD).contains(&frag) { return Err(EIO); }
        frag -= 4;
        let call = self.st.lock().calls.iter().flatten().find(|c| c.xid == xid).cloned();
        let taken = call.as_ref().and_then(|c| { let mut m = c.m.lock(); if m.done.is_some() { None } else { Some((core::mem::take(&mut m.reply), m.cap)) } });
        let (mut buf, cap) = taken.unwrap_or((Vec::new(), 0));
        buf.clear();
        buf.extend_from_slice(if cap >= 4 { &h[4..8] } else { &[] });
        let (mut fits, mut total) = (cap >= 4, 4usize);
        let r = loop {
            total += frag;
            if total > MAX_RECORD { break Err(EIO); }
            fits &= total <= cap;
            let r = if fits { let at = buf.len(); buf.resize(total, 0); full(c, &mut buf[at..]) } else { skip(c, frag) };
            if r.is_err() || last { break r; }
            let mut w = [0u8; 4];
            if let Err(e) = full(c, &mut w) { break Err(e); }
            let m = u32::from_be_bytes(w);
            frag = (m & !LAST_FRAG) as usize;
            last = m & LAST_FRAG != 0;
            if frag == 0 && !last { break Err(EIO); }
        };
        if let Some(c) = call {
            if r.is_ok() {
                let now = self.env.now_ns();
                let mut s = self.st.lock();
                (s.good, s.back, s.next_try, s.heard) = (true, SEC, 0, now);
            }
            let orphan = {
                let mut m = c.m.lock();
                if m.done.is_none() {
                    m.reply = buf;
                    // Not received completely: the buffer goes back and the request is sent again.
                    if r.is_ok() { m.done = Some(if fits { Ok(()) } else { Err(EIO) }); }
                }
                m.orphan
            };
            signal(&*self.env, &c.ev);
            if orphan { signal(&*self.env, &self.work); }
        }
        r
    }

    /// Send `call` as often as needed and wait for its reply. `Err` = the caller gave up; `Ok(false)` = its session is gone.
    fn exchange(&self, call: &Arc<Call>, who: Who) -> Res<bool> {
        let start = self.env.now_ns();
        let timeo = self.cfg.timeo_ns;
        let soft_end = match self.cfg.soft { Some(n) if who == Who::User => start.saturating_add(timeo.saturating_mul(n as u64 + 1)), _ => u64::MAX };
        let mut sent_at = start;
        loop {
            let seen = call.ev.seq();
            let sent = { let m = call.m.lock(); if m.done.is_some() { return Ok(true); } m.sent };
            let (gen, live) = { let s = self.st.lock(); if call.sgen != 0 && s.sgen != call.sgen { return Ok(false); } (s.gen, s.conn.is_some()) };
            self.give_up(who, start)?;
            let now = self.env.now_ns();
            if now >= soft_end { return Err(Error::Os(ETIMEDOUT)); }
            if !live || sent != gen {
                if let Some((conn, gen)) = self.connection(soft_end.min(now + timeo)).map_err(Error::Os)? {
                    sent_at = self.env.now_ns();
                    self.send(call, &conn, gen, who, sent_at + timeo)?;
                }
                continue;
            }
            if now >= sent_at + timeo { self.drop_conn(gen); continue; }
            self.env.wait(&call.ev, seen, (sent_at + timeo).min(soft_end).min(now + 5 * SEC));
        }
    }

    // ---- requests ----

    fn build(&self, xid: u32, cred: &Cred, sh: &Shape, seq: Option<(&[u8; 16], u32, u32, u32)>, f: &dyn Fn(&mut Ops)) -> Res<Vec<u8>> {
        let mut o = Ops { e: Enc::with_capacity(sh.send + 1024).ok_or(Error::NOMEM)?, n: 0 };
        rpc::call_header(&mut o.e, xid, cred, &self.cfg.machine);
        o.e.u32(0); // tag
        o.e.u32(2); // minor version
        let at = o.e.len();
        o.e.u32(0);
        if let Some((sid, seqno, slot, high)) = seq {
            let e = o.op(op::SEQUENCE);
            e.fixed(sid);
            e.u32(seqno);
            e.u32(slot);
            e.u32(high);
            e.bool(sh.cache);
        }
        f(&mut o);
        let n = o.n;
        o.e.patch(at, n);
        rpc::finish(&mut o.e);
        if o.e.failed() { return Err(Error::NOMEM); }
        Ok(o.e.buf)
    }
    fn reply_buf(sh: &Shape) -> Res<CallSt> {
        let cap = sh.reply + OVERHEAD;
        let mut reply = Vec::new();
        reply.try_reserve_exact(cap).map_err(|_| Error::NOMEM)?;
        Ok(CallSt { reply, cap, done: None, sent: 0, sent_at: 0, orphan: false })
    }

    /// A request outside a session (EXCHANGE_ID, CREATE_SESSION, DESTROY_*); one at a time by construction.
    fn control<T>(&self, who: Who, build: &dyn Fn(&mut Ops), parse: &dyn Fn(&mut Rd) -> Res<T>) -> Res<T> {
        let xid = { let mut s = self.st.lock(); s.xid = s.xid.wrapping_add(1); s.xid };
        let sh = Shape::ONCE;
        let req = self.build(xid, &Cred::ROOT, &sh, None, build)?;
        let call = Arc::new(Call { xid, sgen: 0, seq: 0, sid: [0; 16], req, m: Mutex::new(Self::reply_buf(&sh)?), ev: Event::new(), kind: Kind::Plain });
        self.st.lock().calls[CTL] = Some(call.clone());
        let r = self.exchange(&call, who);
        self.st.lock().calls[CTL] = None;
        r?;
        let (done, reply) = { let mut m = call.m.lock(); (m.done, core::mem::take(&mut m.reply)) };
        done.unwrap_or(Err(EIO)).map_err(Error::Os)?;
        parse(&mut Rd::new(&reply, xid)?)
    }

    fn acquire(&self, who: Who, end: u64) -> Res<(usize, u32, [u8; 16], u64, u32, u32)> {
        let start = self.env.now_ns();
        loop {
            let seen = self.chg.seq();
            {
                let mut s = self.st.lock();
                if let (Some(sid), true) = (s.sid, s.up || who != Who::User) {
                    let n = s.limit.clamp(1, s.nslots.max(1));
                    let range = if who != Who::User || n == 1 { 0..1 } else { 1..n };
                    let high = n as u32 - 1;
                    if let Some(i) = range.into_iter().find(|&i| !s.busy[i]) {
                        s.busy[i] = true;
                        s.xid = s.xid.wrapping_add(1);
                        return Ok((i, s.seq[i], sid, s.sgen, s.xid, high));
                    }
                }
            }
            self.give_up(who, start)?;
            let now = self.env.now_ns();
            if now >= end { return Err(Error::Os(ETIMEDOUT)); }
            self.env.wait(&self.chg, seen, end.min(now + 5 * SEC));
        }
    }

    /// Give slot `i` back; `used`: the server has consumed its sequence number.
    fn release(&self, i: usize, sgen: u64, used: bool) {
        {
            let mut s = self.st.lock();
            if s.sgen != sgen { return; }
            s.busy[i] = false;
            s.calls[i] = None;
            if used { s.seq[i] = s.seq[i].wrapping_add(1); }
        }
        signal(&*self.env, &self.chg);
    }

    fn ask(&self, sgen: u64, what: u32) {
        { let mut s = self.st.lock(); if sgen != 0 && s.sgen != sgen { return; } s.need |= what; s.up = false; }
        signal(&*self.env, &self.work);
    }

    /// Evaluate the SEQUENCE result of a complete reply and settle the slot. `None`: the server was not ready, send the same bytes again.
    fn settle<'a>(&self, i: usize, call: &Call, reply: &'a [u8]) -> Option<Once<Rd<'a>>> {
        let mut r = match Rd::new(reply, call.xid) {
            Ok(r) => r,
            Err(e) => { self.release(i, call.sgen, false); return Some(Once::Done(Err(e))); }
        };
        match r.op(op::SEQUENCE) {
            Ok(()) => {
                let f = (|| -> crate::xdr::D<_> {
                    let sid = r.d.fixed(16)?;
                    let v = [r.d.u32()?, r.d.u32()?, r.d.u32()?, r.d.u32()?, r.d.u32()?];
                    Ok((sid == call.sid && v[0] == call.seq && v[1] == i as u32, v[3], v[4]))
                })();
                let Ok((true, target, flags)) = f else {
                    self.ask(call.sgen, need::SESSION);
                    self.release(i, call.sgen, true);
                    return Some(Once::Done(Err(Error::IO)));
                };
                let now = self.env.now_ns();
                let lease = self.limits().lease_ns;
                let what = {
                    let mut s = self.st.lock();
                    if s.sgen == call.sgen {
                        s.renewed = now;
                        s.limit = (target as usize).saturating_add(1).clamp(2, MAX_SLOTS);
                    }
                    // The flag stays set until all revoked state is freed, so do not look on every reply.
                    if flags & seqf::RESTART_RECLAIM != 0 { need::RECLAIM } else if flags & seqf::REVOKED != 0 && now >= s.checked + lease / 3 { need::CHECK } else { 0 }
                };
                if what != 0 { self.ask(call.sgen, what); }
                self.release(i, call.sgen, true);
                Some(Once::Done(Ok(r)))
            }
            Err(Error::Nfs(st::DELAY)) => None,
            Err(Error::Nfs(st::RETRY_UNCACHED_REP)) => { self.release(i, call.sgen, true); Some(Once::Again) }
            Err(Error::Nfs(st::BADSESSION | st::DEADSESSION | st::CONN_NOT_BOUND | st::SEQ_MISORDERED | st::SEQ_FALSE_RETRY | st::BADSLOT | st::BAD_HIGH_SLOT)) => {
                self.ask(call.sgen, need::SESSION);
                self.release(i, call.sgen, false);
                Some(Once::Again)
            }
            Err(Error::Nfs(st::STALE_CLIENTID | st::EXPIRED)) => { self.ask(call.sgen, need::CLIENT); self.release(i, call.sgen, false); Some(Once::Again) }
            Err(e) => {
                // Unknown whether the number was used: only a new session is certain.
                self.ask(call.sgen, need::SESSION);
                self.release(i, call.sgen, false);
                Some(Once::Done(Err(e)))
            }
        }
    }

    fn once<T>(&self, who: Who, cred: &Cred, sh: &Shape, late: Option<Late>, end: u64, build: &dyn Fn(&mut Ops), parse: &dyn Fn(&mut Rd) -> Res<T>) -> Once<T> {
        let buf = match Self::reply_buf(sh) { Ok(b) => b, Err(e) => return Once::Done(Err(e)) };
        let (i, seq, sid, sgen, xid, high) = match self.acquire(who, end) { Ok(v) => v, Err(e) => return Once::Done(Err(e)) };
        let req = match self.build(xid, cred, sh, Some((&sid, seq, i as u32, high)), build) {
            Ok(r) => r,
            Err(e) => { self.release(i, sgen, false); return Once::Done(Err(e)); }
        };
        let call = Arc::new(Call { xid, sgen, seq, sid, req, m: Mutex::new(buf), ev: Event::new(), kind: match late { None => Kind::Plain, Some(Late::Open) => Kind::Open(*cred), Some(Late::Lock(l, o)) => Kind::Lock(l.clone(), o.clone()), Some(Late::Data(f)) => Kind::Data(*f) } });
        { let mut s = self.st.lock(); if s.sgen != sgen { return Once::Again; } s.calls[i] = Some(call.clone()); }
        self.stats.calls.fetch_add(1, Ordering::Relaxed);
        let (mut back, start) = (100 * MS, self.env.now_ns());
        loop {
            let r = self.exchange(&call, who).and_then(|live| {
                if !live { return Ok(None); }
                let (done, reply) = { let mut m = call.m.lock(); (m.done, core::mem::take(&mut m.reply)) };
                Ok(Some((done.unwrap_or(Err(EIO)), reply)))
            });
            let reply = match r {
                Err(e) => { self.orphan(&call, i); return Once::Done(Err(e)); }
                Ok(None) => return Once::Again,
                Ok(Some((Err(e), _))) => {
                    // A reply larger than anything legal: the slot's state is unknown.
                    self.ask(sgen, need::SESSION);
                    self.release(i, sgen, true);
                    return Once::Done(Err(Error::Os(e)));
                }
                Ok(Some((Ok(()), b))) => b,
            };
            match self.settle(i, &call, &reply) {
                Some(Once::Again) => return Once::Again,
                Some(Once::Done(Err(e))) => return Once::Done(Err(e)),
                Some(Once::Done(Ok(mut rd))) => return Once::Done(parse(&mut rd)),
                None => {
                    { let mut m = call.m.lock(); m.reply = reply; m.done = None; m.sent = 0; }
                    if let Err(e) = self.pause_in(who, back, start) { self.orphan(&call, i); return Once::Done(Err(e)); }
                    back = (back * 2).min(DELAY_MAX);
                }
            }
        }
    }

    /// The caller of `call` leaves; the state thread sees the request through, because its slot is usable again only with the reply.
    fn orphan(&self, call: &Arc<Call>, i: usize) {
        if let Kind::Lock(l, _) = &call.kind { l.late.fetch_add(1, Ordering::AcqRel); }
        call.m.lock().orphan = true;
        self.stats.late.fetch_add(1, Ordering::Relaxed);
        let ours = self.st.lock().calls[i].as_ref().is_some_and(|c| Arc::ptr_eq(c, call));
        if ours { signal(&*self.env, &self.work); }
    }

    /// Wait until no change of the data of `fh` whose caller has left ([`orphan`](Self::orphan)) can be sent again: it would undo a
    /// newer one that is sent now. The new one's caller waits as for its own request.
    pub(crate) fn settled(&self, fh: &FileHandle) -> Res<()> {
        let end = match self.cfg.soft { Some(n) => self.env.now_ns().saturating_add(self.cfg.timeo_ns.saturating_mul(n as u64 + 1)), None => u64::MAX };
        let start = self.env.now_ns();
        loop {
            let seen = self.chg.seq();
            if !self.st.lock().calls.iter().flatten().any(|c| matches!(&c.kind, Kind::Data(f) if f == fh) && c.m.lock().orphan) { return Ok(()); }
            self.give_up(Who::User, start)?;
            let now = self.env.now_ns();
            if now >= end { return Err(Error::Os(ETIMEDOUT)); }
            self.env.wait(&self.chg, seen, end.min(now + SEC));
        }
    }

    /// Run a COMPOUND until the server has an answer other than "later" or "no such session".
    pub(crate) fn run_as<T>(&self, who: Who, cred: &Cred, sh: Shape, late: Option<Late>, build: &dyn Fn(&mut Ops), parse: &dyn Fn(&mut Rd) -> Res<T>) -> Res<T> {
        let end = match self.cfg.soft { Some(n) if who == Who::User => self.env.now_ns().saturating_add(self.cfg.timeo_ns.saturating_mul(n as u64 + 1)), _ => u64::MAX };
        let (mut back, mut lost, start) = (100 * MS, 0, self.env.now_ns());
        // Not even begun: a request that nobody waits for would hold a slot.
        if who == Who::User && self.must_leave(start, true) { return Err(Error::Os(EINTR)); }
        loop {
            match self.once(who, cred, &sh, late, end, build, parse) {
                Once::Done(Err(Error::Nfs(st::DELAY | st::GRACE))) => {}
                Once::Done(r) => return r,
                Once::Again => {
                    // The state thread itself must not wait for the state thread.
                    if who != Who::User { return Err(Error::Nfs(st::BADSESSION)); }
                    lost += 1;
                    if lost < 3 { continue; }
                }
            }
            if self.env.now_ns() >= end { return Err(Error::Os(ETIMEDOUT)); }
            self.pause_in(who, back, start)?;
            back = (back * 2).min(DELAY_MAX);
        }
    }
    pub fn run<T>(&self, cred: &Cred, sh: Shape, build: &dyn Fn(&mut Ops), parse: &dyn Fn(&mut Rd) -> Res<T>) -> Res<T> {
        self.run_as(Who::User, cred, sh, None, build, parse)
    }

    /// Like `run` for a request that names open files (one or two): if the server lost an open, it is regained and the request repeated.
    pub fn run_open<T>(&self, os: &[&Open], sh: Shape, build: &dyn Fn(&mut Ops, &[Stateid; 2]), parse: &dyn Fn(&mut Rd) -> Res<T>) -> Res<T> {
        self.run_open_as(os, sh, None, build, parse)
    }
    /// [`run_open`](Self::run_open) of a request that changes the data of `os[0]`. The caller has [`settled`](Self::settled) before.
    pub(crate) fn run_data<T>(&self, os: &[&Open], sh: Shape, build: &dyn Fn(&mut Ops, &[Stateid; 2]), parse: &dyn Fn(&mut Rd) -> Res<T>) -> Res<T> {
        self.run_open_as(os, sh, Some(Late::Data(&os[0].fh)), build, parse)
    }
    fn run_open_as<T>(&self, os: &[&Open], sh: Shape, late: Option<Late>, build: &dyn Fn(&mut Ops, &[Stateid; 2]), parse: &dyn Fn(&mut Rd) -> Res<T>) -> Res<T> {
        let mut tries = 0;
        let end = match self.cfg.soft { Some(n) => self.env.now_ns().saturating_add(self.cfg.timeo_ns.saturating_mul(n as u64 + 1)), None => u64::MAX };
        loop {
            // The stateids must be those of the session the request finally runs in, so they are read while building.
            let used = [AtomicU32::new(0), AtomicU32::new(0)];
            for (o, u) in os.iter().zip(&used) { u.store(o.get()?.1, Ordering::Relaxed); }
            let r = self.run_as(Who::User, &os[0].cred, sh, late, &|b| {
                let mut sids = [Stateid::ANON; 2];
                for (i, o) in os.iter().take(2).enumerate() {
                    let m = o.m.lock();
                    sids[i] = m.sid.latest();
                    used[i].store(m.gen, Ordering::Relaxed);
                }
                build(b, &sids)
            }, parse);
            match r {
                Err(e) if e.is_state() && tries < 5 => {
                    tries += 1;
                    for (o, u) in os.iter().zip(&used) { self.regain(o, u.load(Ordering::Relaxed), end)?; }
                }
                r => return r,
            }
        }
    }

    fn regain(&self, o: &Open, used: u32, end: u64) -> Res<()> {
        let start = self.env.now_ns();
        loop {
            let seen = self.chg.seq();
            {
                let mut m = o.m.lock();
                // (A closed one is not regained.)
                if m.dead || m.closed { return Err(Error::IO); }
                if m.gen != used { return Ok(()); }
                m.suspect = true;
            }
            self.ask(0, need::CHECK);
            self.give_up(Who::User, start)?;
            let now = self.env.now_ns();
            if now >= end { return Err(Error::Os(ETIMEDOUT)); }
            self.env.wait(&self.chg, seen, end.min(now + SEC));
        }
    }

    // ---- open and close ----

    fn enc_open(&self, b: &mut Ops, owner: u64, access: u32, how: &dyn Fn(&mut Enc)) {
        let clid = self.st.lock().clientid;
        let e = b.op(op::OPEN);
        e.u32(0); // seqid, unused with sessions
        e.u32(access | WANT_NO_DELEG);
        e.u32(0); // deny nothing
        e.u64(clid);
        e.opaque(&owner.to_be_bytes());
        how(e);
    }

    /// OPEN with `target` as the current file handle; `how` encodes `openflag4` and `open_claim4`.
    pub(crate) fn open_with(&self, cred: &Cred, target: &FileHandle, access: u32, how: &dyn Fn(&mut Enc)) -> Res<Opened> {
        // Closes nobody waited for: who opens more files helps with them, so that they do not pile up.
        let late = { let mut s = self.st.lock(); if s.late.len() >= 64 { s.late.pop() } else { None } };
        if let Some(l) = late { if !self.send_close(Who::User, &l) { self.close_later(l); } }
        // Room for the entry first, so nothing can fail once the server has opened the file.
        self.reserve_open()?;
        let owner = self.owners.fetch_add(1, Ordering::Relaxed);
        let (r, fh, attrs) = self.run_as(Who::User, cred, Shape::ONCE, Some(Late::Open), &|b| {
            b.putfh(target);
            self.enc_open(b, owner, access, how);
            b.op(op::GETFH);
            b.getattr(&crate::attr::STAT);
        }, &|r| {
            r.op(op::PUTFH)?;
            let o = dec_open(r)?;
            let fh = match r.getfh() {
                Ok(fh) => fh,
                Err(e) => { self.close_later(Unclosed { fh: *target, sid: o.sid, cred: *cred }); return Err(match e { Error::Nfs(st::DELAY | st::GRACE) => Error::IO, e => e }); }
            };
            Ok((o, fh, r.getattr().ok().filter(Attrs::usable)))
        })?;
        if let Some(d) = r.deleg { self.return_deleg(Who::User, cred, &fh, &d); }
        let open = Arc::new(Open { fh, access, cred: *cred, owner, m: Mutex::new(OpenSt { sid: r.sid, lock: None, gen: 0, suspect: false, closed: false, dead: false }) });
        if !self.add_open(&open) {
            self.close(&open);
            return Err(Error::NOMEM);
        }
        Ok(Opened { open, cinfo: r.cinfo, fh, attrs, keeps_unlinked: r.rflags & RESULT_PRESERVE_UNLINKED != 0 })
    }

    /// Make sure `opens` has a free place; the memory is allocated without the lock.
    fn reserve_open(&self) -> Res<()> {
        loop {
            let want = { let s = self.st.lock(); if s.opens.capacity() > s.opens.len() { return Ok(()); } s.opens.len() * 2 + 16 };
            let mut v: Vec<Arc<Open>> = Vec::new();
            v.try_reserve_exact(want).map_err(|_| Error::NOMEM)?;
            let mut s = self.st.lock();
            if s.opens.len() < want { v.append(&mut s.opens); core::mem::swap(&mut s.opens, &mut v); }
            drop(s);
        }
    }
    fn add_open(&self, o: &Arc<Open>) -> bool {
        for _ in 0..8 {
            { let mut s = self.st.lock(); if s.opens.len() < s.opens.capacity() { s.opens.push(o.clone()); return true; } }
            if self.reserve_open().is_err() { return false; }
        }
        false
    }

    fn return_deleg(&self, who: Who, cred: &Cred, fh: &FileHandle, sid: &Stateid) {
        let _ = self.run_as(who, cred, Shape::ONCE, None, &|b| { b.putfh(fh); sid.enc(b.op(op::DELEGRETURN)); }, &|r| { r.op(op::PUTFH)?; r.op(op::DELEGRETURN) });
    }

    /// Close without waiting, as Linux does: the state thread sends it.
    pub fn close_soon(&self, o: &Arc<Open>) { self.close_how(o, false); }
    /// Close; a task that may not wait leaves the work to the state thread. Closing cannot fail for the user.
    pub fn close(&self, o: &Arc<Open>) { self.close_how(o, !self.env.killed()) }
    fn close_how(&self, o: &Arc<Open>, wait: bool) {
        { let mut s = self.st.lock(); if let Some(i) = s.opens.iter().position(|x| Arc::ptr_eq(x, o)) { s.opens.swap_remove(i); } }
        let sid = { let mut m = o.m.lock(); m.closed = true; if m.dead { return; } m.sid.latest() };
        let l = Unclosed { fh: o.fh, sid, cred: o.cred };
        if !wait || !self.send_close(Who::User, &l) { self.close_later(l); }
    }
    /// False: the server did not get it, or may not have.
    fn send_close(&self, who: Who, l: &Unclosed) -> bool {
        let r = self.run_as(who, &l.cred, Shape::ONCE, None, &|b| { b.putfh(&l.fh); let e = b.op(op::CLOSE); e.u32(0); l.sid.enc(e); }, &|r| { r.op(op::PUTFH)?; r.op(op::CLOSE) });
        !matches!(r, Err(e) if transient(e))
    }
    fn close_later(&self, l: Unclosed) {
        { let mut s = self.st.lock(); if s.late.try_reserve(1).is_ok() { s.late.push(l); } }
        signal(&*self.env, &self.work);
    }

    /// Open files known to the client (tests, statistics).
    pub fn open_count(&self) -> usize { self.st.lock().opens.len() }

    // ---- state thread ----

    fn state_loop(&self) {
        let mut back = 100 * MS;
        loop {
            let seen = self.work.seq();
            let (stop, need, renewed) = { let s = self.st.lock(); (s.stop, s.need, s.renewed) };
            if stop != 0 { break; }
            if need != 0 {
                self.stats.recoveries.fetch_add(1, Ordering::Relaxed);
                match self.recover(need) {
                    Ok(()) => {
                        back = 100 * MS;
                        { let mut s = self.st.lock(); s.need &= !need; s.up = s.need == 0; }
                        signal(&*self.env, &self.chg);
                    }
                    Err(_) => {
                        // Whoever waits must see `dead` or give up by its own rules in the meantime.
                        signal(&*self.env, &self.chg);
                        if self.pause(Who::State, back).is_err() { break; }
                        back = (back * 2).min(DELAY_MAX);
                    }
                }
                continue;
            }
            let orphans = self.finish_orphans();
            while let Some(l) = { let mut s = self.st.lock(); if s.need == 0 { s.late.pop() } else { None } } {
                if !self.send_close(Who::State, &l) {
                    // Not delivered: again after the recovery, or by `stop`.
                    { let mut s = self.st.lock(); if s.late.try_reserve(1).is_ok() { s.late.push(l); } }
                    let _ = self.pause(Who::State, 100 * MS);
                    break;
                }
            }
            let now = self.env.now_ns();
            let third = (self.limits().lease_ns / 3).max(SEC);
            if now >= renewed + third {
                // On failure `need` is set or the server is unreachable; either way the next round goes on.
                if self.run_as(Who::State, &Cred::ROOT, Shape::READ, None, &|_| {}, &|_| Ok(())).is_err() && self.pause(Who::State, back).is_err() { break; }
                continue;
            }
            if self.st.lock().need == 0 { self.env.wait(&self.work, seen, if orphans { now + SEC } else { renewed + third }); }
        }
        self.state_runs.store(false, Ordering::Release);
        signal(&*self.env, &self.chg);
    }

    /// See abandoned requests through. True if some are still open.
    fn finish_orphans(&self) -> bool {
        let mut some = false;
        for i in 0..MAX_SLOTS {
            let Some(c) = self.st.lock().calls[i].clone() else { continue };
            let (done, sent, sent_at, reply) = {
                let mut m = c.m.lock();
                if !m.orphan { continue; }
                (m.done, m.sent, m.sent_at, if m.done.is_some() { core::mem::take(&mut m.reply) } else { Vec::new() })
            };
            match done {
                Some(Ok(())) => match self.settle(i, &c, &reply) {
                    None => { let mut m = c.m.lock(); m.reply = reply; m.done = None; m.sent = 0; some = true; }
                    Some(Once::Done(Ok(mut r))) => match &c.kind {
                        Kind::Plain | Kind::Data(_) => {}
                        Kind::Open(cred) => {
                            // The file was opened for a caller that is gone: close it again.
                            let o = (|| { r.op(op::PUTFH)?; let o = dec_open(&mut r)?; Ok::<_, Error>((o, r.getfh()?)) })();
                            if let Ok((o, fh)) = o { self.close_later(Unclosed { fh, sid: o.sid, cred: *cred }); }
                        }
                        // The unlock needs the state of the lock.
                        Kind::Lock(_, o) => if let Ok(sid) = (|| { r.op(op::PUTFH)?; r.op(op::LOCK)?; r.stateid() })() { o.m.lock().lock = Some(sid.latest()); },
                    },
                    _ => {}
                },
                Some(Err(_)) => { self.ask(c.sgen, need::SESSION); self.release(i, c.sgen, true); }
                None => {
                    some = true;
                    let gen = { let s = self.st.lock(); if s.conn.is_some() { s.gen } else { 0 } };
                    if gen == 0 || sent != gen {
                        let end = self.env.now_ns() + self.cfg.timeo_ns;
                        if let Ok(Some((conn, gen))) = self.connection(end) { let _ = self.send(&c, &conn, gen, Who::State, end); }
                    } else if self.env.now_ns() >= sent_at + self.cfg.timeo_ns {
                        self.drop_conn(gen); // as `exchange` does: only a new connection allows to send it again
                    }
                }
            }
        }
        some
    }

    fn exchange_id(&self, who: Who) -> Res<bool> {
        let (clid, seq, flags) = self.control(who, &|b| {
            let e = b.op(op::EXCHANGE_ID);
            e.fixed(&self.cfg.verifier);
            e.opaque(&self.cfg.owner);
            e.u32(0x10000); // USE_NON_PNFS
            e.u32(0); // SP4_NONE
            e.u32(0); // no implementation id
        }, &|r| {
            r.op(op::EXCHANGE_ID)?;
            let v = (r.d.u64()?, r.d.u32()?, r.d.u32()?);
            if r.d.u32()? != 0 { return Err(Error::IO); }
            Ok(v)
        })?;
        let mut s = self.st.lock();
        let fresh = s.clientid != clid || flags & 0x8000_0000 == 0;
        s.clientid = clid;
        s.cs_seq = seq;
        Ok(fresh)
    }

    fn create_session(&self, who: Who) -> Res<()> {
        let (clid, seq) = { let s = self.st.lock(); (s.clientid, s.cs_seq) };
        let (want_r, want_w) = (self.cfg.rsize as usize, self.cfg.wsize as usize);
        let (sid, fore) = self.control(who, &|b| {
            let e = b.op(op::CREATE_SESSION);
            e.u64(clid);
            e.u32(seq);
            e.u32(0);
            for v in [0, (want_w + OVERHEAD) as u32, (want_r + OVERHEAD) as u32, OVERHEAD as u32, 16, MAX_SLOTS as u32, 0] { e.u32(v); }
            for v in [0, 4096, 4096, 0, 2, 1, 0] { e.u32(v); } // the unused back channel; servers refuse smaller numbers
            e.u32(0x4000_0000); // callback program
            for v in [1, 1, 0] { e.u32(v); } // one AUTH_SYS entry
            e.opaque(&self.cfg.machine[..self.cfg.machine.len().min(255)]);
            for v in [0, 0, 0] { e.u32(v); }
        }, &|r| {
            r.op(op::CREATE_SESSION)?;
            let sid: [u8; 16] = r.d.fixed(16)?.try_into().map_err(|_| Error::IO)?;
            r.d.u32()?;
            r.d.u32()?;
            let mut f = [0u32; 6];
            for v in f.iter_mut() { *v = r.d.u32()?; }
            Ok((sid, f))
        })?;
        let [_, maxreq, maxresp, _, maxops, maxslots] = fore;
        let (req, resp) = ((maxreq as usize).saturating_sub(OVERHEAD), (maxresp as usize).saturating_sub(OVERHEAD));
        if req < 4096 || resp < 4096 || maxops < 8 || maxslots == 0 { return Err(Error::IO); }
        self.set_limits(|l| {
            // A later session may be smaller; it never grows beyond what the mount was told.
            let cut = |old: u32, new: usize, opt: usize| { let n = new.min(opt) as u32 & !4095; if old == 0 { n } else { old.min(n) } };
            l.rsize = cut(l.rsize, resp, want_r);
            l.wsize = cut(l.wsize, req, want_w);
        });
        let old: Vec<Option<Arc<Call>>> = {
            let mut fresh = Vec::new();
            fresh.try_reserve_exact(MAX_SLOTS + 1).map_err(|_| Error::NOMEM)?;
            fresh.resize_with(MAX_SLOTS + 1, || None);
            let mut s = self.st.lock();
            s.sid = Some(sid);
            s.sgen += 1;
            s.cs_seq = seq.wrapping_add(1);
            s.nslots = (maxslots as usize).min(MAX_SLOTS);
            s.limit = s.nslots;
            s.busy = [false; MAX_SLOTS];
            s.seq = [1; MAX_SLOTS];
            core::mem::replace(&mut s.calls, fresh)
        };
        for c in old.iter().flatten() { signal(&*self.env, &c.ev); }
        signal(&*self.env, &self.chg);
        Ok(())
    }

    fn reclaim_complete(&self, who: Who) -> Res<()> {
        match self.run_as(who, &Cred::ROOT, Shape::ONCE, None, &|b| b.op(op::RECLAIM_COMPLETE).bool(false), &|r| r.op(op::RECLAIM_COMPLETE)) {
            Err(Error::Nfs(st::COMPLETE_ALREADY)) => Ok(()),
            r => r,
        }
    }

    /// Client ID and session from nothing (mount).
    fn establish(&self, who: Who) -> Res<()> {
        self.exchange_id(who)?;
        let mut back = 100 * MS;
        loop {
            match self.create_session(who) {
                Err(Error::Nfs(st::DELAY)) => { self.pause(who, back)?; back = (back * 2).min(DELAY_MAX); }
                r => { r?; break; }
            }
        }
        self.reclaim_complete(who)
    }

    fn recover(&self, what: u32) -> Res<()> {
        let who = Who::State;
        let mut fresh = what & need::RECLAIM != 0;
        if what & (need::SESSION | need::CLIENT) != 0 {
            let known = what & need::CLIENT == 0;
            let r = if known { self.create_session(who) } else { Err(Error::Nfs(st::STALE_CLIENTID)) };
            match r {
                Err(Error::Nfs(st::STALE_CLIENTID | st::SEQ_MISORDERED | st::EXPIRED)) => {
                    // Remember that all opens must be regained, also if the next steps have to be repeated.
                    if self.exchange_id(who)? { self.st.lock().need |= need::RECLAIM; fresh = true; }
                    self.create_session(who)?;
                }
                r => r?,
            }
        }
        let opens: Vec<Arc<Open>> = { let n = self.st.lock().opens.len(); let mut v = Vec::new(); v.try_reserve_exact(n + 16).map_err(|_| Error::NOMEM)?;
            let s = self.st.lock(); if s.opens.len() > v.capacity() { return Err(Error::NOMEM); } v.extend(s.opens.iter().cloned()); v };
        if fresh {
            let mut refused = Vec::new();
            for o in &opens {
                match self.reopen(o, true) {
                    Ok(()) => {}
                    Err(e) if transient(e) => return Err(e),
                    Err(_) => { refused.try_reserve(1).map_err(|_| Error::NOMEM)?; refused.push(o.clone()); }
                }
            }
            self.reclaim_locks(&refused)?;
            self.reclaim_complete(who)?;
            for o in &refused { self.reopen_or_bury(o)?; }
            self.st.lock().need &= !need::RECLAIM;
        }
        if what & need::CHECK != 0 {
            for o in &opens {
                let (sid, lock, suspect) = { let m = o.m.lock(); if m.dead || m.closed { continue; } (m.sid, m.lock, m.suspect) };
                let good = |sid: Stateid| -> Res<bool> {
                    let r = self.run_as(who, &Cred::ROOT, Shape::READ, None, &|b| { let e = b.op(op::TEST_STATEID); e.u32(1); sid.enc(e); }, &|r| {
                        r.op(op::TEST_STATEID)?;
                        if r.d.u32()? != 1 { return Err(Error::IO); }
                        Ok(r.d.u32()?)
                    })?;
                    Ok(r == st::OK || r == st::OLD_STATEID)
                };
                let free = |sid: Stateid| { let _ = self.run_as(who, &Cred::ROOT, Shape::ONCE, None, &|b| sid.enc(b.op(op::FREE_STATEID)), &|r| r.op(op::FREE_STATEID)); };
                let bad = suspect || !good(sid)?;
                if let Some(l) = lock {
                    if bad || !good(l)? {
                        free(l);
                        self.lose_locks_of(o)?;
                        o.m.lock().lock = None;
                    }
                }
                if !bad { continue; }
                free(sid);
                self.reopen_or_bury(o)?;
            }
            let now = self.env.now_ns();
            self.st.lock().checked = now;
        }
        Ok(())
    }

    /// Open again by file handle: as a reclaim (`previous`) or as a new open of the same file.
    fn reopen(&self, o: &Arc<Open>, previous: bool) -> Res<()> {
        { let m = o.m.lock(); if m.dead || m.closed { return Ok(()); } }
        let r = self.run_as(Who::State, &o.cred, Shape::ONCE, None, &|b| {
            b.putfh(&o.fh);
            self.enc_open(b, o.owner, o.access, &|e| { e.u32(0); if previous { e.u32(1); e.u32(0); } else { e.u32(4); } });
        }, &|r| { r.op(op::PUTFH)?; dec_open(r) })?;
        if let Some(d) = r.deleg { self.return_deleg(Who::State, &o.cred, &o.fh, &d); }
        let closed = { let mut m = o.m.lock(); if previous || m.sid.other != r.sid.other { m.lock = None; } m.sid = r.sid; m.gen = m.gen.wrapping_add(1); m.suspect = false; m.closed };
        if closed { self.close_later(Unclosed { fh: o.fh, sid: r.sid, cred: o.cred }); }
        Ok(())
    }
    fn reopen_or_bury(&self, o: &Arc<Open>) -> Res<()> {
        match self.reopen(o, false) {
            Err(e) if transient(e) => Err(e),
            Err(_) => { o.m.lock().dead = true; self.env.log("nfs: an open file could not be regained from the server"); Ok(()) }
            Ok(()) => Ok(()),
        }
    }
}
