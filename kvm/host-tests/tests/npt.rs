//! NPT flush protocol (generation + kick + wait) with real threads standing in for vCPUs.
//! The table-format tests are in `s2.rs` (`npt4::*` shared with the aarch64 format, `npt_only::*`).
use kvm::x86::flush::*;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;

#[test]
fn idle_vcpu_needs_no_kick_and_flushes_on_next_entry() {
    let g = FlushGen::new();
    let v = VcpuFlush::new();
    assert!(!v.enter(&g), "nothing requested yet");
    v.exit();
    let mut kicks = 0;
    let gen = flush_all(&g, &[&v], |_| kicks += 1, || panic!("must not wait"));
    assert_eq!((gen, kicks), (1, 0));
    assert!(v.enter(&g), "stale generation: flush at entry");
    v.exit();
    assert!(!v.enter(&g), "up to date");
}

#[test]
fn running_vcpu_is_kicked_once_and_waited_for() {
    let g = FlushGen::new();
    let v = VcpuFlush::new();
    v.enter(&g); // in the guest on generation 0
    let mut kicked = vec![];
    let mut spins = 0;
    flush_all(&g, &[&v], |i| kicked.push(i), || {
        spins += 1;
        if spins == 3 { v.exit(); } // the kick forces the #VMEXIT
    });
    assert_eq!(kicked, vec![0]);
    assert!(spins >= 3);
}

#[test]
fn entry_after_the_bump_counts_as_flushed() {
    let g = FlushGen::new();
    let v = VcpuFlush::new();
    let gen = g.request();
    assert!(v.enter(&g)); // sees gen 1 at entry, flushes
    assert!(v.done(gen));
    assert!(!v.needs_kick(gen));
}

#[test]
fn stress_no_vcpu_runs_on_a_stale_generation_after_flush_returns() {
    const N: usize = 4;
    let g = Arc::new(FlushGen::new());
    let vs: Vec<Arc<VcpuFlush>> = (0..N).map(|_| Arc::new(VcpuFlush::new())).collect();
    // `published` = generation the writer finished waiting for; a vCPU inside the guest must
    // have flushed at least that generation at its entry.
    let published = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let kick: Arc<Vec<AtomicBool>> = Arc::new((0..N).map(|_| AtomicBool::new(false)).collect());
    let violations = Arc::new(AtomicUsize::new(0));
    let mut hs = vec![];
    for i in 0..N {
        let (g, v, published, stop, kick, viol) =
            (g.clone(), vs[i].clone(), published.clone(), stop.clone(), kick.clone(), violations.clone());
        hs.push(std::thread::spawn(move || {
            while !stop.load(SeqCst) {
                let floor = published.load(SeqCst);
                v.enter(&g);
                // inside the guest: runs until kicked (or a bounded time)
                for _ in 0..200 {
                    if kick[i].swap(false, SeqCst) { break; }
                    std::hint::spin_loop();
                }
                // a writer that returned before we entered published `floor`: we must have flushed it
                if !v.done(floor) { viol.fetch_add(1, SeqCst); }
                v.exit();
            }
        }));
    }
    let refs: Vec<&VcpuFlush> = vs.iter().map(|v| &**v).collect();
    for _ in 0..2000 {
        let gen = flush_all(&g, &refs, |i| kick[i].store(true, SeqCst), || std::hint::spin_loop());
        published.fetch_max(gen, SeqCst);
    }
    stop.store(true, SeqCst);
    for h in hs { h.join().unwrap(); }
    assert_eq!(violations.load(SeqCst), 0);
}
