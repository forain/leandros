//! DNS over UDP, the libc resolver, connect(AF_UNSPEC).

use std::ffi::{CStr, CString};
use std::time::Instant;

use crate::sys::*;

/// A DNS A query for `name`.
pub fn dns_query(id: u16, name: &str) -> Vec<u8> {
    let mut q = vec![(id >> 8) as u8, id as u8, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]; // RD, QD=1
    for l in name.split('.').filter(|l| !l.is_empty()) {
        q.push(l.len() as u8);
        q.extend_from_slice(l.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]); // A, IN
    q
}

/// The number of answers, if `r` is a good reply to query `id`.
pub fn dns_ok(r: &[u8], id: u16) -> Option<u16> {
    if r.len() < 12 || u16::from_be_bytes([r[0], r[1]]) != id || r[2] & 0x80 == 0 || r[3] & 0x0f != 0 { return None; }
    Some(u16::from_be_bytes([r[6], r[7]]))
}

pub fn dns_raw(dns: &str, name: &str) {
    const N: &str = "udp_dns_raw";
    let s = match Sock::udp() { Ok(s) => s, Err(e) => return fail(N, format!("socket: {}", strerror(e))) };
    let to = sin4(dns, 53);
    let id = (pid().wrapping_mul(31).wrapping_add(7)) as u16;
    let q = dns_query(id, name);
    let mut r = [0u8; 1500];
    for _ in 0..3 {
        if s.sendto(&q, &to) != q.len() as isize { return fail(N, format!("sendto: {}", last())); }
        let t0 = Instant::now();
        while ms_since(t0) < 2000 {
            if s.poll(libc::POLLIN, (2000 - ms_since(t0)).max(0) as i32).0 <= 0 { continue; }
            let n = s.recv(&mut r, libc::MSG_DONTWAIT);
            if let Some(an) = dns_ok(&r[..n.max(0) as usize], id) {
                println!("{N}: {name} via {dns}: {an} answers, {n} bytes");
                return if an > 0 { pass(N) } else { fail(N, "no answers") };
            }
        }
    }
    fail(N, format!("no reply from {dns}:53 in 3 x 2 s"));
}

pub fn getaddrinfo(name: &str) {
    const N: &str = "udp_getaddrinfo";
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_INET;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    let t0 = Instant::now();
    let host = CString::new(name).unwrap_or_default();
    let r = unsafe { libc::getaddrinfo(host.as_ptr(), c"80".as_ptr(), &hints, &mut res) };
    if r != 0 {
        let why = unsafe { CStr::from_ptr(libc::gai_strerror(r)) }.to_string_lossy();
        return fail(N, format!("getaddrinfo({name}): {why}"));
    }
    let ip = unsafe { let ip = ip_str(&*(*res).ai_addr.cast::<libc::sockaddr_in>()); libc::freeaddrinfo(res); ip };
    println!("{N}: {name} -> {ip} in {} ms", ms_since(t0));
    pass(N);
}

/// connect(AF_UNSPEC) disconnects an inet socket (Linux): UDP forgets the peer and drops an auto-bound port, TCP stays inet.
pub fn connect_unspec() {
    fn run() -> Result<(), String> {
        let mut un: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        un.sin_family = libc::AF_UNSPEC as _;
        let u = Sock::udp().map_err(|e| format!("udp setup: {}", strerror(e)))?;
        if u.bind(&sin4("127.0.0.1", 0)) < 0 || u.connect(&sin4("127.0.0.1", 9)) < 0 { return Err(format!("udp setup: {}", last())); }
        if u.connect(&un) != 0 { return Err(format!("udp connect(AF_UNSPEC): {}", last())); }
        let mut q: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut l = std::mem::size_of_val(&q) as libc::socklen_t;
        if unsafe { libc::getpeername(u.fd(), (&mut q as *mut libc::sockaddr_in).cast(), &mut l) } == 0 || errno() != libc::ENOTCONN {
            return Err("udp still has a peer after AF_UNSPEC".into());
        }
        if u.local_port() != 0 { return Err(format!("udp bind(0) port {} kept after AF_UNSPEC (Linux drops it)", u.local_port())); }
        let t = Sock::tcp().map_err(|e| format!("tcp connect(AF_UNSPEC) on a fresh socket: {}", strerror(e)))?;
        if t.connect(&un) != 0 { return Err(format!("tcp connect(AF_UNSPEC) on a fresh socket: {}", last())); }
        Ok(())
    }
    verdict("connect_unspec", run());
}
