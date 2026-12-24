//! The options of a socket live as long as its description.
use crate::optrows::Rows;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Opt { passcred: bool, shut: u8, wait: [u64; 4] }
const NONE: Opt = Opt { passcred: false, shut: 0, wait: [0; 4] };
const SET: Opt = Opt { passcred: true, shut: 1, wait: [7; 4] };

/// Ids as `vfs::ofd` hands them out, of one slot: 20 bits of slot, 12 of generation, one more at each last put.
struct Slot { gen: u32 }
impl Slot {
    fn alloc(&self) -> u32 { self.gen << 20 | 5 }
    fn put(&mut self) { self.gen = (self.gen + 1) & 0xfff; }
}

/// A socket sets options and is closed; `on_put` and `on_alloc`: what the server does then. The options of the next socket that
/// gets the same id, and how many sockets later it came.
fn next_with_the_id(on_put: bool, on_alloc: bool) -> (Opt, u32) {
    let (rows, mut slot) = (Rows::new(NONE), Slot { gen: 9 });
    let first = slot.alloc();
    rows.update(first, |_| SET);
    assert_eq!(rows.get(first), SET);
    for n in 1.. {
        let id = slot.alloc();
        slot.put();
        if on_put { rows.forget(id); }
        let id = slot.alloc();
        if on_alloc { rows.forget(id); }
        if id == first { return (rows.get(id), n); }
        assert_eq!(rows.get(id), NONE);
    }
    unreachable!()
}

#[test]
fn an_id_that_comes_back_has_no_options() {
    // Neither: the row is still there, so the model does bring the id back.
    assert_eq!(next_with_the_id(false, false), (SET, 4096));
    assert_eq!(next_with_the_id(true, false), (NONE, 4096));
    assert_eq!(next_with_the_id(false, true), (NONE, 4096));
}

#[test]
fn a_row_goes_alone() {
    let rows = Rows::new(NONE);
    // More ids than buckets, so that many share one: each keeps its own row.
    let opt = |i: u32| Opt { wait: [i as u64; 4], ..SET };
    for i in 1..5000 { rows.update(i, |_| opt(i)); }
    for i in (1..5000).step_by(2) { rows.forget(i); rows.forget(i); }
    for i in 1..5000 { assert_eq!(rows.get(i), if i % 2 == 1 { NONE } else { opt(i) }, "{i}"); }
    assert_eq!(rows.len(), 2499);
    // The default options need no row, and id 0 has none.
    for i in 1..5000 { rows.update(i, |_| NONE); }
    rows.update(0, |_| SET);
    assert_eq!((rows.len(), rows.get(0)), (0, NONE));
    // A change of one option sees the others.
    rows.update(3, |o| Opt { passcred: true, ..o });
    rows.update(3, |o| Opt { shut: 2, ..o });
    assert_eq!(rows.get(3), Opt { passcred: true, shut: 2, ..NONE });
}

/// `next` finds every row that is wanted, once, while the caller changes them.
#[test]
fn next_walks_the_wanted_rows() {
    let rows = Rows::new(NONE);
    for i in [1, 2, 7, 4000, u32::MAX] { rows.update(i, |_| Opt { shut: (i % 2) as u8 + 1, ..NONE }); }
    let (mut id, mut seen) = (0, Vec::new());
    while let Some(n) = rows.next(id, |o| o.shut == 2) {
        rows.update(n, |o| Opt { shut: 3, ..o });
        seen.push(n);
        id = n;
    }
    assert_eq!(seen, [1, 7, u32::MAX]);
    assert_eq!([1, 2, 7, 4000, u32::MAX].map(|i| rows.get(i).shut), [3, 1, 3, 1, 3]);
}

/// Readers without the lock meet a row whole or not at all, while it comes and goes and its neighbour in the bucket too.
#[test]
fn readers_see_whole_rows() {
    static ROWS: Rows<Opt> = Rows::new(NONE);
    static STOP: AtomicBool = AtomicBool::new(false);
    let readers: Vec<_> = (0..3).map(|_| std::thread::spawn(|| {
        let mut n = 0u64;
        while !STOP.load(SeqCst) {
            for id in [1u32, 2] {
                let o = ROWS.get(id);
                assert!(o == NONE || o.passcred && o.wait == [o.wait[0]; 4] && o.wait[0] % 2 == id as u64 % 2, "{id}: {o:?}");
                n += 1;
            }
        }
        n
    })).collect();
    for k in 1..200_000u64 {
        for id in [1u32, 2] { ROWS.update(id, |_| Opt { wait: [2 * k + id as u64 % 2; 4], ..SET }); }
        ROWS.forget(1 + (k % 2) as u32);
    }
    STOP.store(true, SeqCst);
    for r in readers { assert!(r.join().unwrap() > 0); }
}
