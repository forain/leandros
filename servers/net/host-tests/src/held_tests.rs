//! `storage::Held`: memory counted for an owner is given back to that owner, once, when the ring goes.

use smoltcp::storage::{Held, RingBuffer};
use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};

static OF_7: AtomicIsize = AtomicIsize::new(0);
fn count(owner: u16, bytes: usize) {
    Held::on_release(release);
    if owner == 7 { OF_7.fetch_add(bytes as isize, SeqCst); }
}
fn release(owner: u16, bytes: usize) { if owner == 7 { OF_7.fetch_sub(bytes as isize, SeqCst); } }

#[test]
fn a_ring_counts_for_its_owner_until_it_goes() {
    let mut a: RingBuffer<'static, u8> = RingBuffer::new(vec![0u8; 5000]);
    let mut b: RingBuffer<'static, u8> = RingBuffer::new(vec![0u8; 3000]);
    a.count_for(7, count);
    b.count_for(0, count);
    assert_eq!(OF_7.load(SeqCst), 5000);
    // Counted once, for the first owner.
    a.count_for(7, count);
    a.count_for(8, count);
    assert_eq!(OF_7.load(SeqCst), 5000);
    drop(b);
    assert_eq!(OF_7.load(SeqCst), 5000);
    drop(a);
    assert_eq!(OF_7.load(SeqCst), 0);
}
