//! What edge-triggered epoll relies on: the readiness and the edge counter of one answer belong together.

extern crate std;
use crate::{poll_vnode, VnodeKind, POLLIN};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

/// A thread asks for the readiness of a terminal's master all the time, while this one makes it readable and empties it again.
/// Every change moves the counter. So two answers with one counter say the same; if the first says "nothing to read" and the
/// second "readable", epoll has used up that edge without telling its reader.
#[test]
fn terminal_edge() {
    crate::hoststubs::on_cpu0();
    const ROUNDS: usize = 20_000;
    let pair = tty_server::pty::alloc_vt(2, 24, 80).expect("a pair");
    let (looks, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let wrong = std::thread::scope(|s| {
        let reader = s.spawn(|| {
            let kind = VnodeKind::Pty { pair, is_master: true, gen: 0 };
            let (mut last, mut wrong, mut readable) = ((0, u64::MAX), 0usize, 0usize);
            while !stop.load(SeqCst) {
                let (ev, seq, _) = poll_vnode(&kind, 0);
                if seq == last.1 && ev != last.0 { wrong += 1; }
                readable += (ev & POLLIN != 0) as usize;
                last = (ev, seq);
                looks.fetch_add(1, SeqCst);
            }
            assert!(readable > 0, "the reader saw no output");
            wrong
        });
        // Two whole looks after a change: the first may have begun before it.
        let seen = || {
            let n = looks.load(SeqCst);
            while looks.load(SeqCst) < n + 2 && !reader.is_finished() { std::thread::yield_now(); }
        };
        for i in 0..ROUNDS {
            // Echoed to the master; the second key takes the first one back.
            assert_eq!(tty_server::pty::kernel_input(pair, if i % 2 == 0 { b"x" } else { b"\x7f" }), 1);
            seen();
            assert!(tty_server::pty::drain_output(pair, &mut [0; 64]) > 0);
            seen();
        }
        stop.store(true, SeqCst);
        reader.join().unwrap()
    });
    tty_server::pty::drop_ref(pair, true);
    assert_eq!(wrong, 0, "answers with the counter of a change they do not show");
}
