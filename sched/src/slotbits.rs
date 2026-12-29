//! Slot bitmaps with an exact summary, so that a walk over the task table
//! costs the words that can matter and not the size of the table.
//!
//! No locks and no other modules in here: the owner (`RunQueue`, under its
//! lock) does the writing. Host tests: `sched/slotbits-tests`.

/// `W` words of 64 slots; bit `w` of the summary is set exactly when word `w`
/// is not zero. `S` is `W / 64`. All zero = empty.
#[derive(Clone, Copy)]
pub struct SlotBits<const W: usize, const S: usize> {
    bits: [u64; W],
    sum: [u64; S],
}

impl<const W: usize, const S: usize> SlotBits<W, S> {
    pub const EMPTY: Self = {
        assert!(S * 64 == W);
        Self { bits: [0; W], sum: [0; S] }
    };

    #[inline]
    pub fn set(&mut self, w: usize, b: u64) {
        let v = self.bits[w];
        if v | b == v { return; } // no store: the line stays shared
        self.bits[w] = v | b;
        if v == 0 { self.sum[w / 64] |= 1u64 << (w % 64); }
    }

    #[inline]
    pub fn clear(&mut self, w: usize, b: u64) {
        let v = self.bits[w];
        if v & b == 0 { return; }
        self.bits[w] = v & !b;
        if v & !b == 0 { self.sum[w / 64] &= !(1u64 << (w % 64)); }
    }

    /// The slots of word `w`.
    #[inline]
    pub fn word(&self, w: usize) -> u64 { self.bits[w] }

    /// Which of the words `sw * 64 ..` are not zero.
    #[inline]
    pub fn sum(&self, sw: usize) -> u64 { self.sum[sw] }
}

/// Which words of an occupancy bitmap are full, so that the search for the
/// lowest free slot passes them 64 at a time. All zero = none is full.
pub struct FullWords<const S: usize>([u64; S]);

impl<const S: usize> FullWords<S> {
    pub const NONE: Self = Self([0; S]);

    /// Word `w` of the bitmap now reads `word`: call it after every write.
    #[inline]
    pub fn note(&mut self, w: usize, word: u64) {
        let b = 1u64 << (w % 64);
        if word == !0 { self.0[w / 64] |= b } else { self.0[w / 64] &= !b }
    }

    /// The lowest word at or above `from` with a free slot.
    #[inline]
    pub fn next(&self, from: usize) -> Option<usize> {
        let mut sw = from / 64;
        let mut mask = !0u64 << (from % 64);
        while sw < S {
            let open = !self.0[sw] & mask;
            if open != 0 { return Some(sw * 64 + open.trailing_zeros() as usize); }
            mask = !0;
            sw += 1;
        }
        None
    }
}
