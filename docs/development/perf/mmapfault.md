# mmap_fault_cached: where the ns/page go (lane mmapprof, 2026-12-13, main 5f235e87 + counters)

Measurement of the cached file-fault path behind perfab `mmap_fault_cached` (design: `mmapshare.md` in the
orch designs). x86_64, KVM, 2 vCPU, `sched.prof=1`, 64 MiB private file mapping, one byte touched per page.
Numbers are the median of 3 guest runs per file system (perfab `L` guest, `--no-a`).

## How to read the counters

`sched.prof=1` (same knob as the lock/fault profile) turns on per-stage timers (`mm::lockprof::t0/done`, off:
one relaxed load and a not-taken branch). `/proc/lockstat` prints
`prof_stage NAME calls total_ns pages`:

| stage | what it times |
|---|---|
| `fault` | whole cached hit path of `plan_user_page_fault` (lookup, run lookup, installs) |
| `lookup` / `lookup_run` | `pagecache::lookup` (first page) / `lookup_run` (the following pages), CACHE lock, BTree walk and the ref inc |
| `cache_hold` | CACHE lock held inside those two (it contains the nested `ref_inc`) |
| `ref_inc` | `pageref::inc` / `inc_many`: wait plus hold of the PAGE_REFS mutex and the `BTreeMap` insert |
| `install` / `map` | `install_cached` per page / `map_page` (PTE walk and write) per page |
| `unref` | `pageref::unref_or_free` per page (munmap, zap, exit, failed install) |
| `pin_run`, `read_copy` | read(2) hit path (pin and bounce copy, per call) |
| `ref_dec` | `pageref::dec` |

Contention shows in the existing `prof_mmlock` lines. For a clean window use
`STATS=1 FSROWS="mmap_cached seqread_cached" scripts/perfab/perfab.sh --no-a --groups fs run` with
`PERFAB_L_CMDLINE=sched.prof=1`: with `STATS` set, `ec2bench` (`EC2BENCH_LOCKSTAT=1`) writes `{"ls":...}` lines
to `raw.jsonl` that bracket only the touch loop (A..B), the munmap (B..C) and the read loop (SA..SB); diff
them per case.

## Result (ns per 4 KiB page, prof on)

Pages per fault: 15.9-16.0 (the fault-around window is full on every fault). Faults per 16 K pages: 1024-1031.

| stage (per page) | f2fs | xfs | tmpfs |
|---|---|---|---|
| bench `ns_per_op`, prof on (prof off: 335/-/346) | 360 | 364 | 392 |
| in-handler total (`fault`) | 224 | 228 | 256 |
| of which `ref_inc` (PAGE_REFS BTreeMap insert) | 166 | 170 | 186 |
| of which CACHE lock + BTree walk, ex ref_inc | 19 | 19 | 29 |
| of which `install` (`map_page` 10) | 26 | 26 | 27 |
| outside the handler (exception entry/exit, not timed) | ~135 | ~135 | ~135 |
| munmap `unref` (not in the bench) | 105 | 105 | 91 |
| read(2) hit: `read_copy` of 307 (f2fs) / 310 (xfs) / 425 (tmpfs) per page | 214 | 219 | 334 |

PAGE_REFS: 0 contended acquisitions in the touch window (single thread). CACHE hold per page 185 (f2fs), of
which the nested ref inc is 165.

## Verdict

* Main suspect (pageref global `Mutex<BTreeMap>`) CONFIRMED and bigger than guessed: 165-185 ns/page = 46-48%
  of the bench and 74% of the in-handler time (design guessed 60-120). It is the BTree insert (node allocation,
  O(log n) at 16 K entries), not lock contention; but it is done under the CACHE lock, so the CACHE hold is
  ~9x longer than the lookup itself.
* Next: a per-fault fixed cost outside the handler, ~135 ns/page = 2.2 us per fault at 16 pages (design
  guessed 60-90 with the in-handler part): it only falls with a bigger window.
* Install bookkeeping + PTE write is small: 26 ns (map 10), CACHE walk ~20. Batching (D2) can win at most
  ~40 ns/page on x86 (more on aarch64 from the barriers).
* munmap of the same pages costs 105 ns/page in `unref`, same cause (BTree remove): P1 helps unmap/exit/fork too.
* read(2) hit path: `read_copy` is 70% of the per-page read cost (214 of ~307 ns); it holds CACHE for the copy.

## Phase order by measured cost (replaces P1-P6 order)

1. P1 prefarr: ~165 ns/page fault + ~105 ns/page unmap (about half of the row).
2. P4 fawin/faalign: ~135 ns/page fixed per-fault cost; 32 pages halves it, 64 quarters it.
3. P3 readpin: needs P1; read_copy 70% of seqread_cached per-page cost.
4. P2 farun: ~25-45 ns/page x86 (aarch64 more).
5. P5 faultfill: not measured here (cold path), unchanged estimate.
6. P6 icsync: not measured (aarch64 only).

## Cost of the counters

Off: one relaxed load of `lockprof::ON` and a not-taken branch at each hook (about 6 per page on the fault +
unmap path). perfab median of 9 (3 alternating runs of 3 reps, base = main vs this tree, both knob off):
f2fs mmap_fault_cached 335 vs 347, tmpfs 346 vs 369, stat_hot_t1 (no hook on that path) f2fs 496 vs 514: the
spread (min..max 265-469) is 3-10x the effect and the untouched stat row moves as much, so the difference is
noise and ordering of the interleaved runs. Instruction-count estimate of the off cost: 2-3 ns/page (<1%).

## P1 prefarr (`mm.prefarr=1`, lane prefarr, 2026-12-13)

`mm/src/pageref.rs`: a dense `AtomicU32` per 4 KiB frame (`extra = references - 1`, 0 = sole owner) replaces the
PAGE_REFS `BTreeMap` for every frame the boot map lists as RAM. Allocated at boot in 4 MiB chunks (one page of
1024 counters per chunk, 0.1% of RAM, `[mm] prefarr: N chunks`), reached through a leaked chunk directory; a
frame without a chunk (device RAM, knob off) keeps the old map path unchanged. Existing map entries are moved
into the array at enable time. Pins stay in a small `PINS` map (the pin also holds one reference in the array),
so `sharers`, `is_pinned`, `any_pinned` and the `buddy::free` pinned-frame assert keep their meaning.

* `inc`/`inc_many`: `fetch_add(1, Relaxed)`. 0 -> 1 of a cache frame happens only under the CACHE lock
  (lookup, lookup_run, pin_run, pin_page, wt_pin); eviction reads `extra == 0` under it.
* drops (`unref_or_free`, `dec`, `unpin`): CAS loop, Release; the sole owner (count 0) does an Acquire fence
  before `buddy::free`; of N racing droppers exactly one sees 0 and frees. `buddy::free` debug-asserts the frame's
  counter is 0.
* Knob off: one relaxed load of `DIR_LEN` (0) per operation, then the old code.
* `mm.refaudit=1`: reading `/proc/lockstat` recounts the lazily mapped user pages of every address space against
  `pageref::get` (two passes): `refaudit array A under U owner_missing M over O unstable S flagged F`.
  `under` (count below PTE count, a use-after-free hazard) and `owner_missing` (a MAP_SHARED file/VMO/shm frame with
  fewer than PTEs + 1 references: the cache/object's own reference is gone) must be 0; `over` is informational
  (eager regions, exec registry and other kernel holders); `unstable` = a mismatch whose value changed between the
  two passes (reported, not dropped). Eager VMAs are not audited.
* Review fixes (lane prefarr2): `pin`/`unpin` change the counter under the `PINS` lock and `sharers` reads counter and
  pin count under it once `PIN_TOTAL > 0` (a pin was briefly visible as a second mapper's absence, letting a
  sibling's mprotect map a shared frame writable); migration clears the buddy track bit; counters saturate at 2^31
  (frame leaked, logged once) instead of wrapping. The "inc of extra==0 on a cache frame without the CACHE lock"
  debug assert is NOT implemented (no cheap call-site check); `refaudit` covers it. Test: `ktest=pinrace`
  (`runtests --suite pinrace`): pin/unpin on two CPUs vs `sharers` on two others, must always read 2.

Results (x86_64 KVM, perfab `L`, `--no-a`, `sched.prof=1`, 3 alternating rounds x 3 reps = 9 samples, ns/op):

| row | knob 0 | knob 1 |
|---|---|---|
| f2fs mmap_fault_cached | 330 | 185 |
| xfs mmap_fault_cached | 345 | 182 |
| tmpfs mmap_fault_cached | 372 | 204 |
| f2fs stat_hot_t1 / open_close_t1 | 501 / 1483 | 503 / 1475 |
| xfs stat_hot_t1 / open_close_t1 | 1279 / 1893 | 1263 / 1800 |
| tmpfs stat_hot_t1 / open_close_t1 | 522 / 1214 | 523 / 1222 |

Stage counters (f2fs, touch loop): `ref_inc` ~72 -> 5 ns/page (the whole-run figure was 165 in P0, the first
window included cold inserts), `cache_hold` 92 -> 30, munmap `unref` 90 -> 7 ns/page. Each run touches 16384
pages (64 MiB); 9 runs per cell.
