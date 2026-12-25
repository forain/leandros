//! AF_PACKET sockets.
//!
//! Every test runs in a user and network namespace of its own, on a veth pair
//! (`va`, `vb`) and `lo`, so it needs no privilege and disturbs nothing. The same
//! binary passes on a Linux host: `pkttest [test]`.

use std::ffi::{c_char, c_int, c_long, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::time::{Duration, Instant};

extern "C" {
    fn __errno_location() -> *mut c_int;
    fn socket(d: c_int, t: c_int, p: c_int) -> c_int;
    fn bind(fd: c_int, a: *const c_void, l: u32) -> c_int;
    fn connect(fd: c_int, a: *const c_void, l: u32) -> c_int;
    fn listen(fd: c_int, n: c_int) -> c_int;
    fn getsockname(fd: c_int, a: *mut c_void, l: *mut u32) -> c_int;
    fn sendto(fd: c_int, b: *const c_void, n: usize, f: c_int, a: *const c_void, l: u32) -> isize;
    fn recvfrom(fd: c_int, b: *mut c_void, n: usize, f: c_int, a: *mut c_void, l: *mut u32) -> isize;
    fn sendmsg(fd: c_int, m: *const Msg, f: c_int) -> isize;
    fn recvmsg(fd: c_int, m: *mut Msg, f: c_int) -> isize;
    fn setsockopt(fd: c_int, l: c_int, n: c_int, v: *const c_void, s: u32) -> c_int;
    fn getsockopt(fd: c_int, l: c_int, n: c_int, v: *mut c_void, s: *mut u32) -> c_int;
    fn ioctl(fd: c_int, r: c_long, ...) -> c_int;
    fn poll(p: *mut Poll, n: usize, ms: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn mmap(a: *mut c_void, l: usize, p: c_int, f: c_int, fd: c_int, o: i64) -> *mut c_void;
    fn munmap(a: *mut c_void, l: usize) -> c_int;
    fn unshare(f: c_int) -> c_int;
    fn fork() -> c_int;
    fn waitpid(p: c_int, s: *mut c_int, o: c_int) -> c_int;
    fn pipe(p: *mut c_int) -> c_int;
    fn read(fd: c_int, b: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, b: *const c_void, n: usize) -> isize;
    fn getauxval(t: usize) -> usize;
    fn geteuid() -> u32;
    fn getegid() -> u32;
    fn setresuid(r: u32, e: u32, s: u32) -> c_int;
    fn if_nametoindex(n: *const c_char) -> u32;
    fn _exit(c: c_int) -> !;
    fn socketpair(d: c_int, t: c_int, p: c_int, v: *mut c_int) -> c_int;
}

const AF_PACKET: c_int = 17;
const RAW: c_int = 3;
const DGRAM: c_int = 2;
const SOL_SOCKET: c_int = 1;
const SOL_PACKET: c_int = 263;
const MSG_PEEK: c_int = 2;
const MSG_TRUNC: c_int = 0x20;
const MSG_DONTWAIT: c_int = 0x40;
const ALL: u16 = 3;
const IP: u16 = 0x0800;
const ARP: u16 = 0x0806;
/// "Local experimental": nothing but this test sends it.
const TEST: u16 = 0x88b5;
/// The second experimental one: only [`settle`] sends it.
const LAST: u16 = 0x88b6;

const EPERM: i64 = 1;
const ENOENT: i64 = 2;
const ENXIO: i64 = 6;
const EAGAIN: i64 = 11;
const ENOMEM: i64 = 12;
const EBUSY: i64 = 16;
const ENODEV: i64 = 19;
const EINVAL: i64 = 22;
const EMSGSIZE: i64 = 90;
const ESOCKTNOSUPPORT: i64 = 94;
const EOPNOTSUPP: i64 = 95;
const ENETDOWN: i64 = 100;
const ENOBUFS: i64 = 105;

/// sll_pkttype.
const HOST: u8 = 0;
const BROADCAST: u8 = 1;
const MULTICAST: u8 = 2;
const OTHERHOST: u8 = 3;
const OUTGOING: u8 = 4;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Sll { family: u16, proto: u16, ifindex: i32, hatype: u16, pkttype: u8, halen: u8, addr: [u8; 8] }
#[repr(C)]
struct Iov { base: *mut u8, len: usize }
#[repr(C)]
struct Msg { name: *mut c_void, namelen: u32, iov: *mut Iov, iovlen: usize, control: *mut c_void, controllen: usize, flags: c_int }
#[repr(C)]
struct Poll { fd: c_int, events: i16, revents: i16 }
#[repr(C)]
struct Insn { code: u16, jt: u8, jf: u8, k: u32 }
#[repr(C)]
struct Prog { len: u16, insns: *const Insn }

fn err() -> i64 { -(unsafe { *__errno_location() } as i64) }
fn ret(r: isize) -> i64 { if r < 0 { err() } else { r as i64 } }

fn sll(ifindex: u32, proto: u16, mac: Option<[u8; 6]>) -> Sll {
    let mut a = Sll { family: AF_PACKET as u16, proto: proto.to_be(), ifindex: ifindex as i32, ..Default::default() };
    if let Some(m) = mac { a.halen = 6; a.addr[..6].copy_from_slice(&m); }
    a
}

struct Sock(c_int);
impl Drop for Sock { fn drop(&mut self) { unsafe { close(self.0); } } }

impl Sock {
    fn raw_open(ty: c_int, proto: u16) -> i64 { ret(unsafe { socket(AF_PACKET, ty, proto.to_be() as c_int) } as isize) }
    fn open(ty: c_int, proto: u16) -> Sock {
        let r = Self::raw_open(ty, proto);
        if r < 0 { println!("pkttest: socket: error {}", -r); }
        Sock(r as c_int)
    }
    /// A socket for `proto` on `ifindex`. Opened without a protocol, so it has nothing from another interface.
    fn on(ty: c_int, proto: u16, ifindex: u32) -> Sock {
        let s = Self::open(ty, 0);
        let r = s.bind(&sll(ifindex, proto, None));
        if r != 0 { println!("pkttest: bind: error {}", -r); }
        s
    }
    fn bind(&self, a: &Sll) -> i64 { ret(unsafe { bind(self.0, a as *const Sll as *const c_void, 20) } as isize) }
    fn name(&self) -> (Sll, u32) {
        let (mut a, mut l) = (Sll::default(), 20u32);
        unsafe { getsockname(self.0, &mut a as *mut Sll as *mut c_void, &mut l); }
        (a, l)
    }
    /// Send; waits while the interface's queue is full.
    fn send(&self, d: &[u8], to: Option<&Sll>) -> i64 {
        let t0 = Instant::now();
        loop {
            let (p, l) = to.map_or((core::ptr::null(), 0), |a| (a as *const Sll as *const c_void, 20));
            let r = ret(unsafe { sendto(self.0, d.as_ptr() as *const c_void, d.len(), 0, p, l) });
            if r != -ENOBUFS || t0.elapsed() > Duration::from_secs(10) { return r; }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    /// One packet, cut to `max`, within `ms`.
    fn recv_max(&self, max: usize, flags: c_int, ms: c_int) -> Result<(Vec<u8>, Sll, i64), i64> {
        if ms >= 0 && self.poll(ms) == 0 { return Err(-EAGAIN); }
        let mut b = vec![0u8; max];
        let (mut a, mut l) = (Sll::default(), 20u32);
        let f = flags | if ms >= 0 { MSG_DONTWAIT } else { 0 };
        let n = ret(unsafe { recvfrom(self.0, b.as_mut_ptr() as *mut c_void, max, f, &mut a as *mut Sll as *mut c_void, &mut l) });
        if n < 0 { return Err(n); }
        b.truncate((n as usize).min(max));
        Ok((b, a, n))
    }
    fn recv(&self) -> Result<(Vec<u8>, Sll), i64> { self.recv_max(2048, 0, 5000).map(|(b, a, _)| (b, a)) }
    /// Nothing comes for a while.
    fn quiet(&self) -> bool { matches!(self.recv_max(2048, 0, 100), Err(e) if e == -EAGAIN) }
    /// POLLIN 1, POLLERR 8.
    fn poll(&self, ms: c_int) -> i16 {
        let mut p = Poll { fd: self.0, events: 1, revents: 0 };
        unsafe { poll(&mut p, 1, ms); }
        p.revents
    }
    fn set<T>(&self, level: c_int, name: c_int, v: &T) -> i64 {
        ret(unsafe { setsockopt(self.0, level, name, v as *const T as *const c_void, size_of::<T>() as u32) } as isize)
    }
    fn get<const N: usize>(&self, level: c_int, name: c_int) -> Result<[u32; N], i64> {
        let mut v = [0u32; N];
        let mut l = (N * 4) as u32;
        let r = ret(unsafe { getsockopt(self.0, level, name, v.as_mut_ptr() as *mut c_void, &mut l) } as isize);
        if r < 0 { Err(r) } else { Ok(v) }
    }
    fn filter(&self, p: &[Insn]) -> i64 { self.set(SOL_SOCKET, 26, &Prog { len: p.len() as u16, insns: p.as_ptr() }) }
}

/// Collects failed expectations.
struct Check(Vec<String>);
impl Check {
    fn eq<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, got: T, want: T) {
        if got != want { self.0.push(format!("{}: {:?} not {:?}", what, got, want)); }
    }
    fn ok(&mut self, what: &str, v: bool) { if !v { self.0.push(what.into()); } }
}

// ── the namespace and its interfaces ─────────────────────────────────────────

struct Net { a: u32, b: u32, ma: [u8; 6], mb: [u8; 6] }

fn ifreq(name: &str, req: c_long, at16: &[u8]) -> Result<[u8; 40], i64> {
    let mut b = [0u8; 40];
    b[..name.len()].copy_from_slice(name.as_bytes());
    b[16..16 + at16.len()].copy_from_slice(at16);
    let fd = unsafe { socket(2, 2, 0) };
    let r = ret(unsafe { ioctl(fd, req, b.as_mut_ptr()) } as isize);
    unsafe { close(fd); }
    if r < 0 { Err(r) } else { Ok(b) }
}

fn set_up(name: &str, up: bool) -> bool {
    let Ok(b) = ifreq(name, 0x8913, &[]) else { return false };
    let f = u16::from_ne_bytes([b[16], b[17]]) & !1 | up as u16;
    ifreq(name, 0x8914, &f.to_ne_bytes()).is_ok()
}

fn mac(name: &str) -> [u8; 6] { ifreq(name, 0x8927, &[]).map_or([0; 6], |b| b[18..24].try_into().unwrap()) }

fn index(name: &str) -> u32 {
    let n = std::ffi::CString::new(name).unwrap();
    unsafe { if_nametoindex(n.as_ptr()) }
}

/// One rtnetlink request: type, flags, body after the header. Returns the error it is answered with.
fn rtnl(ty: u16, flags: u16, body: &[u8]) -> i64 {
    let fd = unsafe { socket(16, 3, 0) };
    let mut m = Vec::new();
    m.extend_from_slice(&(16 + body.len() as u32).to_ne_bytes());
    m.extend_from_slice(&ty.to_ne_bytes());
    m.extend_from_slice(&(flags | 5).to_ne_bytes()); // NLM_F_REQUEST | NLM_F_ACK
    m.extend_from_slice(&[7, 0, 0, 0, 0, 0, 0, 0]);
    m.extend_from_slice(body);
    let mut r = [0u8; 1024];
    let n = unsafe {
        sendto(fd, m.as_ptr() as *const c_void, m.len(), 0, core::ptr::null(), 0);
        recvfrom(fd, r.as_mut_ptr() as *mut c_void, r.len(), 0, core::ptr::null_mut(), core::ptr::null_mut())
    };
    unsafe { close(fd); }
    if n < 20 || u16::from_ne_bytes([r[4], r[5]]) != 2 { return -EINVAL; }
    i32::from_ne_bytes(r[16..20].try_into().unwrap()) as i64
}

fn attr(ty: u16, d: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&(4 + d.len() as u16).to_ne_bytes());
    v.extend_from_slice(&ty.to_ne_bytes());
    v.extend_from_slice(d);
    while v.len() % 4 != 0 { v.push(0); }
    v
}

/// ifinfomsg for interface `idx`.
fn ifinfo(idx: u32) -> Vec<u8> {
    let mut v = vec![0u8; 16];
    v[4..8].copy_from_slice(&idx.to_ne_bytes());
    v
}

/// Enter namespaces of our own and make the pair. The process has one thread.
fn enter() -> Option<Net> {
    let (u, g) = unsafe { (geteuid(), getegid()) };
    if unsafe { unshare(0x1000_0000 | 0x4000_0000) } != 0 { // CLONE_NEWUSER | CLONE_NEWNET
        println!("pkttest: unshare: error {}", -err());
        return None;
    }
    let _ = std::fs::write("/proc/self/setgroups", "deny");
    let maps = std::fs::write("/proc/self/uid_map", format!("0 {} 1", u)).and(std::fs::write("/proc/self/gid_map", format!("0 {} 1", g)));
    if let Err(e) = maps { println!("pkttest: id maps: {}", e); return None; }
    let mut peer = vec![0u8; 16];
    peer.extend(attr(3, b"vb\0"));
    let kind = [attr(1, b"veth"), attr(2, &attr(1, &peer))].concat();
    let r = rtnl(16, 0x600, &[ifinfo(0), attr(3, b"va\0"), attr(18, &kind)].concat());
    if r != 0 { println!("pkttest: veth: error {}", -r); return None; }
    for n in ["lo", "va", "vb"] {
        if !set_up(n, true) { println!("pkttest: {} doesn't come up", n); return None; }
    }
    let n = Net { a: index("va"), b: index("vb"), ma: mac("va"), mb: mac("vb") };
    // Linux drops what is sent before it has noticed the carrier.
    for (from, to) in [(n.a, n.b), (n.b, n.a)] {
        let (tx, rx) = (Sock::on(RAW, 0, from), Sock::on(RAW, TEST, to));
        let t0 = Instant::now();
        loop {
            tx.send(&frame([0xff; 6], n.ma, TEST, b"probe"), None);
            if rx.recv_max(100, 0, 20).is_ok() { break; }
            if t0.elapsed() > Duration::from_secs(10) { println!("pkttest: the pair carries no frames"); return None; }
        }
    }
    Some(n)
}

fn frame(dst: [u8; 6], src: [u8; 6], proto: u16, data: &[u8]) -> Vec<u8> { [&dst[..], &src, &proto.to_be_bytes(), data].concat() }

/// Wait until every frame sent so far has arrived. The pair hands frames over later than send() returns, as a real link does:
/// one that a test left on the way would come to a socket of the next test. An end's frames stay in order, so
/// what was sent before the last one has arrived with it.
fn settle(n: &Net) -> bool {
    [(n.a, n.b, n.ma, n.mb), (n.b, n.a, n.mb, n.ma)].iter().all(|&(from, to, src, dst)| {
        let (tx, rx) = (Sock::on(RAW, 0, from), Sock::on(RAW, LAST, to));
        // Another one after a second: a full queue drops frames. Only the last of them ends the wait.
        (0..10u8).any(|k| {
            let f = frame(dst, src, LAST, &[k; 20]);
            tx.send(&f, None);
            loop {
                match rx.recv_max(100, 0, 1000) { Ok(x) if x.0 == f => return true, Ok(_) => {}, Err(_) => return false }
            }
        })
    })
}

// ── tests ────────────────────────────────────────────────────────────────────

/// Without CAP_NET_RAW there is no such socket. Runs before the namespaces.
fn eperm() -> bool {
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe {
            if geteuid() == 0 { setresuid(1000, 1000, 1000); }
            _exit((Sock::raw_open(RAW, ALL) != -EPERM || Sock::raw_open(DGRAM, IP) != -EPERM) as c_int)
        }
    }
    let mut st = -1;
    unsafe { waitpid(pid, &mut st, 0); }
    println!("eperm: {}", if st == 0 { "PASS" } else { "FAIL" });
    st == 0
}

/// Raw frames through the pair: what arrives is what was sent, and who it was for.
fn raw(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    for (what, dst, ty) in [("broadcast", [0xff; 6], BROADCAST), ("multicast", [1, 0, 0x5e, 1, 2, 3], MULTICAST),
                            ("host", n.mb, HOST), ("other host", [2, 9, 9, 9, 9, 9], OTHERHOST)] {
        let f = frame(dst, n.ma, TEST, what.as_bytes());
        c.eq(what, tx.send(&f, None), f.len() as i64);
        let mut want = sll(n.b, TEST, Some(n.ma));
        (want.hatype, want.pkttype) = (1, ty);
        c.eq(what, rx.recv(), Ok((f, want)));
    }
    // With an address, and through sendmsg from two pieces.
    let f = frame(n.mb, n.ma, TEST, &[7; 60]);
    let any = Sock::open(RAW, 0);
    c.eq("sendto", any.send(&f, Some(&sll(n.a, TEST, None))), 74);
    c.eq("sendto data", rx.recv().map(|x| x.0), Ok(f.clone()));
    let mut to = sll(n.a, TEST, None);
    let mut g = f.clone();
    let (h, t) = g.split_at_mut(10);
    let mut iov = [Iov { base: h.as_mut_ptr(), len: h.len() }, Iov { base: t.as_mut_ptr(), len: t.len() }];
    let m = Msg { name: &mut to as *mut Sll as *mut c_void, namelen: 20, iov: iov.as_mut_ptr(), iovlen: 2, control: core::ptr::null_mut(), controllen: 0, flags: 0 };
    c.eq("sendmsg", ret(unsafe { sendmsg(any.0, &m, 0) }), 74);
    c.eq("sendmsg data", rx.recv().map(|x| x.0), Ok(f));
}

/// SOCK_DGRAM: no header for the program; the kernel builds it from the address.
fn dgram(n: &Net, c: &mut Check) {
    let tx = Sock::open(DGRAM, 0);
    let rx = Sock::on(DGRAM, TEST, n.b);
    let see = Sock::on(RAW, TEST, n.b);
    c.eq("send", tx.send(b"payload", Some(&sll(n.a, TEST, Some(n.mb)))), 7);
    let mut want = sll(n.b, TEST, Some(n.ma));
    want.hatype = 1;
    c.eq("data", rx.recv(), Ok((b"payload".to_vec(), want)));
    c.eq("frame", see.recv().map(|x| x.0), Ok(frame(n.mb, n.ma, TEST, b"payload")));
}

/// Every protocol: both directions. One protocol: only what arrives. No protocol: nothing.
fn directions(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let (all, one, none) = (Sock::open(RAW, ALL), Sock::open(RAW, TEST), Sock::open(RAW, 0));
    let quiet = Sock::open(RAW, ALL);
    c.eq("ignore outgoing", quiet.set(SOL_PACKET, 23, &1i32), 0);
    let f = frame(n.mb, n.ma, TEST, b"both ways");
    tx.send(&f, None);
    // IPv6 sends frames of its own on new interfaces.
    let ours = |s: &Sock| loop {
        match s.recv() { Ok((d, a)) if d == f => return (a.pkttype, a.ifindex as u32), Ok(_) => {}, Err(_) => return (99, 0) }
    };
    c.eq("sent", ours(&all), (OUTGOING, n.a));
    c.eq("arrived", ours(&all), (HOST, n.b));
    c.eq("one protocol", ours(&one), (HOST, n.b));
    c.ok("one protocol sees more", one.quiet());
    c.eq("without outgoing", ours(&quiet), (HOST, n.b));
    c.ok("no protocol sees something", none.quiet());
}

/// Buffers that are too short, MSG_PEEK and FIONREAD.
fn lengths(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    let f = frame(n.mb, n.ma, TEST, &[5; 86]);
    for _ in 0..3 { tx.send(&f, None); }
    c.eq("peek", rx.recv_max(30, MSG_PEEK, 5000).map(|x| (x.0, x.2)), Ok((f[..30].to_vec(), 30)));
    let mut len = 0i32;
    unsafe { ioctl(rx.0, 0x541b, &mut len as *mut i32); }
    c.eq("FIONREAD", len, 100);
    c.eq("cut", rx.recv_max(30, 0, 5000).map(|x| x.2), Ok(30));
    c.eq("MSG_TRUNC", rx.recv_max(30, MSG_TRUNC, 5000).map(|x| x.2), Ok(100));
    let mut b = [0u8; 40];
    let mut iov = [Iov { base: b.as_mut_ptr(), len: 40 }];
    let mut m = Msg { name: core::ptr::null_mut(), namelen: 0, iov: iov.as_mut_ptr(), iovlen: 1, control: core::ptr::null_mut(), controllen: 0, flags: 0 };
    rx.poll(5000);
    c.eq("recvmsg", ret(unsafe { recvmsg(rx.0, &mut m, MSG_DONTWAIT) }), 40);
    c.eq("msg_flags", m.flags & MSG_TRUNC, MSG_TRUNC);
    c.eq("empty", rx.recv_max(30, 0, 0).map(|x| x.2), Err(-EAGAIN));
}

/// Classic filters.
fn filter(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    let i = |code, jt, jf, k| Insn { code, jt, jf, k };
    // Byte 14 is 'Y': keep 20 bytes.
    let p = [i(0x28, 0, 0, 12), i(0x15, 0, 3, TEST as u32), i(0x30, 0, 0, 14), i(0x15, 0, 1, b'Y' as u32), i(6, 0, 0, 20), i(6, 0, 0, 0)];
    c.eq("no filter to detach", rx.set(SOL_SOCKET, 27, &0i32), -ENOENT);
    c.eq("attach", rx.filter(&p), 0);
    for s in [b"No and no", b"Yes and y", b"nor this "] { tx.send(&frame(n.mb, n.ma, TEST, s), None); }
    c.eq("filtered", rx.recv().map(|x| x.0), Ok(frame(n.mb, n.ma, TEST, b"Yes an")));
    c.ok("filter lets others through", rx.quiet());
    c.eq("jump out", rx.filter(&[i(0x15, 9, 0, 1), i(6, 0, 0, 0)]), -EINVAL);
    c.eq("no return", rx.filter(&[i(0x28, 0, 0, 12)]), -EINVAL);
    c.eq("empty program", rx.filter(&[]), -EINVAL);
    // The packet's length, and a load behind its end, which drops it.
    c.eq("attach 2", rx.filter(&[i(0x80, 0, 0, 0), i(0x35, 0, 1, 100), i(0x20, 0, 0, 4000), i(6, 0, 0, 0xffff)]), 0);
    tx.send(&frame(n.mb, n.ma, TEST, &[1; 200]), None);
    tx.send(&frame(n.mb, n.ma, TEST, b"short"), None);
    c.eq("length", rx.recv().map(|x| x.0), Ok(frame(n.mb, n.ma, TEST, b"short")));
    c.eq("lock", rx.set(SOL_SOCKET, 44, &1i32), 0);
    c.eq("detach locked", rx.set(SOL_SOCKET, 27, &0i32), -EPERM);
    c.eq("attach locked", rx.filter(&p), -EPERM);
    c.eq("unlock", rx.set(SOL_SOCKET, 44, &0i32), -EPERM);
    // The ancillary words: protocol and packet type.
    let r2 = Sock::on(RAW, ALL, n.b);
    c.eq("attach 3", r2.filter(&[i(0x28, 0, 0, 0xffff_f000), i(0x15, 0, 3, TEST as u32), i(0x28, 0, 0, 0xffff_f004), i(0x15, 0, 1, BROADCAST as u32),
                                 i(6, 0, 0, 0xffff), i(6, 0, 0, 0)]), 0);
    tx.send(&frame(n.mb, n.ma, TEST, b"to one"), None);
    tx.send(&frame([0xff; 6], n.ma, TEST, b"to all"), None);
    c.eq("ancillary", r2.recv().map(|x| x.0), Ok(frame([0xff; 6], n.ma, TEST, b"to all")));
}

/// PACKET_STATISTICS counts what came and what had no room, and starts again when it is read.
fn statistics(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    c.eq("SO_RCVBUF", rx.set(SOL_SOCKET, 8, &8192i32), 0);
    c.ok("SO_RCVBUF value", rx.get::<1>(SOL_SOCKET, 8).is_ok_and(|v| v[0] == 16384));
    let f = frame(n.mb, n.ma, TEST, &[9; 1000]);
    for _ in 0..500 { tx.send(&f, None); }
    let (mut got, mut lost) = (0, 0);
    let t0 = Instant::now();
    while got < 500 && t0.elapsed() < Duration::from_secs(10) {
        let Ok([p, d]) = rx.get::<2>(SOL_PACKET, 6) else { break };
        (got, lost) = (got + p, lost + d);
        std::thread::sleep(Duration::from_millis(5));
    }
    c.eq("packets", got, 500);
    let mut kept = 0;
    while rx.recv_max(2048, 0, 0).is_ok() { kept += 1; }
    c.ok("nothing kept", kept > 0);
    c.eq("kept and lost", kept + lost, 500);
    c.eq("read twice", rx.get::<2>(SOL_PACKET, 6), Ok([0, 0]));
}

fn errors(n: &Net, c: &mut Check) {
    let s = Sock::open(RAW, TEST);
    let p = |a: &Sll| a as *const Sll as *const c_void;
    c.eq("type", Sock::raw_open(1, TEST), -ESOCKTNOSUPPORT);
    c.eq("unknown interface", s.bind(&sll(9999, TEST, None)), -ENODEV);
    c.eq("short address", ret(unsafe { bind(s.0, p(&sll(n.a, TEST, None)), 19) } as isize), -EINVAL);
    c.eq("other family", s.bind(&Sll { family: 2, ..sll(n.a, TEST, None) }), -EINVAL);
    c.eq("connect", ret(unsafe { connect(s.0, p(&sll(n.a, TEST, None)), 20) } as isize), -EOPNOTSUPP);
    c.eq("listen", ret(unsafe { listen(s.0, 1) } as isize), -EOPNOTSUPP);
    let f = frame(n.mb, n.ma, TEST, b"x");
    c.eq("no interface", s.send(&f, None), -ENXIO);
    c.eq("send to unknown", s.send(&f, Some(&sll(9999, TEST, None))), -ENXIO);
    c.eq("bind", s.bind(&sll(n.a, 0, None)), 0);
    let mut want = sll(n.a, TEST, Some(n.ma));
    want.hatype = 1;
    c.eq("name", s.name(), (want, 18));
    c.eq("too long", s.send(&frame(n.mb, n.ma, TEST, &[0; 1501]), None), -EMSGSIZE);
    let (rx, longest) = (Sock::on(RAW, TEST, n.b), frame(n.mb, n.ma, TEST, &[8; 1500]));
    c.eq("longest", s.send(&longest, None), 1514);
    c.ok("longest: not what was sent", rx.recv().is_ok_and(|x| x.0 == longest));
    c.eq("no header", s.send(&[0; 13], None), -EINVAL);
    c.eq("SO_TYPE", s.get::<1>(SOL_SOCKET, 3), Ok([RAW as u32]));
    c.eq("SO_DOMAIN", s.get::<1>(SOL_SOCKET, 39), Ok([AF_PACKET as u32]));
    c.eq("SO_PROTOCOL", s.get::<1>(SOL_SOCKET, 38), Ok([0]));
}

/// PACKET_ADD_MEMBERSHIP and its opposite.
fn membership(n: &Net, c: &mut Check) {
    let s = Sock::on(RAW, TEST, n.b);
    // struct packet_mreq: ifindex, type, length, address.
    let mr = |i: u32, ty: u16, a: &[u8]| {
        let mut b = [0u8; 16];
        b[..4].copy_from_slice(&i.to_ne_bytes());
        b[4..6].copy_from_slice(&ty.to_ne_bytes());
        b[6..8].copy_from_slice(&(a.len() as u16).to_ne_bytes());
        b[8..8 + a.len()].copy_from_slice(a);
        b
    };
    for (what, m) in [("promiscuous", mr(n.b, 1, &[])), ("all multicast", mr(n.b, 2, &[])), ("group", mr(n.b, 0, &[1, 0, 0x5e, 0, 0, 77]))] {
        c.eq(what, s.set(SOL_PACKET, 1, &m), 0);
        c.eq(what, s.set(SOL_PACKET, 1, &m), 0);
        c.eq(what, s.set(SOL_PACKET, 2, &m), 0);
        c.eq(what, s.set(SOL_PACKET, 2, &m), 0);
        // One that isn't there is no error.
        c.eq(what, s.set(SOL_PACKET, 2, &m), 0);
    }
    c.eq("unknown interface", s.set(SOL_PACKET, 1, &mr(9999, 1, &[])), -ENODEV);
}

/// PACKET_AUXDATA and SO_TIMESTAMPNS.
fn control(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    c.eq("auxdata", rx.set(SOL_PACKET, 8, &1i32), 0);
    c.eq("timestamp", rx.set(SOL_SOCKET, 35, &1i32), 0);
    tx.send(&frame(n.mb, n.ma, TEST, &[3; 50]), None);
    rx.poll(5000);
    let mut b = [0u8; 100];
    let mut ctl = [0u64; 16];
    let mut iov = [Iov { base: b.as_mut_ptr(), len: 100 }];
    let mut m = Msg { name: core::ptr::null_mut(), namelen: 0, iov: iov.as_mut_ptr(), iovlen: 1, control: ctl.as_mut_ptr() as *mut c_void, controllen: 128, flags: 0 };
    c.eq("recvmsg", ret(unsafe { recvmsg(rx.0, &mut m, MSG_DONTWAIT) }), 64);
    let d: Vec<u8> = ctl.iter().flat_map(|w| w.to_ne_bytes()).take(m.controllen).collect();
    let word = |o: usize| u32::from_ne_bytes(d[o..o + 4].try_into().unwrap());
    let (mut at, mut aux, mut time) = (0, false, false);
    while at + 16 <= d.len() {
        let len = word(at) as usize;
        if len < 16 || at + len > d.len() { break; }
        match (word(at + 8), word(at + 12)) {
            (263, 8) => {
                aux = true;
                c.eq("aux size", len, 36);
                c.eq("tp_status", word(at + 16) & 1, 1);
                c.eq("tp_len, tp_snaplen", (word(at + 20), word(at + 24)), (64, 64));
                c.eq("tp_mac, tp_net", word(at + 28).to_ne_bytes(), [0, 0, 14, 0]);
            }
            (1, 35) => {
                time = true;
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                c.ok("time", now.abs_diff(word(at + 16) as u64) <= 10);
            }
            _ => {}
        }
        at += (len + 7) & !7;
    }
    c.ok("no auxdata", aux);
    c.ok("no timestamp", time);
}

/// The mapping of a ring.
struct Map(*mut u8, usize);
impl Map {
    fn try_new(s: &Sock, len: usize) -> Result<Map, i64> {
        let p = unsafe { mmap(core::ptr::null_mut(), len, 3, 1, s.0, 0) };
        if p as isize == -1 { Err(err()) } else { Ok(Map(p as *mut u8, len)) }
    }
    fn u32(&self, o: usize) -> u32 { assert!(o + 4 <= self.1); unsafe { (self.0.add(o) as *const u32).read_volatile() } }
    fn u16(&self, o: usize) -> usize { assert!(o + 2 <= self.1); unsafe { (self.0.add(o) as *const u16).read_volatile() as usize } }
    fn status(&self, o: usize) -> &AtomicU32 { assert!(o + 4 <= self.1); unsafe { &*(self.0.add(o) as *const AtomicU32) } }
    fn bytes(&self, o: usize, n: usize) -> Vec<u8> { assert!(o + n <= self.1); (o..o + n).map(|i| unsafe { self.0.add(i).read_volatile() }).collect() }
}
impl Drop for Map { fn drop(&mut self) { unsafe { munmap(self.0 as *mut c_void, self.1); } } }

/// PACKET_RX_RING with TPACKET_V2: 8 frames of 2048 bytes in 4 blocks.
fn ring_v2(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    let mut h = [1u32];
    let mut l = 4u32;
    unsafe { getsockopt(rx.0, SOL_PACKET, 11, h.as_mut_ptr() as *mut c_void, &mut l); }
    c.eq("PACKET_HDRLEN", h, [32]);
    c.eq("version 9", rx.set(SOL_PACKET, 10, &9i32), -EINVAL);
    c.eq("version", rx.set(SOL_PACKET, 10, &1i32), 0);
    c.eq("mmap without a ring", Map::try_new(&rx, 16384).err(), Some(-EINVAL));
    for (what, r) in [("block size", [4000u32, 4, 2000, 8]), ("frame size", [4096, 4, 2040, 8]), ("small frames", [4096, 4, 48, 340]), ("frames", [4096, 4, 2048, 9])] {
        c.eq(what, rx.set(SOL_PACKET, 5, &r), -EINVAL);
    }
    let req = [4096u32, 4, 2048, 8];
    c.eq("ring", rx.set(SOL_PACKET, 5, &req), 0);
    c.eq("second ring", rx.set(SOL_PACKET, 5, &req), -EBUSY);
    c.eq("version with a ring", rx.set(SOL_PACKET, 10, &2i32), -EBUSY);
    c.eq("wrong length", Map::try_new(&rx, 8192).err(), Some(-EINVAL));
    let m = match Map::try_new(&rx, 16384) { Ok(m) => m, Err(e) => { c.eq("mmap", e, 0); return; } };
    c.eq("poll, empty", rx.poll(0), 0);
    // More than there is room for; the ring starts at its first frame.
    let f = |i: u8| frame(n.mb, n.ma, TEST, &vec![i; 100 + i as usize]);
    for i in 0..12 { tx.send(&f(i), None); }
    let mut st = [0, 0];
    let t0 = Instant::now();
    while st[0] < 12 && t0.elapsed() < Duration::from_secs(5) {
        let s = rx.get::<2>(SOL_PACKET, 6).unwrap_or([99, 0]);
        st = [st[0] + s[0], st[1] + s[1]];
    }
    c.eq("statistics", st, [12, 4]);
    c.eq("poll", rx.poll(5000), 1);
    for i in 0..8usize {
        let (o, want) = (i * 2048, f(i as u8));
        c.eq("tp_status", m.status(o).load(SeqCst) & 1, 1);
        c.eq("tp_len, tp_snaplen", (m.u32(o + 4) as usize, m.u32(o + 8) as usize), (want.len(), want.len()));
        c.eq("tp_mac, tp_net", (m.u16(o + 12), m.u16(o + 14)), (66, 80));
        c.eq("frame", m.bytes(o + 66, want.len()) == want, true);
        c.eq("sockaddr_ll", (m.u16(o + 32), m.u32(o + 36), m.bytes(o + 44, 6)), (AF_PACKET as usize, n.b, n.ma.to_vec()));
        m.status(o).store(0, SeqCst);
    }
    c.eq("poll, read", rx.poll(0), 0);
    tx.send(&f(50), None);
    c.eq("poll, next", rx.poll(5000), 1);
    c.eq("next", m.bytes(66, 164) == f(50), true);
    c.eq("drop while mapped", rx.set(SOL_PACKET, 5, &[0u32; 4]), -EBUSY);
    drop(m);
    c.eq("drop", rx.set(SOL_PACKET, 5, &[0u32; 4]), 0);
    tx.send(&f(3), None);
    c.eq("recv again", rx.recv().map(|x| x.0), Ok(f(3)));
    // A mapping outlives its socket.
    c.eq("ring again", rx.set(SOL_PACKET, 5, &req), 0);
    if let Ok(m) = Map::try_new(&rx, 16384) {
        tx.send(&f(9), None);
        rx.poll(5000);
        drop(rx);
        c.eq("after close", m.bytes(66, 123) == f(9), true);
    } else { c.ok("mmap again", false); }
}

/// PACKET_RX_RING with TPACKET_V3: 4 blocks of 8 KB, closed when they are full or after 40 ms.
fn ring_v3(n: &Net, c: &mut Check) {
    const BLOCK: usize = 8192;
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    c.eq("version", rx.set(SOL_PACKET, 10, &2i32), 0);
    c.eq("ring", rx.set(SOL_PACKET, 5, &[BLOCK as u32, 4, 2048, 16, 40, 0, 0]), 0);
    let m = match Map::try_new(&rx, BLOCK * 4) { Ok(m) => m, Err(e) => { c.eq("mmap", e, 0); return; } };
    let f = |i: u32| frame(n.mb, n.ma, TEST, &[&i.to_ne_bytes()[..], &[7; 900]].concat());
    let number = |d: &[u8]| u32::from_ne_bytes(d[14..18].try_into().unwrap());
    // The next block's packets.
    let (mut at, mut seq) = (0, 0u32);
    let mut block = |c: &mut Check, ms: u64| -> Option<(u32, Vec<Vec<u8>>)> {
        let o = at * BLOCK;
        let t0 = Instant::now();
        while m.status(o + 8).load(SeqCst) & 1 == 0 {
            if t0.elapsed() > Duration::from_millis(ms) { return None; }
            rx.poll(20);
        }
        let st = m.status(o + 8).load(SeqCst);
        c.eq("version, offset_to_priv", (m.u32(o), m.u32(o + 4)), (2, 48));
        c.ok("seq_num", m.u32(o + 24) == seq + 1);
        seq = m.u32(o + 24);
        let mut v = Vec::new();
        let mut p = o + m.u32(o + 16) as usize;
        for i in 0..m.u32(o + 12) {
            c.eq("tp_mac, tp_net", (m.u16(p + 24), m.u16(p + 26)), (82, 96));
            v.push(m.bytes(p + 82, m.u32(p + 12) as usize));
            let next = m.u32(p) as usize;
            c.eq("last packet", next == 0, i + 1 == m.u32(o + 12));
            p += next;
        }
        m.status(o + 8).store(0, SeqCst);
        at = (at + 1) % 4;
        Some((st, v))
    };
    for i in 0..3 { tx.send(&f(i), None); }
    let mut got = Vec::new();
    while got.len() < 3 {
        let Some((st, v)) = block(c, 5000) else { break };
        c.eq("closed by its time", st & 0x20, 0x20);
        got.extend(v);
    }
    c.eq("packets", got == [f(0), f(1), f(2)], true);
    // Too many: what is kept is the beginning, and the ring goes on once it is read.
    let _ = rx.get::<3>(SOL_PACKET, 6);
    for i in 0..100 { tx.send(&f(i), None); }
    let mut st = [0; 3];
    let t0 = Instant::now();
    while st[0] < 100 && t0.elapsed() < Duration::from_secs(5) {
        let s = rx.get::<3>(SOL_PACKET, 6).unwrap_or([999, 0, 0]);
        st = [st[0] + s[0], st[1] + s[1], st[2] + s[2]];
    }
    c.eq("counted", st[0], 100);
    c.ok("dropped, frozen", st[1] > 0 && st[2] > 0);
    let mut got = Vec::new();
    while let Some((_, v)) = block(c, 300) { got.extend(v); }
    c.eq("kept", got.len() as u32, 100 - st[1]);
    c.ok("order", got.iter().enumerate().all(|(i, d)| *d == f(i as u32)));
    tx.send(&f(500), None);
    let next = block(c, 5000).map(|(_, v)| v.iter().map(|d| number(d)).collect::<Vec<_>>());
    c.eq("goes on", next, Some(vec![500]));
}

/// A program that waits in recv or poll is woken.
fn wakes(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    let f = frame(n.mb, n.ma, TEST, b"wake up");
    for blocking in [true, false] {
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                let t0 = Instant::now();
                let r = if blocking { rx.recv_max(200, 0, -1).map(|x| x.0) } else { rx.recv().map(|x| x.0) };
                (r, t0.elapsed())
            });
            std::thread::sleep(Duration::from_millis(150));
            tx.send(&f, None);
            let (r, t) = h.join().unwrap();
            c.eq("data", r, Ok(f.clone()));
            c.ok("late", t < Duration::from_millis(1500));
        });
    }
}

/// The interface goes down: an error, once.
fn down(n: &Net, c: &mut Check) {
    let tx = Sock::on(RAW, 0, n.a);
    let rx = Sock::on(RAW, TEST, n.b);
    c.ok("set down", set_up("vb", false));
    c.ok("no POLLERR", rx.poll(5000) & 8 != 0);
    c.eq("recv", rx.recv_max(100, 0, 0).map(|x| x.2), Err(-ENETDOWN));
    c.eq("recv again", rx.recv_max(100, 0, 0).map(|x| x.2), Err(-EAGAIN));
    c.eq("send", rx.send(&frame(n.ma, n.mb, TEST, b"x"), None), -ENETDOWN);
    c.ok("set up", set_up("vb", true));
    let f = frame(n.mb, n.ma, TEST, b"up again");
    // The other end needs a moment to see its carrier.
    let t0 = Instant::now();
    let mut r = Err(0);
    while r.is_err() && t0.elapsed() < Duration::from_secs(5) {
        tx.send(&f, None);
        r = rx.recv_max(100, 0, 100).map(|x| x.0);
    }
    c.eq("after up", r, Ok(f));
}

/// Loopback: a packet is seen when it leaves and when it arrives, under a header of zeros.
fn loopback(_: &Net, c: &mut Check) {
    let lo = index("lo");
    let (all, ip, cooked) = (Sock::on(RAW, ALL, lo), Sock::on(RAW, IP, lo), Sock::on(DGRAM, IP, lo));
    let r = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = r.local_addr().unwrap().port();
    let _ = s.send_to(b"through lo", r.local_addr().unwrap());
    // Our datagram: IPv4 header at `at`.
    let ours = |s: &Sock, at: usize| loop {
        match s.recv() {
            Ok((d, a)) if d.len() == at + 38 && d[at + 9] == 17 && d[at + 22..at + 24] == port.to_be_bytes() && d.ends_with(b"through lo") =>
                return (a.pkttype, a.hatype, a.halen, d[..at].to_vec()),
            Ok(_) => {}
            Err(_) => return (99, 0, 0, Vec::new()),
        }
    };
    let mut head = vec![0u8; 14];
    head[12] = 8;
    c.eq("leaves", ours(&all, 14), (OUTGOING, 772, 6, head.clone()));
    c.eq("arrives", ours(&all, 14), (HOST, 772, 6, head.clone()));
    c.eq("one protocol", ours(&ip, 14), (HOST, 772, 6, head));
    c.eq("cooked", ours(&cooked, 0), (HOST, 772, 6, Vec::new()));
    let mut b = [0u8; 64];
    let _ = r.set_read_timeout(Some(Duration::from_secs(5)));
    c.eq("the datagram itself", r.recv(&mut b).unwrap_or(0), 10);
}

/// The stack at the other end answers an ARP request (what arping does).
fn arp(n: &Net, c: &mut Check) {
    c.ok("address", ifreq("vb", 0x8916, &[2, 0, 0, 0, 10, 77, 0, 2]).is_ok());
    c.ok("netmask", ifreq("vb", 0x891c, &[2, 0, 0, 0, 255, 255, 255, 0]).is_ok());
    let s = Sock::on(DGRAM, ARP, n.a);
    let mut q = vec![0, 1, 8, 0, 6, 4, 0, 1];
    q.extend(n.ma); q.extend([10, 77, 0, 1]); q.extend([0; 6]); q.extend([10, 77, 0, 2]);
    let mut got = false;
    for _ in 0..5 {
        c.eq("send", s.send(&q, Some(&sll(n.a, ARP, Some([0xff; 6])))), 28);
        while let Ok((d, a, _)) = s.recv_max(100, 0, 1000) {
            if d.len() >= 28 && d[6..8] == [0, 2] && d[14..18] == [10, 77, 0, 2] {
                c.eq("sender", (&d[8..14], &a.addr[..6]), (&n.mb[..], &n.mb[..]));
                got = true;
                break;
            }
        }
        if got { break; }
    }
    c.ok("no answer", got);
}

/// A socket of another network namespace sees nothing of ours.
fn namespaces(n: &Net, c: &mut Check) {
    let mut p = [[0; 2]; 2];
    unsafe { pipe(p[0].as_mut_ptr()); pipe(p[1].as_mut_ptr()); }
    let mut ch = [0u8; 1];
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe {
            if unshare(0x4000_0000) != 0 { _exit(2); }
            let s = Sock::open(RAW, ALL);
            write(p[0][1], b"r".as_ptr() as *const c_void, 1);
            read(p[1][0], ch.as_mut_ptr() as *mut c_void, 1);
            let none = s.quiet();
            // Nor can it bind to an interface that only we have.
            let bound = s.bind(&sll(n.b, ALL, None));
            _exit(!(none && bound == -ENODEV) as c_int)
        }
    }
    unsafe { read(p[0][0], ch.as_mut_ptr() as *mut c_void, 1); }
    let tx = Sock::on(RAW, 0, n.a);
    for _ in 0..10 { tx.send(&frame(n.mb, n.ma, TEST, b"private"), None); }
    let mut st = -1;
    unsafe {
        write(p[1][1], b"g".as_ptr() as *const c_void, 1);
        waitpid(pid, &mut st, 0);
        for q in p { close(q[0]); close(q[1]); }
    }
    c.eq("child", st, 0);
}

/// What a packet socket sends counts for both ends of the pair.
fn counters(n: &Net, c: &mut Check) {
    let get = |i: usize| -> (u64, u64) {
        let t = std::fs::read_to_string("/proc/net/dev").unwrap_or_default();
        let name = ["va:", "vb:"][i];
        let Some(l) = t.lines().find_map(|l| l.trim_start().strip_prefix(name)) else { return (0, 0) };
        let w: Vec<u64> = l.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        // Received and sent packets.
        (w.get(1).copied().unwrap_or(0), w.get(9).copied().unwrap_or(0))
    };
    let (tx, rx) = (Sock::on(RAW, 0, n.a), Sock::on(RAW, TEST, n.b));
    let old = (get(0).1, get(1).0);
    for _ in 0..5 { tx.send(&frame(n.mb, n.ma, TEST, b"count me"), None); }
    for _ in 0..5 { c.ok("frame lost", rx.recv().is_ok()); }
    c.ok("sent", get(0).1 >= old.0 + 5);
    c.ok("received", get(1).0 >= old.1 + 5);
}

/// /proc/net/packet lists the socket.
fn proc_file(n: &Net, c: &mut Check) {
    let _s = Sock::on(DGRAM, TEST, n.b);
    let t = std::fs::read_to_string("/proc/net/packet").unwrap_or_default();
    c.ok("header", t.starts_with("sk "));
    // sk, references, type, protocol, interface, running, ...
    let hit = t.lines().skip(1).filter(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        w.len() == 9 && w[2] == "2" && w[3] == "88b5" && w[4] == n.b.to_string() && w[5] == "1"
    }).count();
    c.eq("lines", hit, 1);
}

/// A socket whose last holder is a message that nobody receives goes with the message, not some time later.
fn in_message(n: &Net, c: &mut Check) {
    let listed = |ino: &str| std::fs::read_to_string("/proc/net/packet").unwrap_or_default().lines().any(|l| l.split_whitespace().last() == Some(ino));
    let (mut before, mut after) = (0, 0);
    for _ in 0..20 {
        let s = Sock::on(DGRAM, TEST, n.b);
        let link = std::fs::read_link(format!("/proc/self/fd/{}", s.0)).unwrap_or_default().to_string_lossy().into_owned();
        let ino = link.trim_start_matches("socket:[").trim_end_matches(']');
        let mut v = [-1; 2];
        c.eq("socketpair", ret(unsafe { socketpair(1, DGRAM, 0, v.as_mut_ptr()) } as isize), 0);
        let pair = v.map(Sock);
        // SOL_SOCKET, SCM_RIGHTS, one descriptor.
        let mut ctl = [20u64, 1 | 1 << 32, s.0 as u64];
        let mut b = [0u8; 1];
        let mut iov = Iov { base: b.as_mut_ptr(), len: 1 };
        let m = Msg { name: core::ptr::null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, control: ctl.as_mut_ptr() as *mut c_void, controllen: 24, flags: 0 };
        c.eq("sendmsg", ret(unsafe { sendmsg(pair[0].0, &m, 0) }), 1);
        drop(s);
        before += listed(ino) as i32;
        drop(pair);
        after += listed(ino) as i32;
    }
    c.eq("listed while the message waits", before, 20);
    c.eq("listed after the message", after, 0);
}

/// Limits for each user are LeandrOS's own; everything else holds on Linux too.
fn on_leandros() -> bool { let v = unsafe { getauxval(256) }; v != 0 && v != 0xffff_ffff }

/// Try for some seconds: what was closed may be given back a little later.
fn soon(mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    loop {
        if f() { return true; }
        if t0.elapsed() > Duration::from_secs(5) { return false; }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Many sockets and long filters: a user gets a share of them, all of those work, and closing gives them back.
fn share(n: &Net, c: &mut Check) {
    let mut v: Vec<Sock> = Vec::new();
    let mut last = 0;
    while v.len() < 400 {
        last = Sock::raw_open(RAW, 0);
        if last < 0 { break; }
        v.push(Sock(last as c_int));
    }
    if on_leandros() { c.eq("one more than the share", last, -ENOBUFS); }
    c.ok("fewer than 200 sockets", v.len() >= 200);
    c.eq("bind", v.iter().filter(|s| s.bind(&sll(n.b, TEST, None)) != 0).count(), 0);
    let tx = v.pop().unwrap();
    c.eq("bind the sender", tx.bind(&sll(n.a, TEST, None)), 0);
    c.ok("send", tx.send(&frame(n.mb, n.ma, TEST, b"to all"), None) > 0);
    c.eq("without the frame", v.iter().filter(|s| s.recv_max(100, 0, 5000).is_err()).count(), 0);
    // The longest filter there is: 4096 instructions that load a constant, and accept.
    let mut f: Vec<Insn> = (0..4095).map(|k| Insn { code: 0, jt: 0, jf: 0, k }).collect();
    f.push(Insn { code: 6, jt: 0, jf: 0, k: 0xffff });
    let r: Vec<i64> = v.iter().take(20).map(|s| s.filter(&f)).collect();
    let ok = r.iter().take_while(|&&e| e == 0).count();
    c.ok("fewer than 16 long filters", ok >= 16);
    c.ok("another error than ENOMEM", r[ok..].iter().all(|&e| e == -ENOMEM));
    if on_leandros() { c.ok("no limit for filters", ok < 20); }
    drop(v);
    c.ok("not given back", soon(|| (0..200).map(|_| Sock::raw_open(RAW, 0)).filter(|&s| s >= 0).map(|s| Sock(s as c_int)).collect::<Vec<_>>().len() == 200));
    let s = Sock::open(RAW, 0);
    c.ok("filter share not given back", soon(|| s.filter(&f) == 0));
}

/// The pages of a ring whose socket is closed count for the user until they are unmapped too.
fn ring_mapped(_: &Net, c: &mut Check) {
    const LEN: usize = 1 << 20;
    let ring = || -> Result<Map, i64> {
        let s = Sock::open(RAW, 0);
        let v = s.set(SOL_PACKET, 10, &1i32);
        if v != 0 { return Err(v); }
        match s.set(SOL_PACKET, 5, &[4096u32, (LEN / 4096) as u32, 2048, (LEN / 2048) as u32]) { 0 => Map::try_new(&s, LEN), e => Err(e) }
    };
    let mem: usize = std::fs::read_to_string("/proc/meminfo").unwrap_or_default().lines().find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|l| l.split_whitespace().next()?.parse().ok()).unwrap_or(0) * 1024;
    // Twice what one user can have.
    let max = if on_leandros() { mem / 16 / LEN } else { 16 };
    let mut v = Vec::new();
    let mut e = 0;
    while v.len() < max { match ring() { Ok(m) => v.push(m), Err(x) => { e = x; break; } } }
    c.ok("fewer than 8 rings", v.len() >= 8);
    c.ok("ring not zeroed", v.iter().all(|m| m.u32(0) == 0 && m.u32(LEN - 4) == 0));
    if on_leandros() { c.eq("closed rings that are mapped", e, -ENOMEM); }
    drop(v);
    c.ok("not given back", soon(|| ring().is_ok()));
}

/// Sockets come and go while frames pass.
fn churn(n: &Net, c: &mut Check) {
    static STOP: AtomicBool = AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                let tx = Sock::on(RAW, 0, n.a);
                let f = frame(n.mb, n.ma, TEST, &[4; 300]);
                while !STOP.load(SeqCst) { tx.send(&f, None); }
            });
        }
        let mut seen = 0;
        for i in 0..300 {
            let rx = Sock::on(if i % 2 == 0 { RAW } else { DGRAM }, if i % 3 == 0 { ALL } else { TEST }, n.b);
            if rx.recv_max(2048, 0, 2000).is_ok() { seen += 1; }
        }
        STOP.store(true, SeqCst);
        c.eq("sockets with a frame", seen, 300);
    });
}

/// The interface is deleted. Last: the pair is gone afterwards.
fn removed(n: &Net, c: &mut Check) {
    let rx = Sock::on(RAW, TEST, n.b);
    c.eq("delete", rtnl(17, 0, &ifinfo(n.a)), 0);
    c.ok("no POLLERR", rx.poll(5000) & 8 != 0);
    c.eq("recv", rx.recv_max(100, 0, 0).map(|x| x.2), Err(-ENETDOWN));
    c.eq("interface", rx.name().0.ifindex, -1);
    c.eq("send", rx.send(&frame(n.ma, n.mb, TEST, b"x"), None), -ENXIO);
}

fn main() {
    let only = std::env::args().nth(1);
    let want = |n: &str| only.as_deref().is_none_or(|o| o == n);
    let mut failures = 0;
    if want("eperm") && !eperm() { failures += 1; }
    let Some(net) = enter() else {
        println!("--- pkttest done --- failures={}", failures + 1);
        std::process::exit(1);
    };
    let tests: &[(&str, fn(&Net, &mut Check))] = &[
        ("raw", raw), ("dgram", dgram), ("directions", directions), ("lengths", lengths), ("filter", filter),
        ("statistics", statistics), ("errors", errors), ("membership", membership), ("control", control), ("ring_v2", ring_v2), ("ring_v3", ring_v3), ("wakes", wakes),
        ("down", down), ("loopback", loopback), ("arp", arp), ("namespaces", namespaces), ("proc", proc_file), ("in_message", in_message), ("counters", counters), ("share", share), ("ring_mapped", ring_mapped),
        ("churn", churn),
        ("removed", removed),
    ];
    for (name, f) in tests {
        if !want(name) { continue; }
        let mut c = Check(Vec::new());
        c.ok("frames of the test before don't arrive", settle(&net));
        f(&net, &mut c);
        println!("{}: {}{}", name, if c.0.is_empty() { "PASS" } else { "FAIL " }, c.0.join("; "));
        failures += !c.0.is_empty() as i32;
    }
    println!("--- pkttest done --- failures={}", failures);
    std::process::exit((failures != 0) as i32);
}
