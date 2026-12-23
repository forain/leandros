//! Two more netlink protocols, by message: NETLINK_GENERIC with the controller
//! (`nlctrl`) that tells the number of a family by its name, and
//! NETLINK_SOCK_DIAG, which lists sockets for `ss`. What there is to list
//! comes from the caller, so the host tests run this file as it is.
//!
//! The only generic family is the controller itself; a family is added by an
//! entry in [`FAMILIES`] and an arm in [`generic`]. As on Linux, a tool that
//! asks for one that is not there gets ENOENT and takes its other way
//! (`ethtool` the ioctl).
//!
//! Socket diagnosis: TCP, UDP, raw ICMP and AF_UNIX sockets of the namespace
//! the netlink socket belongs to, as a dump or one by its addresses (AF_UNIX:
//! its inode). The filter program of a request (`INET_DIAG_REQ_BYTECODE`) is
//! not run; `ss` filters what it is told once more. Closing a foreign socket
//! (`SOCK_DESTROY`) is EOPNOTSUPP.

use alloc::vec::Vec;

pub const NETLINK_SOCK_DIAG: usize = 4;
pub const NETLINK_GENERIC: usize = 16;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP: u16 = 0x300;
const NESTED: u16 = 0x8000;

const ENOENT: i32 = 2;
const EBUSY: i32 = 16;
const EINVAL: i32 = 22;
const EOPNOTSUPP: i32 = 95;
const ESTALE: i32 = 116;

/// No memory for the answer (ENOBUFS).
#[derive(Debug, PartialEq, Eq)]
pub struct NoMem;
type Res<T> = Result<T, NoMem>;

/// Size of one reply datagram, and the most one message takes.
const DGRAM: usize = 8192;
const MSG_MAX: usize = 512;
/// Memory for the replies of one send after which a further request in it is EBUSY; twice that and the send fails.
const MAX_REPLY: usize = 1 << 20;
/// Requests of one send that are looked up among the sockets; the rest is EBUSY.
const MAX_LOOKS: usize = 64;

/// The replies. Memory is taken a datagram at a time, so no message can run out of it in the middle; `bytes` counts it.
struct Reply { done: Vec<Vec<u8>>, cur: Vec<u8>, bytes: usize, pid: u32 }

impl Reply {
    /// Begin a message; `end` completes it.
    fn begin(&mut self, ty: u16, flags: u16, seq: u32) -> Res<usize> {
        let need = if ty == NLMSG_ERROR { 64 } else { MSG_MAX };
        if self.cur.capacity() - self.cur.len() < need {
            self.cut()?;
            let n = if flags & NLM_F_MULTI != 0 { DGRAM } else { need };
            self.cur.try_reserve_exact(n).map_err(|_| NoMem)?;
            self.bytes += n;
        }
        let at = self.cur.len();
        self.put(&0u32.to_ne_bytes());
        self.put(&ty.to_ne_bytes());
        self.put(&flags.to_ne_bytes());
        self.put(&seq.to_ne_bytes());
        let pid = self.pid;
        self.put(&pid.to_ne_bytes());
        Ok(at)
    }
    fn put(&mut self, b: &[u8]) { self.cur.extend_from_slice(b); }
    fn pad(&mut self) { while self.cur.len() % 4 != 0 { self.cur.push(0); } }
    fn attr(&mut self, ty: u16, b: &[u8]) {
        self.put(&(4 + b.len() as u16).to_ne_bytes());
        self.put(&ty.to_ne_bytes());
        self.put(b);
        self.pad();
    }
    /// An attribute that holds others, up to the `close` with its place.
    fn open(&mut self, ty: u16) -> usize { let at = self.cur.len(); self.attr(ty | NESTED, &[]); at }
    fn close(&mut self, at: usize) {
        let n = (self.cur.len() - at) as u16;
        self.cur[at..at + 2].copy_from_slice(&n.to_ne_bytes());
    }
    fn end(&mut self, at: usize) {
        self.pad();
        let n = self.cur.len() - at;
        debug_assert!(n <= MSG_MAX);
        self.cur[at..at + 4].copy_from_slice(&(n as u32).to_ne_bytes());
    }
    /// What follows goes into another datagram.
    fn cut(&mut self) -> Res<()> {
        if self.cur.is_empty() { return Ok(()); }
        self.done.try_reserve(1).map_err(|_| NoMem)?;
        self.done.push(core::mem::take(&mut self.cur));
        Ok(())
    }
    /// NLMSG_ERROR about the request `req`; 0 is an acknowledgement.
    fn error(&mut self, errno: i32, req: &[u8]) -> Res<()> {
        let at = self.begin(NLMSG_ERROR, 0, rd32(req, 8))?;
        self.put(&(-errno).to_ne_bytes());
        self.put(&req[..16]);
        self.end(at);
        self.cut()
    }
    fn finished(&mut self, seq: u32) -> Res<()> {
        let at = self.begin(NLMSG_DONE, NLM_F_MULTI, seq)?;
        self.put(&0u32.to_ne_bytes());
        self.end(at);
        self.cut()
    }
}

fn rd16(b: &[u8], o: usize) -> u16 { u16::from_ne_bytes([b[o], b[o + 1]]) }
fn rd32(b: &[u8], o: usize) -> u32 { u32::from_ne_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

/// The attribute `ty` of the list `b`.
fn find(b: &[u8], ty: u16) -> Option<&[u8]> {
    let mut o = 0;
    while o + 4 <= b.len() {
        let l = rd16(b, o) as usize;
        if l < 4 || o + l > b.len() { break; }
        if rd16(b, o + 2) & 0x3fff == ty { return Some(&b[o + 4..o + l]); }
        o += (l + 3) & !3;
    }
    None
}

/// Answer each request of `data`: `one` gets the message and whether it asks for a dump, and says the error or None.
fn answer(data: &[u8], pid: u32, mut one: impl FnMut(&mut Reply, &[u8], bool) -> Res<Option<i32>>) -> Res<Vec<Vec<u8>>> {
    let mut r = Reply { done: Vec::new(), cur: Vec::new(), bytes: 0, pid };
    let mut off = 0;
    while off + 16 <= data.len() {
        let len = rd32(data, off) as usize;
        if len < 16 || len > data.len() - off { break; }
        let msg = &data[off..off + len];
        off += (len + 3) & !3;
        let (ty, flags) = (rd16(msg, 4), rd16(msg, 6));
        // Control messages and what is no request are ignored, as in Linux.
        if ty < 16 || flags & NLM_F_REQUEST == 0 { continue; }
        let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
        if r.bytes > 2 * MAX_REPLY { return Err(NoMem); }
        let e = if r.bytes > MAX_REPLY { Some(EBUSY) } else { one(&mut r, msg, dump)? };
        match e {
            Some(e) => r.error(e, msg)?,
            None if dump => r.finished(rd32(msg, 8))?,
            None if flags & NLM_F_ACK != 0 => r.error(0, msg)?,
            None => r.cut()?,
        }
    }
    r.cut()?;
    Ok(r.done)
}

// ── generic netlink ──────────────────────────────────────────────────────────

const GENL_ID_CTRL: u16 = 16;
const CTRL_CMD_NEWFAMILY: u8 = 1;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

struct Family {
    id: u16, name: &'static [u8], version: u32, hdrsize: u32, maxattr: u32,
    /// Command and GENL_* flags.
    ops: &'static [(u32, u32)],
    /// Multicast groups by name and number.
    groups: &'static [(&'static [u8], u32)],
}

/// Names end with a zero byte.
static FAMILIES: [Family; 1] = [
    Family { id: GENL_ID_CTRL, name: b"nlctrl\0", version: 2, hdrsize: 0, maxattr: 10,
             ops: &[(CTRL_CMD_GETFAMILY as u32, 0xe)], groups: &[(b"notify\0", 16)] },
];

fn family_msg(r: &mut Reply, f: &Family, flags: u16, seq: u32) -> Res<()> {
    let at = r.begin(GENL_ID_CTRL, flags, seq)?;
    r.put(&[CTRL_CMD_NEWFAMILY, 2, 0, 0]);
    r.attr(CTRL_ATTR_FAMILY_NAME, f.name);
    r.attr(CTRL_ATTR_FAMILY_ID, &f.id.to_ne_bytes());
    for (t, v) in [(3, f.version), (4, f.hdrsize), (5, f.maxattr)] { r.attr(t, &v.to_ne_bytes()); }
    let list = r.open(6);
    for (n, (cmd, fl)) in f.ops.iter().enumerate() {
        let op = r.open(n as u16 + 1);
        r.attr(1, &cmd.to_ne_bytes());
        r.attr(2, &fl.to_ne_bytes());
        r.close(op);
    }
    r.close(list);
    let list = r.open(7);
    for (n, (name, id)) in f.groups.iter().enumerate() {
        let g = r.open(n as u16 + 1);
        r.attr(2, &id.to_ne_bytes());
        r.attr(1, name);
        r.close(g);
    }
    r.close(list);
    r.end(at);
    Ok(())
}

/// Requests on a NETLINK_GENERIC socket with port `pid`: the reply datagrams.
pub fn generic(data: &[u8], pid: u32) -> Res<Vec<Vec<u8>>> {
    answer(data, pid, |r, msg, dump| {
        if !FAMILIES.iter().any(|f| f.id == rd16(msg, 4)) { return Ok(Some(ENOENT)); }
        if msg.len() < 20 { return Ok(Some(EINVAL)); }
        if msg[16] != CTRL_CMD_GETFAMILY { return Ok(Some(EOPNOTSUPP)); }
        let seq = rd32(msg, 8);
        if dump {
            for f in &FAMILIES { family_msg(r, f, NLM_F_MULTI, seq)?; }
            return Ok(None);
        }
        let hit = if let Some(id) = find(&msg[20..], CTRL_ATTR_FAMILY_ID) {
            if id.len() < 2 { return Ok(Some(EINVAL)); }
            FAMILIES.iter().find(|f| f.id == rd16(id, 0))
        } else if let Some(name) = find(&msg[20..], CTRL_ATTR_FAMILY_NAME) {
            let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            FAMILIES.iter().find(|f| f.name[..f.name.len() - 1] == name[..n])
        } else { return Ok(Some(EINVAL)) };
        match hit { Some(f) => family_msg(r, f, 0, seq).map(|_| None), None => Ok(Some(ENOENT)) }
    })
}

// ── socket diagnosis ─────────────────────────────────────────────────────────

const SOCK_DIAG_BY_FAMILY: u16 = 20;
const SOCK_DESTROY: u16 = 21;
const AF_UNIX: u8 = 1;
const AF_INET: u8 = 2;
const AF_INET6: u8 = 10;
const LISTEN: u8 = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Proto { Tcp, Udp, Raw }

/// An IPv4 or IPv6 socket. IPv4 addresses are mapped into IPv6 ones; `st` is Linux's TCP_* number.
#[derive(Clone, Copy)]
pub struct InetRow {
    pub local: ([u8; 16], u16), pub remote: ([u8; 16], u16), pub st: u8,
    pub txq: usize, pub rxq: usize, pub uid: u32, pub inode: u32,
}

/// An AF_UNIX socket. `ty`: SOCK_*; `name`: what it is bound to, a path or a zero byte and an abstract name.
pub struct UnixRow { pub ty: u8, pub st: u8, pub inode: u32, pub uid: u32, pub name: Vec<u8> }

/// Where the sockets come from; None without memory for the list, or when the asking process is killed.
pub trait Sockets {
    fn inet(&self, proto: Proto, v6: bool) -> Option<Vec<InetRow>>;
    fn unix(&self) -> Option<Vec<UnixRow>>;
    /// The asking process is killed: no use to go on.
    fn stop(&self) -> bool { false }
}

/// The sockets for the requests of one send: each list is made once, when it is first asked for.
struct Lists<'a> { from: &'a dyn Sockets, inet: [[Option<Vec<InetRow>>; 2]; 3], unix: Option<Vec<UnixRow>>, looks: usize }

impl Lists<'_> {
    /// One more request; false when there were enough.
    fn look(&mut self) -> Res<bool> {
        if self.from.stop() { return Err(NoMem); }
        self.looks += 1;
        Ok(self.looks <= MAX_LOOKS)
    }
    fn inet(&mut self, proto: Proto, v6: bool) -> Res<&[InetRow]> {
        let l = &mut self.inet[proto as usize][v6 as usize];
        if l.is_none() { *l = Some(self.from.inet(proto, v6).ok_or(NoMem)?); }
        Ok(l.as_deref().unwrap_or(&[]))
    }
    fn unix(&mut self) -> Res<&[UnixRow]> {
        if self.unix.is_none() { self.unix = Some(self.from.unix().ok_or(NoMem)?); }
        Ok(self.unix.as_deref().unwrap_or(&[]))
    }
}

/// Keep of the entries with the same `id` the one with the lowest place (`key` gives both); id 0 is none. The order is lost.
pub fn once<T>(v: &mut Vec<T>, key: impl Fn(&T) -> (u32, u32)) {
    v.sort_unstable_by_key(|x| key(x));
    v.dedup_by(|a, b| key(a).0 != 0 && key(a).0 == key(b).0);
}

/// The cookie of a request fits the socket (both words set: it asks for none).
fn cookie_ok(c: &[u8], inode: u32) -> bool { c[..8] == [0xff; 8] || (rd32(c, 0), rd32(c, 4)) == (inode, 0) }

fn inet_msg(r: &mut Reply, s: &InetRow, v6: bool, flags: u16, seq: u32) -> Res<()> {
    let at = r.begin(SOCK_DIAG_BY_FAMILY, flags, seq)?;
    r.put(&[if v6 { AF_INET6 } else { AF_INET }, s.st, 0, 0]);
    r.put(&s.local.1.to_be_bytes());
    r.put(&s.remote.1.to_be_bytes());
    for a in [&s.local.0, &s.remote.0] {
        if v6 { r.put(a); } else { r.put(&a[12..]); r.put(&[0; 12]); }
    }
    // No interface; the cookie; no timer.
    for v in [0, s.inode, 0, 0, s.rxq as u32, s.txq as u32, s.uid, s.inode] { r.put(&v.to_ne_bytes()); }
    r.end(at);
    Ok(())
}

fn inet(r: &mut Reply, msg: &[u8], dump: bool, from: &mut Lists) -> Res<Option<i32>> {
    // struct inet_diag_req_v2: family, protocol, extensions, pad, states, then the socket's id.
    if msg.len() < 16 + 56 { return Ok(Some(EINVAL)); }
    let q = &msg[16..];
    let v6 = q[0] == AF_INET6;
    let proto = match q[1] { 6 => Proto::Tcp, 17 => Proto::Udp, 255 => Proto::Raw, _ => return Ok(Some(ENOENT)) };
    let (states, id, seq) = (rd32(q, 4), &q[8..56], rd32(msg, 8));
    if !from.look()? { return Ok(Some(EBUSY)); }
    let rows = from.inet(proto, v6)?;
    let port = |o: usize| u16::from_be_bytes([id[o], id[o + 1]]);
    if dump {
        // A port that is given is asked for.
        let (sport, dport) = (port(0), port(2));
        for s in rows.iter().filter(|s| states >> s.st & 1 != 0 && (sport == 0 || s.local.1 == sport) && (dport == 0 || s.remote.1 == dport)) {
            inet_msg(r, s, v6, NLM_F_MULTI, seq)?;
        }
        return Ok(None);
    }
    let addr = |o: usize| {
        let mut a = [0u8; 16];
        if v6 { a.copy_from_slice(&id[o..o + 16]); } else { a[10..12].fill(0xff); a[12..].copy_from_slice(&id[o..o + 4]); }
        a
    };
    let (local, remote) = ((addr(4), port(0)), (addr(20), port(2)));
    let any = |a: &[u8; 16]| *a == [0; 16] || (a[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] && a[12..] == [0; 4]);
    let hit = rows.iter().find(|s| s.local == local && s.remote == remote)
        .or_else(|| rows.iter().find(|s| (s.st == LISTEN || s.remote.1 == 0) && s.local.1 == local.1 && (s.local.0 == local.0 || any(&s.local.0))));
    match hit {
        None => Ok(Some(ENOENT)),
        Some(s) if !cookie_ok(&id[40..], s.inode) => Ok(Some(ESTALE)),
        Some(s) => inet_msg(r, s, v6, 0, seq).map(|_| None),
    }
}

fn unix_msg(r: &mut Reply, s: &UnixRow, show: u32, flags: u16, seq: u32) -> Res<()> {
    let at = r.begin(SOCK_DIAG_BY_FAMILY, flags, seq)?;
    r.put(&[AF_UNIX, s.ty, s.st, 0]);
    for v in [s.inode, s.inode, 0] { r.put(&v.to_ne_bytes()); }
    // UDIAG_SHOW_NAME, UDIAG_SHOW_UID. Who the peer is, is not recorded.
    if show & 1 != 0 && !s.name.is_empty() { r.attr(0, &s.name[..s.name.len().min(108)]); }
    if show & 0x40 != 0 { r.attr(7, &s.uid.to_ne_bytes()); }
    r.end(at);
    Ok(())
}

fn unix(r: &mut Reply, msg: &[u8], dump: bool, from: &mut Lists) -> Res<Option<i32>> {
    // struct unix_diag_req: family, protocol, pad, states, inode, what to show, cookie.
    if msg.len() < 16 + 24 { return Ok(Some(EINVAL)); }
    let q = &msg[16..];
    let (states, ino, show, seq) = (rd32(q, 4), rd32(q, 8), rd32(q, 12), rd32(msg, 8));
    if !dump && ino == 0 { return Ok(Some(EINVAL)); }
    if !from.look()? { return Ok(Some(EBUSY)); }
    let rows = from.unix()?;
    if dump {
        for s in rows.iter().filter(|s| states >> s.st & 1 != 0) { unix_msg(r, s, show, NLM_F_MULTI, seq)?; }
        return Ok(None);
    }
    match rows.iter().find(|s| s.inode == ino) {
        None => Ok(Some(ENOENT)),
        Some(s) if !cookie_ok(&q[16..], s.inode) => Ok(Some(ESTALE)),
        Some(s) => unix_msg(r, s, show, 0, seq).map(|_| None),
    }
}

/// Requests on a NETLINK_SOCK_DIAG socket with port `pid`: the reply datagrams.
pub fn sock_diag(data: &[u8], pid: u32, from: &dyn Sockets) -> Res<Vec<Vec<u8>>> {
    let mut from = Lists { from, inet: Default::default(), unix: None, looks: 0 };
    answer(data, pid, |r, msg, dump| match rd16(msg, 4) {
        SOCK_DIAG_BY_FAMILY if msg.len() < 18 => Ok(Some(EINVAL)),
        SOCK_DIAG_BY_FAMILY => match msg[16] {
            AF_INET | AF_INET6 => inet(r, msg, dump, &mut from),
            AF_UNIX => unix(r, msg, dump, &mut from),
            _ => Ok(Some(ENOENT)),
        },
        SOCK_DESTROY => Ok(Some(EOPNOTSUPP)),
        _ => Ok(Some(EINVAL)),
    })
}
