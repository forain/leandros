//! TCP connections the kernel opens for itself (the NFS client). Each lives in a socket table of its own under a private
//! key (`sched::fdkey`), so no process sees it and none can close it. All calls sleep: task context, no lock held.

use alloc::vec::Vec;
use core::net::IpAddr;
use core::sync::atomic::{AtomicBool, Ordering};
use smoltcp::wire::{IpAddress, Ipv4Address, Ipv6Address};
use crate::*;

/// Socket tables that belong to the kernel: they may bind ports below 1024.
static KEYS: spin::Mutex<Vec<u32>> = spin::Mutex::new(Vec::new());
pub(crate) fn owns(key: u32) -> bool { KEYS.lock().contains(&key) }

const EAGAIN: i64 = -11;
const EADDRINUSE: i64 = -98;
const ETIMEDOUT: i32 = 110;
/// Local ports for `resvport`: the range Linux's RPC client uses.
const RESV_MIN: u16 = 665;
const RESV_MAX: u16 = 1023;

pub struct KSock { key: u32, fd: u64, shut: AtomicBool }

impl KSock {
    fn call(&self, tag: u64, args: &[u64]) -> i64 {
        let mut m = Message::empty();
        m.tag = tag;
        m.data[..8].copy_from_slice(&self.fd.to_le_bytes());
        for (i, a) in args.iter().enumerate() { m.data[8 + i * 8..16 + i * 8].copy_from_slice(&a.to_le_bytes()); }
        reply(&handle(&m, self.key))
    }

    /// Connect to `addr`:`port` in the initial network namespace, from a port below 1024 when `resvport`. Errors are errnos.
    pub fn connect(addr: IpAddr, port: u16, resvport: bool, deadline: u64) -> Result<KSock, i32> {
        let addr = addr.to_canonical();
        let (dom, ip, any) = match addr {
            IpAddr::V4(a) => (AF_INET, IpAddress::Ipv4(Ipv4Address(a.octets())), IpAddress::Ipv4(Ipv4Address([0; 4]))),
            IpAddr::V6(a) => (AF_INET6, IpAddress::Ipv6(Ipv6Address(a.octets())), IpAddress::Ipv6(Ipv6Address([0; 16]))),
        };
        let key = sched::fdkey::alloc_key();
        {
            let mut k = KEYS.lock();
            if k.try_reserve(1).is_err() { return Err(12); }
            k.push(key);
        }
        // From here on the drop of `s` cleans up.
        let mut s = KSock { key, fd: 0, shut: AtomicBool::new(false) };
        let mut m = Message::empty();
        m.tag = NET_SOCKET;
        m.data[..8].copy_from_slice(&(dom as u64).to_le_bytes());
        m.data[8..16].copy_from_slice(&(SOCK_STREAM as u64).to_le_bytes());
        s.fd = check(reply(&handle(&m, key)))? as u64;
        let (fd, slot) = (s.fd as usize, fd_to_slot(s.fd as usize).ok_or(9)?);
        // Options and addresses are given as values: a request that names memory means a program's, and a pointer of the kernel is
        // refused there with EFAULT.
        let e = sock_entry(key, fd).ok_or(9)?;
        let mut o = sock_opts(e.ofd);
        (o.nodelay, o.keepalive) = (true, true);
        set_sock_opts(e.ofd, o);
        if resvport {
            let span = RESV_MAX - RESV_MIN + 1;
            let mut r = [0u8; 2];
            sched::random::fill(&mut r);
            let start = u16::from_le_bytes(r) % span;
            let mut res = EADDRINUSE;
            for i in 0..span {
                let at = || sa::SockAddr { ip: any, port: RESV_MIN + (start + i) % span, scope: 0 };
                res = reply(&with_room(true, || with_state_wake(key, fd, false, || bind_inet(key, fd, slot, dom, at()))));
                if res != EADDRINUSE { break; }
            }
            check(res)?;
        }
        // (It wakes the network thread itself.)
        let to = || sa::SockAddr { ip, port, scope: 0 };
        check(reply(&with_room(true, || with_state_wake(key, fd, false, || connect_inet(key, fd, slot, dom, to())))))?;
        s.ready(deadline, || tcp_connect_status(key, s.fd as usize) as i64).map(|_| ())?;
        Ok(s)
    }

    /// Repeat `f` until it answers something other than EAGAIN, sleeping on the socket in between.
    fn ready(&self, deadline: u64, mut f: impl FnMut() -> i64) -> Result<usize, i32> {
        /// Upper bound of one sleep: a wake-up lost while the socket changed its stack costs this much, not the connection.
        const NAP_NS: u64 = 5_000_000_000;
        loop {
            if self.shut.load(Ordering::Acquire) { return Err(107); }
            let r = f();
            if r != EAGAIN { return check(r).map(|n| n as usize); }
            // A killed caller does not wait (a part of the record may be sent: the connection is given up).
            if sched::signal::fatal_signal_pending() { return Err(4); }
            let now = sched::monotonic_ns();
            if now >= deadline { return Err(ETIMEDOUT); }
            let gen = sched::poll_retag_gen();
            let Some(tag) = fd_wake_tag(self.key, self.fd as usize) else { return Err(107) };
            let until = deadline.min(now + NAP_NS);
            sched::block_on_poll_prepare_tag(until, &tag);
            // What changed between the attempt and the park woke nobody.
            if self.shut.load(Ordering::Acquire) || gen != sched::poll_retag_gen() { sched::block_on_poll_cancel(); continue; }
            let r = f();
            if r != EAGAIN { sched::block_on_poll_cancel(); return check(r).map(|n| n as usize); }
            sched::block_on_poll_commit();
        }
    }

    /// Send all of `b`, or fail by `deadline` (then an unknown part of it is sent).
    pub fn send(&self, mut b: &[u8], deadline: u64) -> Result<(), i32> {
        while !b.is_empty() {
            let n = self.ready(deadline, || self.call(NET_SEND, &[b.as_ptr() as u64, b.len() as u64]))?;
            b = b.get(n..).ok_or(5)?;
        }
        Ok(())
    }

    /// Receive at least one byte; 0 = the peer ended the stream.
    pub fn recv(&self, b: &mut [u8]) -> Result<usize, i32> {
        sched::kthread::cond_resched();
        let (p, len) = (b.as_mut_ptr() as u64, b.len() as u64);
        let n = self.ready(u64::MAX, || self.call(NET_RECV, &[p, len]))?;
        if n > b.len() { return Err(5); }
        Ok(n)
    }

    /// End the connection in both directions; sleeping calls on it fail.
    pub fn shutdown(&self) {
        if self.shut.swap(true, Ordering::AcqRel) { return; }
        self.call(NET_SHUTDOWN, &[2]);
        if let Some(t) = fd_wake_tag(self.key, self.fd as usize) { sched::wake_poll_tagged(t.bits); }
    }
}

impl Drop for KSock {
    fn drop(&mut self) {
        let mut m = Message::empty();
        m.tag = NET_CLOSE_ALL;
        m.data[..8].copy_from_slice(&(self.key as u64).to_le_bytes());
        handle(&m, self.key);
        KEYS.lock().retain(|k| *k != self.key);
    }
}

fn reply(m: &Message) -> i64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&m.data[..8]);
    i64::from_le_bytes(b)
}
fn check(r: i64) -> Result<i64, i32> { if r < 0 { Err(-r as i32) } else { Ok(r) } }
