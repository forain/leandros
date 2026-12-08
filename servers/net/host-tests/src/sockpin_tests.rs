//! lane sockpin: socket removal goes through `sockfree` only.

use crate::sockfree;
use smoltcp::iface::SocketSet;
use smoltcp::socket::tcp;

/// Grep gate: a raw `set.remove(` / `socket_set.remove(` outside sockfree.rs
/// would free a pinned socket (a copy running outside the stack lock holds
/// pointers into its rings). Use `NetStack::remove_socket` or `sockfree::remove`.
#[test]
fn socket_set_remove_only_in_sockfree() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src");
    let mut bad = Vec::new();
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().map_or(true, |x| x != "rs") || p.file_name().unwrap() == "sockfree.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&p).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap();
            if code.contains("set.remove(") {
                bad.push(format!("{}:{}: {}", p.file_name().unwrap().to_string_lossy(), n + 1, line.trim()));
            }
        }
    }
    assert!(bad.is_empty(), "raw SocketSet::remove outside sockfree.rs (use remove_socket):\n{}", bad.join("\n"));
}

fn tcp_socket() -> tcp::Socket<'static> {
    tcp::Socket::new(tcp::SocketBuffer::new(vec![0; 64]), tcp::SocketBuffer::new(vec![0; 64]))
}

#[test]
fn unpinned_socket_is_freed_now() {
    let mut set = SocketSet::new(vec![]);
    let mut dead = Vec::new();
    let h = set.add(tcp_socket());
    sockfree::remove(&mut set, &mut dead, h);
    assert!(!set.contains(h));
    assert!(dead.is_empty());
    sockfree::reap(&mut set, &mut dead); // no-op
}
