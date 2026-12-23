//! read(2) of nothing, the interface a datagram came in on, and what a new network namespace starts with.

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

/// Addresses that are none, given to netlink and ICMPv6 sockets: EFAULT, as measured on Linux 7.3.
pub fn bad_addresses() {
    use libc::{c_int, EFAULT};
    let mut bad = Vec::new();
    let far = usize::MAX & !0xfff;
    // The C library reads the header itself before it asks the kernel.
    let sendmsg = |fd: c_int, m: *const libc::msghdr, fl: c_int| unsafe { libc::syscall(libc::SYS_sendmsg, fd, m, fl) as isize };
    let recvmsg = |fd: c_int, m: *mut libc::msghdr, fl: c_int| unsafe { libc::syscall(libc::SYS_recvmsg, fd, m, fl) as isize };
    for (name, dom, ty, proto, alen) in [
        ("netlink", libc::AF_NETLINK, libc::SOCK_RAW, 0, 12u32),
        ("icmp6", libc::AF_INET6, libc::SOCK_DGRAM, 58, 28),
        ("raw icmp6", libc::AF_INET6, libc::SOCK_RAW, 58, 28),
    ] {
        let s = match Sock::new(dom, ty | libc::SOCK_NONBLOCK, proto) {
            Ok(s) => s,
            Err(libc::EPERM | libc::EACCES) => continue,
            Err(e) => { bad.push(format!("{name}: socket: {}", strerror(e))); continue; }
        };
        let fd = s.fd();
        // A dump of the links, or an echo request to ::1.
        let mut req = [0u8; 24];
        if dom == libc::AF_NETLINK { req[..8].copy_from_slice(&[20, 0, 0, 0, 18, 0, 1, 3]); } else {
            req[0] = 128;
            let mut to: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            to.sin6_family = libc::AF_INET6 as _;
            to.sin6_addr.s6_addr[15] = 1;
            if unsafe { libc::connect(fd, (&to as *const libc::sockaddr_in6).cast(), 28) } < 0 { bad.push(format!("{name}: connect: {}", last())); continue; }
        }
        let mut want = |what: &str, r: isize| {
            let e = if r < 0 { errno() } else { 0 };
            if e != EFAULT { bad.push(format!("{name} {what}: {r}, {}", strerror(e))); }
        };
        let (p, mut room) = (req.as_ptr(), [0u8; 256]);
        unsafe {
            want("send", libc::send(fd, far as *const _, 24, 0));
            want("sendto address", libc::sendto(fd, p.cast(), 24, 0, far as *const _, alen));
            want("recv", libc::recv(fd, far as *mut _, 24, 0));
            let mut good = libc::iovec { iov_base: room.as_mut_ptr().cast(), iov_len: 24 };
            std::ptr::copy_nonoverlapping(p, room.as_mut_ptr(), 24);
            let mut none = libc::iovec { iov_base: far as *mut _, iov_len: 24 };
            let msg = |name: usize, iov: *mut libc::iovec, control: usize| {
                let mut h: libc::msghdr = std::mem::zeroed();
                (h.msg_name, h.msg_namelen) = (name as *mut _, if name != 0 { alen } else { 0 });
                (h.msg_iov, h.msg_iovlen) = (iov, 1);
                (h.msg_control, h.msg_controllen) = (control as *mut _, if control != 0 { 64 } else { 0 });
                h
            };
            want("sendmsg", sendmsg(fd, far as *const _, 0));
            want("sendmsg vector", sendmsg(fd, &msg(0, far as *mut _, 0), 0));
            want("sendmsg data", sendmsg(fd, &msg(0, &mut none, 0), 0));
            want("sendmsg name", sendmsg(fd, &msg(far, &mut good, 0), 0));
            want("sendmsg control", sendmsg(fd, &msg(0, &mut good, far), 0));
            want("recvmsg", recvmsg(fd, far as *mut _, 0));
            want("recvmsg vector", recvmsg(fd, &mut msg(0, far as *mut _, 0), 0));
            want("recvmsg data", recvmsg(fd, &mut msg(0, &mut none, 0), 0));
            // With something to take: the data, then the sender's address.
            for what in ["recv of a queued one", "recvfrom address"] {
                if libc::send(fd, p.cast(), 24, 0) != 24 || s.poll(libc::POLLIN, 3000).0 != 1 { want(&format!("{what}: nothing came"), 0); break; }
                let mut l: libc::socklen_t = 28;
                if what == "recvfrom address" { want(what, libc::recvfrom(fd, room.as_mut_ptr().cast(), 256, 0, far as *mut _, &mut l)); }
                else { want(what, libc::recv(fd, far as *mut _, 24, 0)); }
            }
            let mut l: libc::socklen_t = 4;
            // What to set and what to read: NETLINK_ADD_MEMBERSHIP and SO_TYPE, IPV6_RECVPKTINFO, ICMP6_FILTER.
            let opts: &[(c_int, c_int, u32, c_int, c_int)] = match name {
                "netlink" => &[(270, 1, 4, 1, 3)],
                "icmp6" => &[(41, 49, 4, 41, 49)],
                _ => &[(41, 49, 4, 41, 49), (58, 1, 32, 58, 1)],
            };
            for &(lvl, opt, n, glvl, gopt) in opts {
                want(&format!("setsockopt {lvl}/{opt}"), libc::setsockopt(fd, lvl, opt, far as *const _, n) as isize);
                let (lvl, opt) = (glvl, gopt);
                want(&format!("getsockopt {lvl}/{opt}"), libc::getsockopt(fd, lvl, opt, far as *mut _, &mut l) as isize);
                want(&format!("getsockopt {lvl}/{opt} length"), libc::getsockopt(fd, lvl, opt, room.as_mut_ptr().cast(), far as *mut _) as isize);
            }
        }
    }
    verdict("socket_bad_addresses", if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) });
}

/// ioctl with an ifreq for `name`; `put` goes behind the name.
pub fn ifreq(fd: i32, cmd: u32, name: &str, put: &[u8]) -> Result<(), String> {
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

/// A tap link that stays, with a datagram on it that nobody answers.
fn leave_link() -> Result<(), String> {
    check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
    let s = Sock::udp().map_err(strerror)?;
    let t = unsafe { libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    check!(t >= 0, "/dev/net/tun: {}", last());
    ifreq(t, 0x4004_54ca, "ntold", &0x1002u16.to_ne_bytes())?; // TUNSETIFF, IFF_TAP | IFF_NO_PI
    check!(unsafe { libc::ioctl(t, 0x4004_54cb as _, 1usize) } == 0, "TUNSETPERSIST: {}", last());
    ifreq(s.fd(), 0x8916, "ntold", &[2, 0, 0, 0, 192, 0, 2, 1])?;
    ifreq(s.fd(), 0x8914, "ntold", &(libc::IFF_UP as u16).to_ne_bytes())?;
    check!(s.sendto(b"x", &sin4("192.0.2.9", 9)) == 1, "send: {}", last());
    check!(links()?.iter().any(|l| l == "ntold"), "the link is not in /proc/sys/net");
    Ok(())
}
/// The names under /proc/sys/net/ipv4/conf that are links of this namespace, without lo.
fn links() -> Result<Vec<String>, String> {
    let d = std::fs::read_dir("/proc/sys/net/ipv4/conf").map_err(|e| format!("/proc/sys/net/ipv4/conf: {e}"))?;
    Ok(d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !matches!(n.as_str(), "all" | "default" | "lo")).collect())
}
fn no_links() -> Result<(), String> {
    check!(unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0, "unshare: {}", last());
    // Links the kernel gives every namespace may be there on another system.
    let l = links()?;
    check!(!l.iter().any(|n| n == "ntold"), "the new namespace has {l:?}");
    Ok(())
}

/// A new network namespace does not see the links of one that just ended.
pub fn new_netns_empty() {
    if crate::sys::euid() != 0 { return crate::sys::skip("new_netns_empty", "needs root"); }
    let r = (0..3).try_for_each(|_| { apart("new_netns_empty", leave_link)?; apart("new_netns_empty", no_links) });
    verdict("new_netns_empty", r);
}

/// Run `f` in a process of its own: namespaces and links end with it.
pub fn apart(name: &str, f: fn() -> Result<(), String>) -> Result<(), String> {
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let r = f();
        if let Err(e) = &r { println!("{name}: {e}"); }
        let _ = std::io::Write::flush(&mut std::io::stdout());
        unsafe { libc::_exit(r.is_err() as i32) };
    }
    let mut st = -1;
    if pid > 0 && unsafe { libc::waitpid(pid, &mut st, 0) } == pid && st == 0 { Ok(()) } else { Err(format!("status {st:#x}")) }
}

/// IP_PKTINFO names an interface made at run time by the number it has in its namespace.
pub fn pktinfo_index() {
    if crate::sys::euid() != 0 { return crate::sys::skip("pktinfo_index", "needs root"); }
    verdict("pktinfo_index", apart("pktinfo_index", pktinfo_in_ns));
}
