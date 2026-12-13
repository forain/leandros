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
