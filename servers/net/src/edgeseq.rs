//! The number of the last EPOLLET edge of each socket, by slot (`Rdy::seqs`).
extern crate alloc;
use alloc::vec::Vec;
use smoltcp::iface::{SocketHandle, SocketSet};

#[derive(Default)]
pub struct Seqs {
    of: Vec<(SocketHandle, u64)>,
    /// The number of the last edge that found no room in `of`: that of every socket without an entry. So a waiter on the socket
    /// sees a new number, and the others at most one edge too many.
    lost: u64,
}
impl Seqs {
    /// The socket `h` has the edge `v`. `room(of, n)`: `of` has room for `n` more.
    pub fn set(&mut self, h: SocketHandle, v: u64, room: impl FnOnce(&mut Vec<(SocketHandle, u64)>, usize) -> bool) {
        let (i, n) = (SocketSet::slot_of(h), self.of.len());
        if i >= n {
            if !room(&mut self.of, i + 1 - n) { self.lost = v; return; }
            self.of.resize(i + 1, (SocketHandle::default(), 0));
        }
        self.of[i] = (h, v);
    }
    /// 0 before the first edge of `h`, as long as no edge was without room.
    pub fn get(&self, h: SocketHandle) -> u64 { self.of.get(SocketSet::slot_of(h)).filter(|e| e.0 == h).map_or(self.lost, |e| e.1) }
}
