//! The times of `fscore::synth` files. A process of its own: the clock is one for all trees.
use fscore::synth::*;
use fscore::*;
use std::sync::atomic::{AtomicU64, Ordering};

static NOW: AtomicU64 = AtomicU64::new(100);
static SET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CLOCK: Clock = Clock {
    now: || NOW.load(Ordering::Relaxed) as i64,
    shown: |t| if SET.load(Ordering::Relaxed) && t < 1000 { t + 1_000_000 } else { t },
    set: || SET.load(Ordering::Relaxed),
};

/// A file is as old as the first look at it; a stamp from before the clock was set is moved, and not cached until then.
#[test]
fn times_follow_the_clock() {
    set_clock(&CLOCK);
    let s = Synth::new("sysfs");
    let f = s.add_path("a", Spec::text("x")).unwrap();
    let (a, ttl) = s.getattr_ttl(Ino(f)).unwrap();
    assert_eq!((a.mtime_ns, a.atime_ns, a.ctime_ns), (100, 100, 100));
    assert!(ttl < TTL_FOREVER);
    NOW.store(2_000_000, Ordering::Relaxed);
    SET.store(true, Ordering::Relaxed);
    let (a, ttl) = s.getattr_ttl(Ino(f)).unwrap();
    assert_eq!((a.mtime_ns, ttl), (1_000_100, TTL_FOREVER));
    let g = s.add_path("b", Spec::text("x")).unwrap();
    assert_eq!(s.getattr(Ino(g)).unwrap().mtime_ns, 2_000_000);
}
