//! LEANDROS: tests for the change set (dirty slots, touched slots) and the
//! timer index that make `Interface::poll` cost proportional to the sockets
//! that changed (lane lopollscale).

use super::*;
use crate::phy::{Device, DeviceCapabilities, RxToken, TxToken};
use crate::socket::{tcp, udp};
use crate::storage::RingBuffer;

/// A device that takes every frame and delivers none.
struct Sink {
    sent: usize,
}
struct NoRx;
impl RxToken for NoRx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        f(&mut [])
    }
}
struct CountTx<'a>(&'a mut usize);
impl<'a> TxToken for CountTx<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        *self.0 += 1;
        let mut buf = vec![0u8; len];
        f(&mut buf)
    }
}
impl Device for Sink {
    type RxToken<'a> = NoRx;
    type TxToken<'a> = CountTx<'a>;
    fn receive(&mut self, _: Instant) -> Option<(NoRx, CountTx<'_>)> {
        None
    }
    fn transmit(&mut self, _: Instant) -> Option<CountTx<'_>> {
        Some(CountTx(&mut self.sent))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = 1500;
        c
    }
}

const LOCAL: Ipv4Address = Ipv4Address([10, 0, 0, 1]);
const REMOTE: Ipv4Address = Ipv4Address([10, 0, 0, 2]);

fn iface_sink(now: Instant) -> (Interface, Sink) {
    let mut dev = Sink { sent: 0 };
    let mut iface = Interface::new(Config::new(HardwareAddress::Ip), &mut dev, now);
    iface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::Ipv4(LOCAL), 24)).unwrap();
    });
    (iface, dev)
}

fn udp_sock() -> udp::Socket<'static> {
    udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0; 256]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0; 256]),
    )
}

fn touched(set: &mut SocketSet) -> Vec<u32> {
    let mut v = Vec::new();
    set.swap_touched(&mut v);
    v.sort();
    v
}

#[test]
fn test_idle_sockets_leave_the_dirty_set() {
    let (mut iface, mut dev) = iface_sink(Instant::from_millis(0));
    let mut set = SocketSet::new(vec![]);
    let hs: Vec<_> = (0..50)
        .map(|i| {
            let mut u = udp_sock();
            u.bind(2000 + i as u16).unwrap();
            set.add(u)
        })
        .collect();
    // Added sockets are dirty: the first poll looks at each once.
    assert_eq!(set.dirty_slots().len(), 50);
    iface.poll(Instant::from_millis(1), &mut dev, &mut set);
    assert!(set.dirty_slots().is_empty());
    assert_eq!(touched(&mut set).len(), 50);

    // A quiet poll visits nothing.
    iface.poll(Instant::from_millis(2), &mut dev, &mut set);
    assert!(set.dirty_slots().is_empty());
    assert!(touched(&mut set).is_empty());
    assert_eq!(iface.poll_at(Instant::from_millis(2), &set), None);

    // One send: only that socket is dirty, processed, and emits.
    set.get_mut::<udp::Socket>(hs[7])
        .send_slice(b"hi", (IpAddress::Ipv4(REMOTE), 9))
        .unwrap();
    assert_eq!(set.dirty_slots().len(), 1);
    assert_eq!(iface.poll_at(Instant::from_millis(3), &set), Some(Instant::from_millis(0)));
    iface.poll(Instant::from_millis(3), &mut dev, &mut set);
    assert_eq!(dev.sent, 1);
    assert_eq!(touched(&mut set), vec![SocketSet::slot_of(hs[7]) as u32]);
    assert!(set.dirty_slots().is_empty());
    assert_eq!(iface.poll_at(Instant::from_millis(3), &set), None);
}

#[test]
fn test_get_mut_without_work_is_not_a_wakeup() {
    let (mut iface, mut dev) = iface_sink(Instant::from_millis(0));
    let mut set = SocketSet::new(vec![]);
    let mut u = udp_sock();
    u.bind(2000).unwrap();
    let h = set.add(u);
    iface.poll(Instant::from_millis(1), &mut dev, &mut set);
    // A handler looked at the socket (a read, say): dirty, but poll_at says
    // there is nothing to send, so no spurious zero delay.
    let _ = set.get_mut::<udp::Socket>(h).can_recv();
    assert_eq!(set.dirty_slots().len(), 1);
    assert_eq!(iface.poll_delay(Instant::from_millis(1), &set), None);
}

#[test]
fn test_packet_marks_only_its_socket() {
    let (mut iface, mut dev) = iface_sink(Instant::from_millis(0));
    let mut set = SocketSet::new(vec![]);
    let hs: Vec<_> = (0..20)
        .map(|i| {
            let mut u = udp_sock();
            u.bind(3000 + i as u16).unwrap();
            set.add(u)
        })
        .collect();
    iface.poll(Instant::from_millis(1), &mut dev, &mut set);
    touched(&mut set);
    super::leandros::deliver_to(&mut iface, &mut set, 3005, b"x");
    iface.poll(Instant::from_millis(2), &mut dev, &mut set);
    assert_eq!(touched(&mut set), vec![SocketSet::slot_of(hs[5]) as u32]);
    assert!(set.get_mut::<udp::Socket>(hs[5]).can_recv());
}

#[test]
fn test_timer_index() {
    let mut set = SocketSet::new(vec![]);
    let a = set.add(udp_sock());
    let b = set.add(udp_sock());
    let (ia, ib) = (SocketSet::slot_of(a), SocketSet::slot_of(b));
    let mut v = Vec::new();
    set.take_dirty(&mut v);
    assert_eq!(v.len(), 2);

    set.schedule(ia, Some(Instant::from_millis(500)));
    set.schedule(ib, Some(Instant::from_millis(200)));
    assert_eq!(set.first_timer(), Some(Instant::from_millis(200)));
    // Re-scheduling replaces the old entry.
    set.schedule(ib, Some(Instant::from_millis(900)));
    assert_eq!(set.first_timer(), Some(Instant::from_millis(500)));
    assert_eq!(set.timer_count(), 2);

    set.pop_due(Instant::from_millis(499));
    assert!(set.dirty_slots().is_empty());
    set.pop_due(Instant::from_millis(500));
    assert_eq!(set.dirty_slots(), &[ia as u32]);
    assert_eq!(set.first_timer(), Some(Instant::from_millis(900)));

    // Removing a socket drops its timer; None cancels one.
    set.remove(b);
    assert_eq!(set.timer_count(), 0);
    set.schedule(ia, Some(Instant::from_millis(5)));
    set.schedule(ia, None);
    assert_eq!(set.first_timer(), None);
}

#[test]
fn test_tcp_retransmit_timer_fires_without_new_data() {
    let (mut iface, mut dev) = iface_sink(Instant::from_millis(0));
    let mut set = SocketSet::new(vec![]);
    // 30 idle sockets and one SYN_SENT connection into the void.
    for i in 0..30 {
        let mut u = udp_sock();
        u.bind(4000 + i as u16).unwrap();
        set.add(u);
    }
    let mut t = tcp::Socket::new(
        RingBuffer::new(vec![0u8; 1024]),
        RingBuffer::new(vec![0u8; 1024]),
    );
    t.connect(
        iface.context(),
        (IpAddress::Ipv4(REMOTE), 80),
        (IpAddress::Ipv4(LOCAL), 50000),
    )
    .unwrap();
    let h = set.add(t);
    iface.poll(Instant::from_millis(1), &mut dev, &mut set);
    assert_eq!(dev.sent, 1, "SYN");
    touched(&mut set);
    assert!(set.dirty_slots().is_empty());
    let due = iface.poll_at(Instant::from_millis(1), &set).expect("retransmit timer");
    assert!(due > Instant::from_millis(1));

    // Before the deadline a poll touches nothing and sends nothing.
    iface.poll(Instant::from_millis(due.total_millis() as i64 - 1), &mut dev, &mut set);
    assert_eq!(dev.sent, 1);
    assert!(touched(&mut set).is_empty());

    // At the deadline exactly that socket is processed and resends the SYN,
    // although nothing was written to it.
    iface.poll(due, &mut dev, &mut set);
    assert_eq!(dev.sent, 2, "SYN retransmitted");
    assert_eq!(touched(&mut set), vec![SocketSet::slot_of(h) as u32]);
    // And the next deadline is armed again.
    assert!(iface.poll_at(due, &set).unwrap() > due);
}

#[test]
fn test_epoch_change_marks_everything() {
    let (mut iface, mut dev) = iface_sink(Instant::from_millis(0));
    let mut set = SocketSet::new(vec![]);
    for i in 0..5 {
        let mut u = udp_sock();
        u.bind(5000 + i as u16).unwrap();
        set.add(u);
    }
    iface.poll(Instant::from_millis(1), &mut dev, &mut set);
    touched(&mut set);
    iface.update_ip_addrs(|_| {});
    iface.poll(Instant::from_millis(2), &mut dev, &mut set);
    assert_eq!(touched(&mut set).len(), 5);
}

#[test]
fn test_port_index_follows_bind_close_and_reuse() {
    let (mut iface, mut dev) = iface_sink(Instant::from_millis(0));
    let mut set = SocketSet::new(vec![]);
    let a = set.add(udp_sock());
    let b = set.add(udp_sock());
    iface.poll(Instant::from_millis(1), &mut dev, &mut set);
    // Unbound sockets hear nothing; binding after the first poll is seen.
    set.get_mut::<udp::Socket>(a).bind(6000).unwrap();
    super::leandros::deliver_to(&mut iface, &mut set, 6000, b"1");
    assert!(set.get_mut::<udp::Socket>(a).can_recv());
    assert!(!set.get_mut::<udp::Socket>(b).can_recv());
    // Rebind b to the same port (reuse) and move a away: b now gets it.
    set.get_mut::<udp::Socket>(a).close();
    set.get_mut::<udp::Socket>(b).bind(6000).unwrap();
    super::leandros::deliver_to(&mut iface, &mut set, 6000, b"2");
    assert!(set.get_mut::<udp::Socket>(b).can_recv());
    // A removed socket's slot is reused by a new one on another port.
    set.remove(b);
    let mut c = udp_sock();
    c.bind(6001).unwrap();
    let c = set.add(c);
    super::leandros::deliver_to(&mut iface, &mut set, 6000, b"3");
    super::leandros::deliver_to(&mut iface, &mut set, 6001, b"4");
    assert!(set.get_mut::<udp::Socket>(c).can_recv());
    assert_eq!(set.get_mut::<udp::Socket>(c).recv().unwrap().0, b"4");
}

#[test]
fn test_port_index_lists_the_sockets_of_a_port_in_order() {
    let mut set = SocketSet::new(vec![]);
    let hs: Vec<_> = (0..6).map(|_| { assert!(set.try_reserve_slot()); set.add(udp_sock()) }).collect();
    let room = set.work_room();
    for (i, p) in [(5, 80), (0, 80), (3, 81), (1, 79), (4, 80), (2, 65535)] {
        set.get_mut::<udp::Socket>(hs[i]).bind(p).unwrap();
        set.refresh_ports();
    }
    let of = |set: &SocketSet, p| (0..set.bucket_len(p)).map(|k| set.bucket_at(p, k).unwrap()).collect::<Vec<_>>();
    assert_eq!([79, 80, 81, 82, 65535].map(|p| of(&set, p)), [vec![1], vec![0, 4, 5], vec![3], vec![], vec![2]]);
    assert_eq!((set.bucket_at(80, 3), set.bucket_at(82, 0), set.bucket_at(65535, 1)), (None, None, None));
    set.get_mut::<udp::Socket>(hs[4]).close();
    set.remove(hs[0]);
    set.refresh_ports();
    assert_eq!(of(&set, 80), [5]);
    assert_eq!(set.work_room(), room);
}

#[test]
fn test_work_lists_keep_room_for_every_socket() {
    let (mut iface, mut dev) = iface_sink(Instant::from_millis(0));
    let mut set = SocketSet::new(vec![]);
    let hs: Vec<_> = (0..300)
        .map(|_| {
            assert!(set.try_reserve_slot());
            set.add(udp_sock())
        })
        .collect();
    assert!(set.work_room() >= 300);
    // Handing a list over takes the caller's buffer in exchange, which may be new.
    iface.poll(Instant::from_millis(1), &mut dev, &mut set);
    assert_eq!(touched(&mut set).len(), 300);
    assert!(set.work_room() >= 300);
    for h in hs {
        set.get_mut::<udp::Socket>(h).close();
        assert!(set.work_room() >= 300);
    }
    assert_eq!(set.dirty_slots().len(), 300);
}
