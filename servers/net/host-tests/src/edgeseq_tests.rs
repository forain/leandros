//! An edge always changes the number that a waiter compares, also when there is no memory for the socket's entry.
use crate::edgeseq::Seqs;
use smoltcp::iface::SocketSet;
use smoltcp::socket::udp;

#[test]
fn every_edge_changes_the_number() {
    let buf = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 1], vec![0; 8]);
    let mut set = SocketSet::new(vec![]);
    let h: Vec<_> = (0..4).map(|_| set.add(udp::Socket::new(buf(), buf()))).collect();
    let mut s = Seqs::default();
    assert_eq!(s.get(h[2]), 0);
    s.set(h[0], 1, |_, _| true);
    assert_eq!((s.get(h[0]), s.get(h[2])), (1, 0));
    // Two edges in turn without room: each is a new number.
    s.set(h[2], 2, |_, _| false);
    assert_eq!(s.get(h[2]), 2);
    s.set(h[2], 3, |_, _| false);
    assert_eq!((s.get(h[2]), s.get(h[0])), (3, 1));
    // The table grows for another socket: the edge that was not looked at yet stays.
    s.set(h[3], 4, |_, _| true);
    assert_eq!((s.get(h[2]), s.get(h[3])), (3, 4));
    s.set(h[2], 5, |_, _| true);
    assert_eq!(s.get(h[2]), 5);
}
