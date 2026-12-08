//! lane loshardA: the datagram-edge wakers name their stack, so stacks polled at the same time
//! (the daemon's NIC poll and a loopback inline poll) never mix fired bits. Real smoltcp UDP
//! sockets, the production waker scheme (`pollwake`) and one `Fired` per stack.

use std::collections::VecDeque;
use std::sync::Mutex;

use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::udp;
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint};

use crate::pollwake::{dec, enc, Fired};

#[test]
fn encoding_roundtrips_and_is_never_null() {
    for sid in [0u8, 1, 2, 63, 64, 79, 255] {
        for pos in [0usize, 1, 63, 64, 1000, 0xffff_fffe] {
            let p = enc(sid, pos);
            assert_ne!(p, 0);
            assert_eq!(dec(p), (sid, pos));
        }
    }
    assert_ne!(enc(0, 5), enc(1, 5));
}

#[test]
fn fired_bits_set_get_reset() {
    let mut f = Fired::new();
    f.reset(130);
    for i in [0, 63, 64, 129] { assert!(!f.get(i)); f.set(i); assert!(f.get(i)); }
    assert!(!f.get(1));
    f.set(100_000); // out of range: ignored
    f.reset(130);
    assert!(!f.get(0) && !f.get(129));
}

/// The tests below share `FIRED` (a waker carries only a number): run them one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for f in FIRED.iter() { f.lock().unwrap().reset(64); }
    g
}

static FIRED: [Mutex<Fired>; 3] = [const { Mutex::new(Fired::new()) }; 3];

unsafe fn w_clone(p: *const ()) -> core::task::RawWaker { core::task::RawWaker::new(p, &VT) }
unsafe fn w_wake(p: *const ()) {
    let Some((sid, i)) = crate::pollwake::dec_checked(p as usize, 3) else { return };
    FIRED[sid as usize].lock().unwrap().set(i);
}
unsafe fn w_drop(_: *const ()) {}
static VT: core::task::RawWakerVTable = core::task::RawWakerVTable::new(w_clone, w_wake, w_wake, w_drop);
fn waker(sid: u8, i: usize) -> core::task::Waker {
    unsafe { core::task::Waker::from_raw(core::task::RawWaker::new(enc(sid, i) as *const (), &VT)) }
}

#[derive(Default)]
struct Lo { q: VecDeque<Vec<u8>> }
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl RxToken for Rx { fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R { f(&mut self.0) } }
impl<'a> TxToken for Tx<'a> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R { let mut b = vec![0; len]; let r = f(&mut b); self.0.push_back(b); r }
}
impl Device for Lo {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> { let b = self.q.pop_front()?; Some((Rx(b), Tx(&mut self.q))) }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> { Some(Tx(&mut self.q)) }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip; c.max_transmission_unit = 1500;
        c.checksum = smoltcp::phy::ChecksumCapabilities::ignored();
        c
    }
}

struct Stack { sid: u8, iface: Interface, dev: Lo, set: SocketSet<'static>, h: smoltcp::iface::SocketHandle, now: u64 }

fn stack(sid: u8) -> Stack {
    let mut dev = Lo::default();
    let mut cfg = Config::new(HardwareAddress::Ip);
    cfg.random_seed = 7;
    let mut iface = Interface::new(cfg, &mut dev, Instant::from_millis(0));
    iface.update_ip_addrs(|a| { a.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8)).unwrap(); });
    let mut set = SocketSet::new(vec![]);
    let mk = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0; 2048]);
    let mut u = udp::Socket::new(mk(), mk());
    u.bind(5000).unwrap();
    let h = set.add(u);
    // Register as readiness_sigs does: position 0 of this stack.
    set.get_mut::<udp::Socket>(h).register_recv_waker(&waker(sid, 0));
    set.get_mut::<udp::Socket>(h).register_send_waker(&waker(sid, 0));
    Stack { sid, iface, dev, set, h, now: 0 }
}

impl Stack {
    fn send_to_self(&mut self) {
        let ep = IpEndpoint::new(IpAddress::v4(127, 0, 0, 1), 5000);
        self.set.get_mut::<udp::Socket>(self.h).send_slice(b"x", ep).unwrap();
    }
    /// One poll the way `poll_stack` does: clear this stack's bits, poll, read them.
    fn poll(&mut self) -> bool {
        FIRED[self.sid as usize].lock().unwrap().reset(1);
        self.now += 1;
        self.iface.poll(Instant::from_millis(self.now as i64), &mut self.dev, &mut self.set);
        let s = self.set.get_mut::<udp::Socket>(self.h);
        while s.recv().is_ok() {}
        FIRED[self.sid as usize].lock().unwrap().get(0)
    }
}

#[test]
fn a_poll_fires_only_its_own_stacks_bits() {
    let _g = serial();
    let (mut a, mut b) = (stack(0), stack(1));
    a.send_to_self();
    assert!(a.poll(), "datagram sent and received on stack 0 must set its bit");
    assert!(!FIRED[1].lock().unwrap().get(0), "stack 1 never saw a datagram");
    assert!(!b.poll(), "idle stack 1 reports no edge");
    // The inverse: polling the idle stack clears nothing of stack 0's pending bit.
    a.send_to_self();
    a.now += 1;
    a.iface.poll(Instant::from_millis(a.now as i64), &mut a.dev, &mut a.set);
    assert!(FIRED[0].lock().unwrap().get(0));
    assert!(!b.poll());
    assert!(FIRED[0].lock().unwrap().get(0), "stack 1's poll must not clear stack 0's fired bits");
}

#[test]
fn concurrent_polls_do_not_mix_edges() {
    let _g = serial();
    // Stacks 0 and 1 carry traffic on two threads; stack 2 is idle and polled on a third. With
    // one shared bitmap (the old RX_FIRED) the idle stack saw the others' bits and the busy ones
    // lost theirs to its clear.
    let mut handles = vec![];
    for sid in 0..2u8 {
        handles.push(std::thread::spawn(move || {
            let mut s = stack(sid);
            for n in 0..3000 {
                s.send_to_self();
                assert!(s.poll(), "stack {sid}: lost edge at iteration {n}");
            }
        }));
    }
    handles.push(std::thread::spawn(|| {
        let mut s = stack(2);
        for n in 0..6000 { assert!(!s.poll(), "idle stack saw a foreign edge at iteration {n}"); }
    }));
    for h in handles { h.join().unwrap(); }
}
