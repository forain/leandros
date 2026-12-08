//! lane lotap: the loopback observer gate follows raw socket open/close.

use crate::lotap::Tap;
use smoltcp::iface::SocketSet;
use smoltcp::socket::{icmp, tcp};

fn raw_icmp() -> icmp::Socket<'static> {
    let rx = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 256]);
    let tx = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 2], vec![0; 256]);
    let mut s = icmp::Socket::new(rx, tx);
    s.bind(icmp::Endpoint::Raw).unwrap();
    s
}

fn tcp_sock() -> tcp::Socket<'static> {
    tcp::Socket::new(tcp::SocketBuffer::new(vec![0u8; 64]), tcp::SocketBuffer::new(vec![0u8; 64]))
}

#[test]
fn plain_until_a_raw_socket_opens_and_again_after_it_closes() {
    let mut set = SocketSet::new(vec![]);
    let mut tap = Tap::new();
    assert!(tap.lo_plain());
    // Ordinary sockets are not observers (the owner never calls note_open for them).
    let t = set.add(tcp_sock());
    assert!(tap.lo_plain());
    let r = set.add(raw_icmp());
    tap.note_open(r);
    assert!(!tap.lo_plain());
    assert_eq!(tap.observers(), 1);
    let r2 = set.add(raw_icmp());
    tap.note_open(r2);
    assert_eq!(tap.observers(), 2);
    assert!(tap.note_close(r));
    assert!(!tap.lo_plain(), "one observer left");
    assert!(!tap.note_close(t), "closing a non-observer changes nothing");
    assert!(tap.note_close(r2));
    assert!(tap.lo_plain());
}

#[test]
fn double_open_and_double_close_cannot_skew_the_gate() {
    let mut set = SocketSet::new(vec![]);
    let mut tap = Tap::new();
    let r = set.add(raw_icmp());
    tap.note_open(r);
    tap.note_open(r);
    assert_eq!(tap.observers(), 1);
    assert!(tap.note_close(r));
    assert!(!tap.note_close(r));
    assert!(tap.lo_plain());
}

/// Every raw ICMP socket the net server makes must go through `NetStack::add_raw`, or the
/// gate misses an observer. Grep gate over the sources.
#[test]
fn raw_sockets_are_added_through_add_raw() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src");
    let mut bad = Vec::new();
    for name in ["lib.rs", "icmpany.rs"] {
        let text = std::fs::read_to_string(dir.join(name)).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap();
            let raw_bind = code.contains("Endpoint::Raw).is_ok() { made = Some(");
            let icmpany_add = name == "icmpany.rs" && code.contains("socket_set.add(");
            if (raw_bind && !code.contains("add_raw(")) || icmpany_add {
                bad.push(format!("{}:{}: {}", name, n + 1, line.trim()));
            }
        }
    }
    assert!(bad.is_empty(), "raw ICMP socket added without add_raw:\n{}", bad.join("\n"));
}
