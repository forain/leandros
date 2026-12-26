# spin 0.9.8, LeandrOS patch

Upstream spin 0.9.8 plus one change (lane pools, 2026-10-19):

- `src/held.rs`: a hook (`spin::held::set_hook`) called on every
  `SpinMutex` acquire (`lock`, a successful `try_lock`) and guard drop.
- `src/mutex/spin.rs`: the call sites: `lock`, `try_lock`, the guard drop,
  and `force_unlock` (the release of a forgotten guard; lane ipcregress
  2026-10-24: without it `TrackedGuard::unlocked` leaked one count per call).

The kernel installs the hook in `sched::spinheld` and keeps a per-CPU count of
held `spin::Mutex`es: `might_sleep()` reports a sleep with one held, the
voluntary-switch path (`sched::yield_now`) reports it and carries the count
with the task, and `preempt_check` defers preemption while it is non-zero.
Benches, examples and the criterion dev-dependency were dropped.

Lane pikexec5 (2026-10-31): `held::set_park_hook` / `held::park_poll`, called
first in `RelaxStrategy for Spin::relax`, so a CPU spinning (IRQs masked) on a
`spin::Mutex` whose holder already parked for kexec reaches a park point. One
relaxed load when unset.

Lane tlbc0 (2026-12-06): `held::set_relax_hook`, also called from
`held::park_poll`. The kernel installs the x86_64 TLB-shootdown ack there so
every `spin::Mutex` spinner (IRQs masked) acks pending flushes. One relaxed
load when unset.

Lane lockdep (2026-12-08): `held::set_lockdep_hook` (event, lock-word address,
call-site `Location`), called by `SpinMutex::lock` (before the CAS, `LD_ENTER`),
a successful `try_lock` (`LD_TRY`), the guard drop and `force_unlock`
(`LD_EXIT`). `lock`/`try_lock` (and `Mutex::lock`/`try_lock`) are
`#[track_caller]`. One relaxed load when unset; the kernel installs it only
with `lockdep=1|strict` (sched/src/lockdep.rs). The call itself is out of
line (`ld_call`), so that a lock site holds only the load and a branch.

Lane w6/lockdep (2026-12-24): `held::LockKey`, `lock_keyed` and `try_lock_keyed`: the locks of one kind (one per
file, pipe, hash bucket) give the hook a common static, so that the checker makes one class of them. `ld_enter` and
`try_lock_quiet` are the two halves of `lock` for callers that spin by themselves (`TrackedMutex`); `LD_NESTED`
marks a second lock of the same kind. The lock itself is as before.

Lane kallocpol (2026-12-20): `held::set_rw_hook`, called when an `RwLock` guard
is made or dropped and around a `Once` initialiser. `sched::spinheld` counts
them apart from the mutexes; only the allocator slow path reads that count (it
must not wait for memory while other CPUs spin on such a lock). One relaxed
load when unset.
