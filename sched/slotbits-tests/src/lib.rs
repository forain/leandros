//! Host tests: `slotbits.rs` included verbatim, compared with plain walks.
#[path = "../../src/slotbits.rs"]
pub mod slotbits;

#[cfg(test)]
mod tests {
    use super::slotbits::*;

    const W: usize = 512;
    const S: usize = W / 64;
    type Bits = SlotBits<W, S>;

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 8) as usize % n
        }
    }

    fn exact(b: &Bits) {
        for w in 0..W {
            assert_eq!(b.sum(w / 64) >> (w % 64) & 1 == 1, b.word(w) != 0, "word {w}");
        }
    }

    #[test]
    fn summary_follows_the_words() {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        let mut b = Box::new(Bits::EMPTY);
        let mut model = vec![0u64; W];
        for n in 0..60_000 {
            // Few words, so that they empty again and again.
            let (w, bit) = ([0, 1, 63, 64, 65, 300, 511][r.below(7)], 1u64 << r.below(4));
            if r.below(2) == 0 { b.set(w, bit); model[w] |= bit } else { b.clear(w, bit); model[w] &= !bit }
            assert_eq!(b.word(w), model[w]);
            if n % 64 == 0 { exact(&b); }
        }
        exact(&b);
    }

    #[test]
    fn clearing_a_clear_bit_or_setting_nothing_changes_nothing() {
        let mut b = Box::new(Bits::EMPTY);
        b.set(70, 0);
        b.clear(70, 1);
        exact(&b);
        b.set(70, 6);
        b.clear(70, 1);
        assert_eq!(b.word(70), 6);
        exact(&b);
    }

    /// The word sets of the wake walk: `all | ux | (wx & kx)` of the summaries
    /// must hold every word where the same of the words is not zero.
    #[test]
    fn no_candidate_word_is_left_out() {
        let mut r = Rng(77);
        let mut m: Vec<Bits> = vec![Bits::EMPTY; 4];
        for _ in 0..300 {
            for _ in 0..40 {
                let (k, w, bit) = (r.below(4), r.below(W), 1u64 << r.below(3));
                if r.below(3) != 0 { m[k].set(w, bit) } else { m[k].clear(w, bit) }
            }
            for w in 0..W {
                let cand = m[0].word(w) | m[1].word(w) | (m[2].word(w) & m[3].word(w));
                let sw = w / 64;
                let sum = m[0].sum(sw) | m[1].sum(sw) | (m[2].sum(sw) & m[3].sum(sw));
                assert!(cand == 0 || sum >> (w % 64) & 1 == 1, "word {w}");
            }
        }
    }

    /// `RunQueue::free_slot` over the full words and over all words: the same
    /// slot, with slots that are free but held back too.
    #[test]
    fn lowest_free_slot_is_the_same() {
        const W: usize = 192;
        let mut r = Rng(5);
        let mut occ = vec![0u64; W];
        let mut full = FullWords::<{ W / 64 }>::NONE;
        let mut held = vec![false; W * 64];
        let plain = |occ: &[u64], held: &[bool]| (0..W * 64).find(|&i| occ[i / 64] >> (i % 64) & 1 == 0 && !held[i]);
        let quick = |occ: &[u64], full: &FullWords<{ W / 64 }>, held: &[bool]| {
            let mut from = 0;
            while let Some(w) = full.next(from) {
                let mut free = !occ[w];
                assert!(free != 0, "word {w} is full");
                while free != 0 {
                    let i = w * 64 + free.trailing_zeros() as usize;
                    if !held[i] { return Some(i); }
                    free &= free - 1;
                }
                from = w + 1;
            }
            None
        };
        // Fill the table, then live near full, near empty and in between.
        for (steps, fill) in [(W * 64 + 10, 100), (30_000, 50), (20_000, 20), (20_000, 80)] {
            for _ in 0..steps {
                let slot = quick(&occ, &full, &held);
                assert_eq!(slot, plain(&occ, &held));
                let i = if r.below(100) < fill { slot } else { None };
                if let Some(i) = i {
                    occ[i / 64] |= 1 << (i % 64);
                    full.note(i / 64, occ[i / 64]);
                } else if fill != 100 {
                    let i = r.below(W * 64);
                    if occ[i / 64] >> (i % 64) & 1 == 1 {
                        occ[i / 64] &= !(1 << (i % 64));
                        full.note(i / 64, occ[i / 64]);
                        held[i] = r.below(8) == 0;
                    } else { held[i] = false; }
                }
            }
        }
    }

    #[test]
    fn next_word_at_the_edges() {
        let mut f = FullWords::<2>::NONE;
        assert_eq!((f.next(0), f.next(127), f.next(128)), (Some(0), Some(127), None));
        for w in 0..127 { f.note(w, !0); }
        assert_eq!((f.next(0), f.next(64)), (Some(127), Some(127)));
        f.note(127, !0);
        assert_eq!(f.next(0), None);
        f.note(63, !1);
        assert_eq!((f.next(0), f.next(63), f.next(64)), (Some(63), Some(63), None));
    }
}
