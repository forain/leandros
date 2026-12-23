#![allow(dead_code)]
extern crate alloc;
#[path = "../../vfs/src/plock.rs"]
mod plock;

#[cfg(test)]
mod tests {
    use super::plock::*;

    const K: LockKey = LockKey::Ino(7, 1);
    fn posix(pid: u32) -> Owner { Owner { key: K, flock: false, pid, files: pid as u64, ofd: 0 } }
    /// What another process meets: (start, end, exclusive), one after the other.
    fn seen(t: &Table) -> Vec<(u64, u64, bool)> {
        let (mut v, mut at) = (vec![], 0);
        while let Some(l) = t.conflict(&posix(99), at, u64::MAX, true) {
            v.push((l.start, l.end, l.exclusive));
            if l.end == u64::MAX { break; }
            at = l.end;
        }
        v
    }

    #[test]
    fn split_and_join() {
        let (mut t, a) = (Table::new(), posix(1));
        assert_eq!(t.set(&a, 0, 100, Some(true)), Ok(false));
        assert_eq!(t.set(&a, 100, 150, Some(true)), Ok(false));
        assert_eq!(seen(&t), [(0, 150, true)]);
        assert_eq!(t.set(&a, 40, 60, None), Ok(true));
        assert_eq!(seen(&t), [(0, 40, true), (60, 150, true)]);
        assert_eq!(t.set(&a, 10, 20, Some(false)), Ok(true));
        assert_eq!(seen(&t), [(0, 10, true), (10, 20, false), (20, 40, true), (60, 150, true)]);
        assert_eq!(t.set(&a, 45, 50, None), Ok(false));
        assert_eq!(t.set(&a, 0, u64::MAX, Some(true)), Ok(true));
        assert_eq!(seen(&t), [(0, u64::MAX, true)]);
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn owners() {
        let mut t = Table::new();
        let (a, b) = (posix(1), posix(2));
        let ofd = Owner { ofd: 5, ..a };
        let fl = Owner { flock: true, ..ofd };
        t.set(&a, 0, 10, Some(false)).unwrap();
        assert!(t.conflict(&b, 0, 5, false).is_none() && t.conflict(&b, 0, 5, true).is_some() && t.conflict(&b, 10, 20, true).is_none());
        assert!(t.conflict(&a, 0, 5, true).is_none() && t.conflict(&ofd, 0, 5, true).is_some() && t.conflict(&fl, 0, 5, true).is_none());
        t.set(&ofd, 20, 30, Some(true)).unwrap();
        t.set(&fl, 0, u64::MAX, Some(true)).unwrap();
        assert!(t.has_posix(1) && !t.has_posix(2));
        assert!(t.drop_owner(&a) && !t.drop_owner(&a) && !t.has_posix(1) && t.len() == 2);
        assert_eq!((t.drop_ofd(5), t.drop_ofd(5), t.len()), (Some(K), None, 0));
    }

    #[test]
    fn owner_is_the_table() {
        // Two processes that share a descriptor table share its locks.
        let mut t = Table::new();
        let (a, b) = (posix(1), Owner { pid: 2, ..posix(1) });
        t.set(&a, 0, 10, Some(true)).unwrap();
        assert!(t.conflict(&b, 0, 10, true).is_none());
        assert_eq!(t.set(&b, 0, 5, None), Ok(true));
        assert_eq!(seen(&t), [(5, 10, true)]);
        t.set(&Owner { key: LockKey::Ino(7, 2), ..b }, 0, 5, Some(true)).unwrap();
        assert!(t.drop_files(1).is_some() && t.drop_files(1).is_some() && t.drop_files(1).is_none() && t.len() == 0);
    }

    /// Against one byte per offset.
    #[test]
    fn model() {
        let mut x = 0x1234_5678_9abc_def1u64;
        let mut rnd = |n: u64| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x % n };
        let (mut t, a) = (Table::new(), posix(1));
        let mut m = [None; 40];
        for _ in 0..50_000 {
            let s = rnd(40) as usize;
            let e = s + 1 + rnd(40 - s as u64) as usize;
            let ty = [None, Some(false), Some(true)][rnd(3) as usize];
            // somebody gets something new exactly if a byte was locked and is not now, or changes its type
            let freed = m[s..e].iter().any(|b: &Option<bool>| b.is_some() && *b != ty);
            assert_eq!(t.set(&a, s as u64, e as u64, ty), Ok(freed));
            m[s..e].fill(ty);
            let mut want = vec![];
            let mut i = 0;
            while i < 40 {
                let from = i;
                while i < 40 && m[i] == m[from] { i += 1; }
                if let Some(ex) = m[from] { want.push((from as u64, i as u64, ex)); }
            }
            assert_eq!(seen(&t), want);
            assert_eq!(t.len(), want.len());
        }
    }

    #[test]
    fn full() {
        let (mut t, a) = (Table::new(), posix(1));
        for i in 0..MAX_LOCKS as u64 - 1 { t.set(&a, i * 10, i * 10 + 5, Some(true)).unwrap(); }
        assert_eq!(t.set(&posix(2), 5, 6, Some(true)), Ok(false));
        assert_eq!(t.set(&posix(2), 7, 8, Some(true)), Err(()));
        assert_eq!(t.set(&a, 1, 2, None), Err(()));
        assert_eq!(t.set(&a, 0, 5, None), Ok(true));
        assert_eq!(t.set(&a, 11, 12, None), Ok(true));
    }

    /// As the Linux host answers.
    #[test]
    fn ranges() {
        const M: i64 = i64::MAX;
        let end = u64::MAX;
        for (b, s, l, want) in [
            (0, 0, 0, Ok((0, end))), (0, -1, 0, Err(-22)), (0, 10, -10, Ok((0, 10))), (0, 10, -11, Err(-22)), (0, M, 2, Err(-75)),
            (0, M, 1, Ok((M as u64, end))), (100, M, 0, Err(-75)), (100, -101, 0, Err(-22)), (0, 0, i64::MIN, Err(-22)),
            (0, 1, M, Ok((1, end))), (0, 0, M, Ok((0, M as u64))), (1000, -10, 0, Ok((990, end))), (100, 5, 5, Ok((105, 110))),
        ] { assert_eq!(range(b, s, l), want, "{b} {s} {l}"); }
    }
}
