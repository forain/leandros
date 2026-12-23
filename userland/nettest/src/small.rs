//! read(2) of nothing, and the interface a datagram came in on.

use crate::sys::{errno, last, sin4, strerror, verdict, Sock};

macro_rules! check { ($c:expr, $($a:tt)*) => { if !$c { return Err(format!($($a)*)); } } }

/// read(2) and readv(2) of 0 bytes return at once and leave the datagram; recv(2) of 0 bytes takes it.
pub fn empty_read() {
    fn one(rx: &Sock, tx: &Sock) -> Result<(), String> {
        let mut b = [0u8; 8];
        let nothing = || unsafe {
            let v = [libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 }; 2];
            (libc::read(rx.fd(), std::ptr::null_mut(), 0), libc::readv(rx.fd(), v.as_ptr(), 2))
        };
        // The socket blocks: a call that waits here never comes back.
        let r = nothing();
        check!(r == (0, 0), "with nothing queued: {r:?}, {}", last());
        check!(tx.send(b"one", 0) == 3 && tx.send(b"two", 0) == 3, "send: {}", last());
        check!(rx.poll(libc::POLLIN, 3000).0 == 1, "nothing arrived");
        let r = nothing();
        check!(r == (0, 0), "with two queued: {r:?}, {}", last());
        let n = rx.recv(&mut b, libc::MSG_DONTWAIT);
        check!(n == 3 && &b[..3] == b"one", "the first datagram is gone: {n}");
        let n = rx.recv(&mut b[..0], libc::MSG_DONTWAIT);
        check!(n == 0, "recv of 0 bytes: {n}, {}", last());
        let n = rx.recv(&mut b, libc::MSG_DONTWAIT);
        check!(n < 0 && errno() == libc::EAGAIN, "recv of 0 bytes left the second datagram: {n}");
        Ok(())
    }
    verdict("empty_read", (|| {
        let (rx, tx) = (Sock::udp().map_err(strerror)?, Sock::udp().map_err(strerror)?);
        check!(rx.bind(&sin4("127.0.0.1", 0)) == 0, "bind: {}", last());
        check!(tx.connect(&sin4("127.0.0.1", rx.local_port())) == 0, "connect: {}", last());
        one(&rx, &tx).map_err(|e| format!("UDP: {e}"))?;
        let mut p = [0i32; 2];
        check!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, p.as_mut_ptr()) } == 0, "socketpair: {}", last());
        one(&Sock::from_raw(p[0]), &Sock::from_raw(p[1])).map_err(|e| format!("AF_UNIX: {e}"))
    })());
}

/// ioctl with an ifreq for `name`; `put` goes behind the name.
fn ifreq(fd: i32, cmd: u32, name: &str, put: &[u8]) -> Result<(), String> {
    let mut r = [0u8; 40];
    r[..name.len()].copy_from_slice(name.as_bytes());
    r[16..16 + put.len()].copy_from_slice(put);
    if unsafe { libc::ioctl(fd, cmd as _, r.as_mut_ptr()) } < 0 { Err(format!("ioctl {cmd:#x} of {name}: {}", last())) } else { Ok(()) }
}

/// IP_PKTINFO's interface number and destination of the next datagram.
fn pktinfo(s: &Sock) -> Result<(u32, [u8; 4]), String> {
    check!(s.poll(libc::POLLIN, 3000).0 == 1, "nothing arrived");
    let (mut b, mut c) = ([0u8; 16], [0u64; 8]);
    let mut iv = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: b.len() };
    let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
    h.msg_iov = &mut iv;
    h.msg_iovlen = 1;
    h.msg_control = c.as_mut_ptr().cast();
    h.msg_controllen = 64;
    let n = unsafe { libc::recvmsg(s.fd(), &mut h, libc::MSG_DONTWAIT) };
    check!(n == 2 && h.msg_controllen as usize >= 28, "recvmsg: {n} bytes, {} of control: {}", h.msg_controllen, last());
    let b: Vec<u8> = c.iter().flat_map(|w| w.to_ne_bytes()).collect();
    Ok((u32::from_ne_bytes([b[16], b[17], b[18], b[19]]), [b[24], b[25], b[26], b[27]]))
}

fn pktinfo_in_ns() -> Result<(), String> {
    check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
    let s = Sock::udp().map_err(strerror)?;
    let up = (libc::IFF_UP as u16).to_ne_bytes();
    ifreq(s.fd(), 0x8914, "lo", &up)?;
    // Two of them, so that the number is not the first one a table would give.
    let mut tuns = Vec::new();
    for i in 0..2u8 {
        let t = unsafe { libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        check!(t >= 0, "/dev/net/tun: {}", last());
        let name = format!("ntpi{i}");
        ifreq(t, 0x4004_54ca, &name, &0x1001u16.to_ne_bytes())?; // TUNSETIFF, IFF_TUN | IFF_NO_PI
        ifreq(s.fd(), 0x8916, &name, &[2, 0, 0, 0, 192, 0, 2, 1 + 16 * i])?; // SIOCSIFADDR
        ifreq(s.fd(), 0x891c, &name, &[2, 0, 0, 0, 255, 255, 255, 0])?; // SIOCSIFNETMASK: a route to the sender below
        ifreq(s.fd(), 0x8914, &name, &up)?;
        tuns.push((t, name));
    }
    check!(s.bind(&sin4("0.0.0.0", 0)) == 0 && s.seti(libc::IPPROTO_IP, libc::IP_PKTINFO, 1) == 0, "bind and IP_PKTINFO: {}", last());
    let port = s.local_port();
    let tx = Sock::udp().map_err(strerror)?;
    check!(tx.sendto(b"lo", &sin4("127.0.0.1", port)) == 2, "send over lo: {}", last());
    let got = pktinfo(&s).map_err(|e| format!("lo: {e}"))?;
    check!(got == (1, [127, 0, 0, 1]), "over lo: {got:?}");
    for (i, (t, name)) in tuns.iter().enumerate() {
        let to = [192, 0, 2, 1 + 16 * i as u8];
        // IPv4 and UDP headers (no UDP checksum) and two bytes.
        let mut p = vec![0x45, 0, 0, 30, 0, 1, 0, 0, 64, 17, 0, 0, 192, 0, 2, 200];
        p.extend(to);
        p.extend(9u16.to_be_bytes());
        p.extend(port.to_be_bytes());
        p.extend([0, 10, 0, 0, b'h', b'i']);
        let mut sum: u32 = p[..20].chunks(2).map(|w| u16::from_be_bytes([w[0], w[1]]) as u32).sum();
        while sum > 0xffff { sum = (sum & 0xffff) + (sum >> 16); }
        p[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        let n = unsafe { libc::write(*t, p.as_ptr().cast(), p.len()) };
        check!(n == 30, "write to {name}: {n}, {}", last());
        let got = pktinfo(&s).map_err(|e| format!("{name}: {e}"))?;
        let cname = std::ffi::CString::new(name.as_str()).unwrap_or_default();
        let want = (unsafe { libc::if_nametoindex(cname.as_ptr()) }, to);
        check!(want.0 != 0 && got == want, "over {name}: {got:?}, not {want:?}");
    }
    Ok(())
}

/// IP_PKTINFO names an interface made at run time by the number it has in its namespace.
pub fn pktinfo_index() {
    if crate::sys::euid() != 0 { return crate::sys::skip("pktinfo_index", "needs root"); }
    // A process of its own: the namespace and the links end with it.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let r = pktinfo_in_ns();
        if let Err(e) = &r { println!("pktinfo_index: {e}"); }
        let _ = std::io::Write::flush(&mut std::io::stdout());
        unsafe { libc::_exit(r.is_err() as i32) };
    }
    let mut st = -1;
    let ok = pid > 0 && unsafe { libc::waitpid(pid, &mut st, 0) } == pid && st == 0;
    verdict("pktinfo_index", if ok { Ok(()) } else { Err(format!("status {st:#x}")) });
}
