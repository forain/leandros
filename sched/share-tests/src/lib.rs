//! Host tests: `share.rs` included verbatim.
extern crate alloc;
#[path = "../../src/share.rs"]
pub mod share;

#[cfg(test)]
mod tests {
    use super::share::*;

    const L: Limits = Limits { max: 100, reserve: 10, share: 40 };
    fn user(uid: u32) -> Payer { Payer { uid, privileged: false } }
    const ROOT: Payer = Payer { uid: 0, privileged: true };

    #[test]
    fn limits() {
        assert_eq!(L.check(user(1), 39, 39), Ok(()));
        assert_eq!(L.check(user(1), 40, 40), Err(Refused::Share));
        assert_eq!(L.check(user(1), 0, 89), Ok(()));
        assert_eq!(L.check(user(1), 0, 90), Err(Refused::Full));
        assert_eq!(L.check(ROOT, 99, 99), Ok(()));
        assert_eq!(L.check(ROOT, 0, 100), Err(Refused::Full));
        // User 0 without the capabilities is a user like the others.
        assert_eq!(L.check(user(0), 40, 40), Err(Refused::Share));
    }

    #[test]
    fn counts_by_user() {
        let mut s = Shares::new();
        assert_eq!(s.of(7), 0);
        for _ in 0..3 { assert!(s.add(7)); }
        assert!(s.add(8));
        assert_eq!((s.of(7), s.of(8), s.total()), (3, 1, 4));
        for _ in 0..3 { s.sub(7); }
        assert_eq!((s.of(7), s.of(8), s.total()), (0, 1, 1));
        s.sub(7); // nothing left of that user: no change
        assert_eq!((s.of(8), s.total()), (1, 1));
        for _ in 0..5 { assert!(s.add(7)); }
        s.sub_n(7, 0);
        s.sub_n(7, 3);
        assert_eq!((s.of(7), s.of(8), s.total()), (2, 1, 3));
        s.sub_n(7, 9); // no more than there are
        assert_eq!((s.of(7), s.of(8), s.total()), (0, 1, 1));
    }

    #[test]
    fn many_users_against_a_map() {
        let mut s = Shares::new();
        let mut m = std::collections::HashMap::new();
        let mut x = 1u64;
        for i in 0..400_000u32 {
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            let uid = (x % 3000) as u32 * 65536 + (x >> 40) as u32 % 3;
            // Grows first, then shrinks to nothing.
            if (x >> 20) % 100 < if i < 200_000 { 60 } else { 35 } {
                assert!(s.add(uid));
                *m.entry(uid).or_insert(0usize) += 1;
            } else if let Some(n) = m.get_mut(&uid) {
                s.sub(uid);
                *n -= 1;
                if *n == 0 { m.remove(&uid); }
            }
            if i % 1000 == 0 {
                assert_eq!(s.total(), m.values().sum::<usize>());
                for (u, n) in &m { assert_eq!(s.of(*u), *n); }
            }
        }
        for (u, n) in m { for _ in 0..n { s.sub(u); } assert_eq!(s.of(u), 0); }
        assert_eq!(s.total(), 0);
    }
}
