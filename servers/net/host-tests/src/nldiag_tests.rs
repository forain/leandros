//! Generic netlink and socket diagnosis (`nldiag.rs`) by message.

use crate::nldiag::*;

fn req(ty: u16, flags: u16, seq: u32, body: &[u8]) -> Vec<u8> {
    let mut v = (16 + body.len() as u32).to_ne_bytes().to_vec();
    for x in [ty, flags] { v.extend_from_slice(&x.to_ne_bytes()); }
    for x in [seq, 0] { v.extend_from_slice(&x.to_ne_bytes()); }
    v.extend_from_slice(body);
    v.resize(v.len().next_multiple_of(4), 0);
    v
}
fn at16(b: &[u8], o: usize) -> u16 { u16::from_ne_bytes(b[o..o + 2].try_into().unwrap()) }
fn at32(b: &[u8], o: usize) -> u32 { u32::from_ne_bytes(b[o..o + 4].try_into().unwrap()) }
/// The messages of the datagrams.
fn msgs(d: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut out = vec![];
    for d in d {
        let mut o = 0;
        while o < d.len() { let l = at32(&d, o) as usize; out.push(d[o..o + l].to_vec()); o += l.next_multiple_of(4); }
    }
    out
}
/// The error of an NLMSG_ERROR.
fn err(m: &[u8]) -> i32 { assert_eq!(at16(m, 4), 2); -(at32(m, 16) as i32) }
fn name(n: &str) -> Vec<u8> {
    let mut a = vec![];
    for x in [5 + n.len() as u16, 2] { a.extend_from_slice(&x.to_ne_bytes()); }
    [&[3, 1, 0, 0], &a[..], n.as_bytes(), &[0]].concat()
}

#[test]
fn the_controller_names_families() {
    let m = msgs(generic(&req(16, 5, 7, &name("nlctrl")), 99, &Two(false)).unwrap());
    assert_eq!(m.len(), 2);
    assert_eq!((at16(&m[0], 4), at16(&m[0], 6), at32(&m[0], 8), at32(&m[0], 12), m[0][16]), (16, 0, 7, 99, 1));
    assert_eq!(&m[0][20..32], &[11, 0, 2, 0, b'n', b'l', b'c', b't', b'r', b'l', 0, 0]);
    assert_eq!(&m[0][32..40], &[6, 0, 1, 0, 16, 0, 0, 0]);
    assert_eq!(err(&m[1]), 0);
    for n in ["nl80211", "nlctr", "nlctrl2", ""] { assert_eq!(err(&msgs(generic(&req(16, 1, 1, &name(n)), 1, &Two(false)).unwrap())[0]), 2); }
    let m = msgs(generic(&req(16, 0x301, 3, &[3, 1, 0, 0]), 1, &Two(false)).unwrap());
    assert_eq!((m.len(), at16(&m[0], 6), at16(&m[2], 4)), (3, 2, 3));
    for (ty, body, e) in [(17, &[3u8, 1, 0, 0][..], 2), (16, &[], 22), (16, &[3, 1, 0, 0], 22), (16, &[9, 1, 0, 0], 95), (16, &[3, 1, 0, 0, 5, 0, 1, 0, 16], 22)] {
        assert_eq!(err(&msgs(generic(&req(ty, 1, 1, body), 1, &Two(false)).unwrap())[0]), e);
    }
    // No request, a control message, and one that is longer than what was sent.
    for r in [req(16, 0, 1, &name("nlctrl")), req(3, 1, 1, &[]), req(16, 1, 1, &name("nlctrl"))[..20].to_vec()] { assert!(generic(&r, 1, &Two(false)).unwrap().is_empty()); }
}

/// Linux sends an acknowledgement on its own. libnl reads the answer, then waits for one more datagram: `iw` hung.
#[test]
fn an_acknowledgement_is_a_datagram_of_its_own() {
    let d = generic(&req(16, 5, 7, &name("nl80211")), 99, &Two(true)).unwrap();
    assert_eq!(d.len(), 2);
    assert_eq!(at32(&d[0], 0) as usize, d[0].len());
    assert_eq!(err(&d[1]), 0);
}

fn v4(n: u8) -> [u8; 16] { let mut a = [0; 16]; a[10..12].fill(255); a[12..].copy_from_slice(&[10, 0, 0, n]); a }
struct Some_(usize);
impl Sockets for Some_ {
    fn inet(&self, proto: Proto, v6: bool, info: bool) -> Option<Vec<InetRow>> {
        let row = |local, remote, st, inode| InetRow { local, remote, st, txq: 3, rxq: 5, uid: 1000, inode, info: info.then(|| vec![7; 104]) };
        if v6 { return Some(vec![row(([1; 16], 80), ([2; 16], 9), 1, 70)]); }
        let mut any = [0; 16];
        any[10..12].fill(255);
        Some(match proto {
            Proto::Tcp => (0..self.0).map(|i| if i == 0 { row((any, 22), ([0; 16], 0), 10, 50) } else { row((v4(1), 22), (v4(2), i as u16), 1, 50 + i as u32) }).collect(),
            Proto::Udp => vec![row((any, 53), ([0; 16], 0), 7, 60)],
            Proto::Raw => vec![],
        })
    }
    fn unix(&self) -> Option<Vec<UnixRow>> {
        if self.0 == 0 { return None; }
        Some(vec![UnixRow { ty: 1, st: 10, inode: 80, uid: 5, name: b"/run/x".to_vec(), peer: 0 }, UnixRow { ty: 2, st: 7, inode: 81, uid: 0, name: vec![b'a'; 300], peer: 80 }])
    }
}
fn inet_req(flags: u16, fam: u8, proto: u8, states: u32, id: &[u8]) -> Vec<u8> {
    let mut b = vec![fam, proto, 0, 0];
    b.extend_from_slice(&states.to_ne_bytes());
    b.extend_from_slice(id);
    b.resize(48, 0);
    b.resize(56, 0xff);
    req(20, flags, 4, &b)
}
fn ask(r: &[u8]) -> Vec<Vec<u8>> { msgs(sock_diag(r, 9, &Some_(3)).unwrap()) }

#[test]
fn sockets_are_listed_by_state() {
    let m = ask(&inet_req(0x301, 2, 6, 1 << 10, &[]));
    assert_eq!((m.len(), m[0].len(), at16(&m[1], 4)), (2, 16 + 72, 3));
    assert_eq!(&m[0][16..24], &[2, 10, 0, 0, 0, 22, 0, 0]);
    let m = ask(&inet_req(0x301, 2, 6, !0, &[]));
    assert_eq!(m.len(), 4);
    assert_eq!(&m[1][20..44], &[0, 22, 0, 1, 10, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0, 2]);
    assert_eq!([16 + 56, 16 + 60, 16 + 64, 16 + 68].map(|o| at32(&m[1], o)), [5, 3, 1000, 51]);
    assert_eq!(ask(&inet_req(0x301, 10, 6, !0, &[]))[0][24..40], [1; 16]);
    assert_eq!((ask(&inet_req(0x301, 2, 17, 1 << 7, &[])).len(), ask(&inet_req(0x301, 2, 17, 1 << 1, &[])).len()), (2, 1));
    // Many go into several datagrams, with one end.
    let d = sock_diag(&inet_req(0x301, 2, 6, !0, &[]), 9, &Some_(5000)).unwrap();
    assert!(d.len() > 40 && d.iter().all(|d| d.len() <= 8192));
    let m = msgs(d);
    assert_eq!((m.len(), m.iter().filter(|m| at16(m, 4) == 3).count()), (5001, 1));
    // One send does not get any amount of answers.
    let m = msgs(sock_diag(&inet_req(0x301, 2, 6, !0, &[]).repeat(100), 9, &Some_(5000)).unwrap());
    assert!(m.len() < 20_000 && err(m.last().unwrap()) == 16);
}

/// The sockets are gathered once for all requests of a send, there is an end to the requests, and a kill stops them.
#[test]
fn one_send_is_little_more_than_one_list() {
    struct Counted(std::cell::Cell<u32>, bool);
    impl Sockets for Counted {
        fn inet(&self, p: Proto, v6: bool, info: bool) -> Option<Vec<InetRow>> { self.0.set(self.0.get() + 1); Some_(3).inet(p, v6, info) }
        fn unix(&self) -> Option<Vec<UnixRow>> { self.0.set(self.0.get() + 1); Some_(3).unix() }
        fn stop(&self) -> bool { self.1 }
    }
    let one = inet_req(0x301, 2, 6, 1 << 10, &[]);
    let from = Counted(Default::default(), false);
    let m = msgs(sock_diag(&one.repeat(1000), 9, &from).unwrap());
    assert_eq!((from.0.get(), m.len()), (1, 64 * 2 + 936));
    assert!(m[128..].iter().all(|m| err(m) == 16));
    let from = Counted(Default::default(), false);
    sock_diag(&[one.clone(), inet_req(0x301, 10, 6, !0, &[]), inet_req(0x301, 2, 17, !0, &[]), one.clone()].concat(), 9, &from).unwrap();
    assert_eq!(from.0.get(), 3);
    let from = Counted(Default::default(), true);
    assert_eq!((sock_diag(&one, 9, &from), from.0.get()), (Err(NoMem), 0));
    // Refusals take memory too.
    assert_eq!(sock_diag(&req(21, 1, 1, &[2, 6, 0, 0]).repeat(100_000), 9, &Some_(3)), Err(NoMem));
}

#[test]
fn a_shared_socket_is_listed_once() {
    let mut v = vec![(7, 3), (0, 4), (5, 1), (7, 0), (0, 2), (5, 5)];
    once(&mut v, |x| *x);
    v.sort_by_key(|x| x.1);
    assert_eq!(v, [(7, 0), (5, 1), (0, 2), (0, 4)]);
}

#[test]
fn one_socket_by_its_addresses() {
    let mut id = vec![0, 22, 0, 2, 10, 0, 0, 1];
    id.resize(20, 0);
    id.extend_from_slice(&[10, 0, 0, 2]);
    let m = ask(&inet_req(1, 2, 6, 0, &id));
    assert_eq!((m.len(), at32(&m[0], 16 + 68)), (1, 52));
    // Another peer: the listener. Another port: nobody.
    id[23] = 7;
    assert_eq!(at32(&ask(&inet_req(1, 2, 6, 0, &id))[0], 16 + 68), 50);
    id[1] = 23;
    assert_eq!(err(&ask(&inet_req(1, 2, 6, 0, &id))[0]), 2);
    id[1] = 22;
    let mut r = inet_req(1, 2, 6, 0, &id);
    r[16 + 48..16 + 56].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(err(&ask(&r)[0]), 116);
}

#[test]
fn unix_sockets_and_bad_requests() {
    let unix = |flags, states: u32, ino: u32, show: u32| {
        let mut b = vec![1, 0, 0, 0];
        for x in [states, ino, show, !0, !0] { b.extend_from_slice(&x.to_ne_bytes()); }
        req(20, flags, 1, &b)
    };
    let m = ask(&unix(0x301, !0, 0, 1));
    assert_eq!((m.len(), m[1].len()), (3, 16 + 16 + 4 + 108));
    assert_eq!(&m[0][16..32], &[1, 1, 10, 0, 80, 0, 0, 0, 80, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&m[0][32..42], &[10, 0, 0, 0, b'/', b'r', b'u', b'n', b'/', b'x']);
    assert_eq!(ask(&unix(1, 0, 81, 0x40))[0][32..40], [8, 0, 7, 0, 0, 0, 0, 0]);
    assert_eq!((err(&ask(&unix(1, 0, 0, 0))[0]), err(&ask(&unix(1, 0, 99, 0))[0])), (22, 2));
    assert_eq!(sock_diag(&unix(0x301, !0, 0, 1), 1, &Some_(0)), Err(NoMem));
    for (r, e) in [(req(20, 1, 1, &[]), 22), (req(20, 1, 1, &[2, 6, 0, 0]), 22), (req(20, 0x301, 1, &[16, 0, 0, 0]), 2), (inet_req(0x301, 2, 132, !0, &[]), 2),
                   (req(21, 1, 1, &[2, 6, 0, 0]), 95), (req(18, 1, 1, &[2, 6, 0, 0]), 22), (req(20, 1, 1, &[1, 0, 0, 0]), 22)] {
        assert_eq!(err(&ask(&r)[0]), e);
    }
}

/// The details of a TCP connection and the other end of a unix socket come only when they are asked for.
#[test]
fn details_and_peers() {
    let mut r = inet_req(0x301, 2, 6, 1 << 1, &[]);
    r[18] = 2;
    let m = ask(&r);
    assert_eq!((m.len(), m[0].len()), (3, 16 + 72 + 108));
    assert_eq!(m[0][88..96], [108, 0, 2, 0, 7, 7, 7, 7]);
    // Without and with them in one send.
    let m = ask(&[inet_req(0x301, 2, 6, 1 << 1, &[]), r].concat());
    assert_eq!([m[0].len(), m[3].len()], [88, 196]);
    let mut b = vec![1, 0, 0, 0];
    for x in [!0u32, 0, 4, !0, !0] { b.extend_from_slice(&x.to_ne_bytes()); }
    let m = ask(&req(20, 0x301, 1, &b));
    assert_eq!((m[0].len(), &m[1][32..]), (32, &[8, 0, 2, 0, 80, 0, 0, 0][..]));
}

struct Two(bool);
impl Links for Two {
    fn eth(&self) -> Option<Vec<EthLink>> {
        Some(vec![EthLink { index: 1, name: b"lo".to_vec(), up: true, speed: 0, full: false }, EthLink { index: 2, name: b"eth0".to_vec(), up: true, speed: 1000, full: true }])
    }
    fn has_wifi(&self) -> bool { self.0 }
    fn wifi(&self) -> Option<Vec<WifiLink>> {
        Some(vec![WifiLink { index: 3, name: b"wlan0".to_vec(), mac: [1; 6], bssid: Some([2; 6]), ssid: b"net".to_vec(), freq: 2437, dbm: -50, kbps: 65000 }])
    }
    fn seen(&self) -> Option<Vec<BssRow>> {
        Some([2, 4].map(|n| BssRow { index: 3, bssid: [n; 6], ssid: vec![b'x'; 32], freq: 2437, dbm: -60 }).into())
    }
}
fn has(m: &[u8], b: &[u8]) -> bool { m.windows(b.len()).any(|w| w == b) }

#[test]
fn ethtool_reads_a_link() {
    let to = |cmd: u8, n: &str| [&[cmd, 1, 0, 0, 9 + n.len() as u8, 0, 1, 128, 5 + n.len() as u8, 0, 2, 0], n.as_bytes(), &[0]].concat();
    let ask = |flags, b: &[u8]| msgs(generic(&req(20, flags, 1, b), 1, &Two(false)).unwrap());
    let m = ask(1, &to(4, "eth0"));
    assert_eq!((m.len(), at16(&m[0], 4), m[0][16]), (1, 20, 4));
    assert!(has(&m[0], &[8, 0, 5, 0, 232, 3, 0, 0, 5, 0, 6, 0, 1]));
    assert!(has(&ask(1, &to(4, "lo"))[0], &[8, 0, 5, 0, 255, 255, 255, 255, 5, 0, 6, 0, 255]));
    assert!(has(&ask(1, &to(6, "eth0"))[0], &[5, 0, 2, 0, 1]));
    assert_eq!([err(&ask(1, &to(6, "eth1"))[0]), err(&ask(1, &to(9, "eth0"))[0]), err(&ask(1, &[6, 1, 0, 0])[0])], [19, 95, 22]);
    assert_eq!(ask(0x301, &[2, 1, 0, 0]).len(), 3);
}

#[test]
fn nl80211_reads_the_station() {
    let ask = |flags, b: &[u8]| msgs(generic(&req(21, flags, 1, b), 1, &Two(true)).unwrap());
    let at = |cmd: u8, ix: u8| [cmd, 0, 0, 0, 8, 0, 3, 0, ix, 0, 0, 0];
    let m = ask(0x301, &[5, 0, 0, 0]);
    assert_eq!((m.len(), m[0][16]), (2, 7));
    assert!(has(&m[0], b"wlan0\0") && has(&m[0], &[7, 0, 0x34, 0, b'n', b'e', b't']));
    assert!(has(&ask(0x301, &at(17, 3))[0], &[5, 0, 7, 0, 206]));
    let m = ask(0x301, &at(32, 3));
    let used = |m: &[u8]| has(m, &[8, 0, 9, 0, 1, 0, 0, 0]);
    assert_eq!((m.len(), used(&m[0]), used(&m[1])), (3, true, false));
    assert_eq!([err(&ask(1, &at(5, 2))[0]), err(&ask(0x301, &at(33, 3))[0]), err(&ask(1, &at(17, 3))[0])], [19, 95, 2]);
    // Not there without the option.
    assert_eq!(err(&msgs(generic(&req(21, 1, 1, &at(5, 3)), 1, &Two(false)).unwrap())[0]), 2);
}
