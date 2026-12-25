//! Two more netlink protocols, by message: NETLINK_GENERIC with the controller
//! (`nlctrl`) that tells the number of a family by its name, and
//! NETLINK_SOCK_DIAG, which lists sockets for `ss`. What there is to list
//! comes from the caller, so the host tests run this file as it is.
//!
//! The generic families are the controller, `ethtool` (kind, speed and state
//! of a link) and, when the caller has Wi-Fi to show, `nl80211` (interfaces,
//! the access point in use and those seen). Both are for reading only and send
//! no events. A family is added by an entry in [`FAMILIES`] and an arm in
//! [`generic`]. As on Linux, a tool that asks for one that is not there gets
//! ENOENT.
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
const ENODEV: i32 = 19;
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
    /// A name with the zero byte behind it.
    fn attr_z(&mut self, ty: u16, b: &[u8]) {
        let b = &b[..b.len().min(15)];
        self.put(&(5 + b.len() as u16).to_ne_bytes());
        self.put(&ty.to_ne_bytes());
        self.put(b);
        self.put(&[0]);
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
    /// NLMSG_ERROR about the request `req`; 0 is an acknowledgement. It is a datagram of its own, as in Linux: libnl waits for one.
    fn error(&mut self, errno: i32, req: &[u8]) -> Res<()> {
        self.cut()?;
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
static FAMILIES: [Family; 3] = [
    Family { id: GENL_ID_CTRL, name: b"nlctrl\0", version: 2, hdrsize: 0, maxattr: 10,
             ops: &[(CTRL_CMD_GETFAMILY as u32, 0xe)], groups: &[(b"notify\0", 16)] },
    // LINKINFO, LINKMODES, LINKSTATE. DEBUG and WOL are EOPNOTSUPP, but listed: without them `ethtool` does not ask at all.
    Family { id: ETHTOOL_ID, name: b"ethtool\0", version: 1, hdrsize: 0, maxattr: 0,
             ops: &[(2, 0xe), (4, 0xe), (6, 0xe), (7, 0xe), (9, 0xe)], groups: &[(b"monitor\0", 17)] },
    // GET_INTERFACE, GET_STATION, GET_SCAN.
    Family { id: NL80211_ID, name: b"nl80211\0", version: 1, hdrsize: 0, maxattr: 0x99, ops: &[(5, 0xe), (17, 0xe), (32, 0xe)], groups: &[] },
];
const ETHTOOL_ID: u16 = 20;
const NL80211_ID: u16 = 21;

/// A link for `ethtool`. Speed in Mbit/s, 0 unknown.
pub struct EthLink { pub index: u32, pub name: Vec<u8>, pub up: bool, pub speed: u32, pub full: bool }
/// A Wi-Fi interface; `bssid` is None while it is not connected.
pub struct WifiLink { pub index: u32, pub name: Vec<u8>, pub mac: [u8; 6], pub bssid: Option<[u8; 6]>, pub ssid: Vec<u8>, pub freq: u32, pub dbm: i16, pub kbps: u32 }
/// An access point that interface `index` has seen.
pub struct BssRow { pub index: u32, pub bssid: [u8; 6], pub ssid: Vec<u8>, pub freq: u32, pub dbm: i16 }

/// Where the links come from; None without memory for the list.
pub trait Links {
    fn eth(&self) -> Option<Vec<EthLink>>;
    /// There is an `nl80211` family.
    fn has_wifi(&self) -> bool;
    fn wifi(&self) -> Option<Vec<WifiLink>>;
    fn seen(&self) -> Option<Vec<BssRow>>;
}

fn eth_msg(r: &mut Reply, l: &EthLink, cmd: u8, flags: u16, seq: u32) -> Res<()> {
    let at = r.begin(ETHTOOL_ID, flags, seq)?;
    r.put(&[cmd, 1, 0, 0]);
    let head = r.open(1);
    r.attr(1, &l.index.to_ne_bytes());
    r.attr_z(2, &l.name);
    r.close(head);
    match cmd {
        // Port "other", no PHY address, crossover unknown, internal transceiver.
        2 => for (t, v) in [(2, 0xff), (3, 0), (4, 0), (5, 0), (6, 0)] { r.attr(t, &[v]); },
        4 => {
            r.attr(2, &[0]);
            // Which modes the card can do is not known: an empty list.
            let modes = r.open(3);
            r.attr(2, &0u32.to_ne_bytes());
            let bits = r.open(3);
            r.close(bits);
            r.close(modes);
            let known = l.up && l.speed != 0;
            r.attr(5, &if known { l.speed } else { u32::MAX }.to_ne_bytes());
            r.attr(6, &[if known { l.full as u8 } else { 0xff }]);
        }
        _ => r.attr(2, &[l.up as u8]),
    }
    r.end(at);
    Ok(())
}

fn ethtool(r: &mut Reply, msg: &[u8], dump: bool, from: &dyn Links) -> Res<Option<i32>> {
    let (cmd, seq) = (msg[16], rd32(msg, 8));
    if !matches!(cmd, 2 | 4 | 6) { return Ok(Some(EOPNOTSUPP)); }
    let head = find(&msg[20..], 1).unwrap_or(&[]);
    let index = find(head, 1).filter(|b| b.len() >= 4).map(|b| rd32(b, 0));
    let name = find(head, 2).map(|n| &n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())]);
    if !dump && index.is_none() && name.is_none() { return Ok(Some(EINVAL)); }
    let links = from.eth().ok_or(NoMem)?;
    if dump {
        for l in &links { eth_msg(r, l, cmd, NLM_F_MULTI, seq)?; }
        return Ok(None);
    }
    match links.iter().find(|l| index.is_none_or(|i| i == l.index) && name.is_none_or(|n| n == l.name)) {
        Some(l) => eth_msg(r, l, cmd, 0, seq).map(|_| None),
        None => Ok(Some(ENODEV)),
    }
}

fn nl80211(r: &mut Reply, msg: &[u8], dump: bool, from: &dyn Links) -> Res<Option<i32>> {
    let (cmd, seq) = (msg[16], rd32(msg, 8));
    if !matches!(cmd, 5 | 17 | 32) { return Ok(Some(EOPNOTSUPP)); }
    let index = find(&msg[20..], 3).filter(|b| b.len() >= 4).map(|b| rd32(b, 0));
    if index.is_none() && !(dump && cmd == 5) { return Ok(Some(EINVAL)); }
    // The access points are a list; so is the one station, unless it is asked for by its address.
    if !dump && cmd == 32 { return Ok(Some(EOPNOTSUPP)); }
    let links = from.wifi().ok_or(NoMem)?;
    let mine = |i: u32| index.is_none_or(|x| x == i);
    if index.is_some() && !links.iter().any(|l| mine(l.index)) { return Ok(Some(ENODEV)); }
    let flags = if dump { NLM_F_MULTI } else { 0 };
    let mut told = false;
    if cmd == 32 {
        for b in from.seen().ok_or(NoMem)?.iter().filter(|b| mine(b.index)) {
            let at = r.begin(NL80211_ID, flags, seq)?;
            r.put(&[34, 1, 0, 0]);
            r.attr(3, &b.index.to_ne_bytes());
            let bss = r.open(47);
            r.attr(1, &b.bssid);
            r.attr(2, &b.freq.to_ne_bytes());
            // The only information element kept is the name.
            let n = b.ssid.len().min(32);
            let mut ie = [0u8; 34];
            ie[1] = n as u8;
            ie[2..2 + n].copy_from_slice(&b.ssid[..n]);
            r.attr(6, &ie[..2 + n]);
            r.attr(7, &(b.dbm as i32 * 100).to_ne_bytes());
            if links.iter().any(|l| l.index == b.index && l.bssid == Some(b.bssid)) { r.attr(9, &1u32.to_ne_bytes()); }
            r.close(bss);
            r.end(at);
        }
        return Ok(None);
    }
    let sta = find(&msg[20..], 6);
    for l in links.iter().filter(|l| mine(l.index)) {
        if cmd == 17 && (l.bssid.is_none() || !dump && sta != l.bssid.as_ref().map(|b| &b[..])) { continue; }
        told = true;
        let at = r.begin(NL80211_ID, flags, seq)?;
        r.put(&[if cmd == 5 { 7 } else { 19 }, 1, 0, 0]);
        r.attr(3, &l.index.to_ne_bytes());
        if cmd == 5 {
            r.attr_z(4, &l.name);
            // One radio for each interface, numbered like it; a station.
            r.attr(1, &l.index.to_ne_bytes());
            r.attr(5, &2u32.to_ne_bytes());
            r.attr(0x99, &((l.index as u64) << 32 | 1).to_ne_bytes());
            r.attr(6, &l.mac);
            if l.bssid.is_some() {
                r.attr(0x34, &l.ssid[..l.ssid.len().min(32)]);
                r.attr(0x26, &l.freq.to_ne_bytes());
            }
        } else {
            r.attr(6, &l.bssid.unwrap_or([0; 6]));
            let info = r.open(21);
            if l.dbm != 0 { r.attr(7, &[l.dbm as i8 as u8]); }
            if l.kbps != 0 {
                let rate = r.open(8);
                r.attr(5, &(l.kbps / 100).to_ne_bytes());
                r.close(rate);
            }
            r.close(info);
        }
        r.end(at);
    }
    Ok(if told || dump { None } else { Some(ENOENT) })
}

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
pub fn generic(data: &[u8], pid: u32, from: &dyn Links) -> Res<Vec<Vec<u8>>> {
    let wifi = from.has_wifi();
    let there = move || FAMILIES.iter().filter(move |f| f.id != NL80211_ID || wifi);
    answer(data, pid, |r, msg, dump| {
        if !there().any(|f| f.id == rd16(msg, 4)) { return Ok(Some(ENOENT)); }
        if msg.len() < 20 { return Ok(Some(EINVAL)); }
        match rd16(msg, 4) {
            ETHTOOL_ID => return ethtool(r, msg, dump, from),
            NL80211_ID => return nl80211(r, msg, dump, from),
            _ => {}
        }
        if msg[16] != CTRL_CMD_GETFAMILY { return Ok(Some(EOPNOTSUPP)); }
        let seq = rd32(msg, 8);
        if dump {
            for f in there() { family_msg(r, f, NLM_F_MULTI, seq)?; }
            return Ok(None);
        }
        let hit = if let Some(id) = find(&msg[20..], CTRL_ATTR_FAMILY_ID) {
            if id.len() < 2 { return Ok(Some(EINVAL)); }
            there().find(|f| f.id == rd16(id, 0))
        } else if let Some(name) = find(&msg[20..], CTRL_ATTR_FAMILY_NAME) {
            let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            there().find(|f| f.name[..f.name.len() - 1] == name[..n])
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
pub struct InetRow {
    pub local: ([u8; 16], u16), pub remote: ([u8; 16], u16), pub st: u8,
    pub txq: usize, pub rxq: usize, pub uid: u32, pub inode: u32,
    /// `struct tcp_info`, when it was asked for.
    pub info: Option<Vec<u8>>,
}

/// An AF_UNIX socket. `ty`: SOCK_*; `name`: what it is bound to, a path or a zero byte and an abstract name;
/// `peer`: the inode of the other end, 0 when there is none in this namespace.
pub struct UnixRow { pub ty: u8, pub st: u8, pub inode: u32, pub uid: u32, pub name: Vec<u8>, pub peer: u32 }

/// Where the sockets come from; None without memory for the list, or when the asking process is killed.
pub trait Sockets {
    /// `info`: with the details of the TCP connections.
    fn inet(&self, proto: Proto, v6: bool, info: bool) -> Option<Vec<InetRow>>;
    fn unix(&self) -> Option<Vec<UnixRow>>;
    /// The asking process is killed: no use to go on.
    fn stop(&self) -> bool { false }
}

/// The sockets for the requests of one send: each list is made once, when it is first asked for (that of the TCP sockets
/// once more when the details are first asked for).
struct Lists<'a> { from: &'a dyn Sockets, inet: [[Option<Vec<InetRow>>; 2]; 3], info: [bool; 2], unix: Option<Vec<UnixRow>>, looks: usize }

impl Lists<'_> {
    /// One more request; false when there were enough.
    fn look(&mut self) -> Res<bool> {
        if self.from.stop() { return Err(NoMem); }
        self.looks += 1;
        Ok(self.looks <= MAX_LOOKS)
    }
    fn inet(&mut self, proto: Proto, v6: bool, info: bool) -> Res<&[InetRow]> {
        let l = &mut self.inet[proto as usize][v6 as usize];
        let info = info && proto == Proto::Tcp;
        if info && !self.info[v6 as usize] { self.info[v6 as usize] = true; *l = None; }
        if l.is_none() { *l = Some(self.from.inet(proto, v6, info).ok_or(NoMem)?); }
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

fn inet_msg(r: &mut Reply, s: &InetRow, v6: bool, info: bool, flags: u16, seq: u32) -> Res<()> {
    let at = r.begin(SOCK_DIAG_BY_FAMILY, flags, seq)?;
    r.put(&[if v6 { AF_INET6 } else { AF_INET }, s.st, 0, 0]);
    r.put(&s.local.1.to_be_bytes());
    r.put(&s.remote.1.to_be_bytes());
    for a in [&s.local.0, &s.remote.0] {
        if v6 { r.put(a); } else { r.put(&a[12..]); r.put(&[0; 12]); }
    }
    // No interface; the cookie; no timer.
    for v in [0, s.inode, 0, 0, s.rxq as u32, s.txq as u32, s.uid, s.inode] { r.put(&v.to_ne_bytes()); }
    // INET_DIAG_INFO
    if let Some(i) = s.info.as_ref().filter(|_| info) { r.attr(2, i); }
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
    let info = q[2] & 2 != 0;
    let rows = from.inet(proto, v6, info)?;
    let port = |o: usize| u16::from_be_bytes([id[o], id[o + 1]]);
    if dump {
        // A port that is given is asked for.
        let (sport, dport) = (port(0), port(2));
        for s in rows.iter().filter(|s| states >> s.st & 1 != 0 && (sport == 0 || s.local.1 == sport) && (dport == 0 || s.remote.1 == dport)) {
            inet_msg(r, s, v6, info, NLM_F_MULTI, seq)?;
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
        Some(s) => inet_msg(r, s, v6, info, 0, seq).map(|_| None),
    }
}

fn unix_msg(r: &mut Reply, s: &UnixRow, show: u32, flags: u16, seq: u32) -> Res<()> {
    let at = r.begin(SOCK_DIAG_BY_FAMILY, flags, seq)?;
    r.put(&[AF_UNIX, s.ty, s.st, 0]);
    for v in [s.inode, s.inode, 0] { r.put(&v.to_ne_bytes()); }
    // UDIAG_SHOW_NAME, UDIAG_SHOW_PEER, UDIAG_SHOW_UID.
    if show & 1 != 0 && !s.name.is_empty() { r.attr(0, &s.name[..s.name.len().min(108)]); }
    if show & 4 != 0 && s.peer != 0 { r.attr(2, &s.peer.to_ne_bytes()); }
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
    let mut from = Lists { from, inet: Default::default(), info: [false; 2], unix: None, looks: 0 };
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
