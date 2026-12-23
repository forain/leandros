//! Host tests: `ring.rs` included verbatim.
#[path = "../../src/ring.rs"]
pub mod ring;

#[cfg(test)]
mod tests {
    use super::ring::*;

    struct V(Vec<Node>);
    impl Nodes for V { fn node(&self, i: usize) -> &Node { &self.0[i] } }
    fn nodes(n: usize) -> V { V((0..n).map(|_| Node::new()).collect()) }

    fn members<const H: usize>(r: &Ring<H>, n: &V, key: u32) -> Vec<usize> {
        let mut out = vec![];
        let mut c = r.find(n, key);
        while let Some(i) = c {
            assert!(out.len() <= n.0.len(), "ring {key} does not end");
            out.push(i);
            c = Ring::<H>::next(n, i);
        }
        out
    }

    #[test]
    fn keeps_the_order_of_insertion() {
        let (mut r, n) = (Ring::<8>::new(), nodes(10));
        for i in [3, 1, 7, 0] { r.set(&n, i, 42); }
        assert_eq!(members(&r, &n, 42), [3, 1, 7, 0]);
        r.set(&n, 1, 42); // same key: keeps its place
        assert_eq!(members(&r, &n, 42), [3, 1, 7, 0]);
        r.set(&n, 3, 0); // the representative leaves
        assert_eq!(members(&r, &n, 42), [1, 7, 0]);
        r.set(&n, 0, 0);
        r.set(&n, 1, 0);
        r.set(&n, 7, 0);
        assert_eq!(r.find(&n, 42), None);
        assert_eq!(r.find(&n, 0), None);
    }

    #[test]
    fn keys_of_one_bucket_stay_apart() {
        let (mut r, n) = (Ring::<8>::new(), nodes(9));
        for i in 0..9 { r.set(&n, i, 5 + 8 * (i as u32 % 3)); }
        assert_eq!(members(&r, &n, 5), [0, 3, 6]);
        assert_eq!(members(&r, &n, 13), [1, 4, 7]);
        assert_eq!(members(&r, &n, 21), [2, 5, 8]);
        assert_eq!(r.find(&n, 29), None);
        for i in [1, 4, 7] { r.set(&n, i, 0); } // the middle of the chain
        assert_eq!(members(&r, &n, 5), [0, 3, 6]);
        assert_eq!(members(&r, &n, 21), [2, 5, 8]);
    }

    /// The walk the kernel does: the next member is read before the current
    /// one is used, and the body moves the current one to another ring.
    #[test]
    fn moving_the_current_member_does_not_end_the_walk() {
        let (mut r, n) = (Ring::<8>::new(), nodes(100));
        for i in 0..100 { r.set(&n, i, 7); }
        let mut seen = 0;
        let mut c = r.find(&n, 7);
        while let Some(i) = c {
            c = Ring::<8>::next(&n, i);
            assert_eq!(i, seen);
            seen += 1;
            if i % 3 != 1 { r.set(&n, i, 15); }
        }
        assert_eq!(seen, 100);
        assert_eq!(members(&r, &n, 7).len(), 33);
        assert_eq!(members(&r, &n, 15).len(), 67);
    }

    #[test]
    fn random_moves_match_a_model() {
        const N: usize = 300;
        let (mut r, n) = (Ring::<16>::new(), nodes(N));
        let mut model: Vec<Vec<usize>> = vec![vec![]; 40];
        let mut of = [0usize; N];
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move |m: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % m as u64) as usize };
        for step in 0..200_000 {
            let (i, k) = (rnd(N), if rnd(3) == 0 { 0 } else { rnd(40) });
            r.set(&n, i, k as u32);
            if of[i] != k {
                let o = of[i];
                model[o].retain(|&y| y != i);
                if k != 0 { model[k].push(i); }
                of[i] = k;
            }
            assert_eq!(n.0[i].key(), k as u32);
            if step % 64 == 0 {
                for (k, m) in model.iter().enumerate().skip(1) { assert_eq!(&members(&r, &n, k as u32), m); }
            }
        }
    }
}
