//! read(2) of nothing.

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
