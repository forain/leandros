# mmap_fault_cached: where the ns/page go (lane mmapprof, 2026-12-13, main 5f235e87 + counters)

> **Historical numbers** (2026-12-13). The counters are still there; the numbers are from that day.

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

## P1 prefarr (`mm.prefarr`, default 1 since lane prefarflip; `mm.prefarr=0` disables, lane prefarr, 2026-12-13)

`mm/src/pageref.rs`: a dense `AtomicU32` per 4 KiB frame (`extra = references - 1`, 0 = sole owner) replaces the
PAGE_REFS `BTreeMap` for every frame the boot map lists as RAM. Allocated at boot in 4 MiB chunks (one page of
1024 counters per chunk, 0.1% of RAM, `[mm] prefarr: N chunks`), reached through a leaked chunk directory; a
frame without a chunk (device RAM, knob off) keeps the old map path unchanged. Existing map entries are moved
into the array at enable time. Pins stay in a small `PINS` map (the pin also holds one reference in the array),
so `sharers`, `is_pinned`, `any_pinned` and the `buddy::free` pinned-frame assert keep their meaning.

* `inc`/`inc_many`: `fetch_add(1, Relaxed)`. 0 -> 1 of a cache frame happens only under the CACHE lock
  (lookup, lookup_run, pin_run, pin_page, wt_update); eviction reads `extra == 0` under it.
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

## P4 fawin (`mm.fawin=<pages>`, `mm.faalign=0|1`, lane fawin, 2026-12-13)

Built: the cached-hit fault of a file VMA (`plan_user_page_fault`, mm/src/vmm.rs) maps the window with batched
`lookup_run` calls. `mm.fawin` = window in pages (rounded down to a power of two, 1..128, default 16 = old
behaviour), also the read-ahead window of a cache miss. `mm.faalign=1` aligns the window to a multiple of
`fawin` in FILE page offsets (Linux `fault_around_bytes`): pages before the fault are mapped too (the contiguous
absent, cached suffix before it), then the pages after it up to the window end. Never past the VMA, never an
already-present page (the run stops there), only pages already in the page cache (no allocation, no I/O; the
EOF/SIGBUS decision is unchanged, it is made for the faulting page before this code), read-only install, write
faults on private mappings still COW, shared-writable "write-around" keeps its own per-page loop. Defaults
unchanged. ec2bench: `mmap_fault_cached` now touches 2 x 16384 pages per run; new rows `mmap_sparse` (1 page per
64 KiB over the 64 MiB file) and `mmap_sparse1m` (1 page per MiB), both with `rss_pages_per_touch`.

Caveats: the value is rounded down to a power of two (e.g. 100 becomes 64). `faalign` only affects the
cache-hit path; a cache-miss read-ahead always runs forward from the fault. The shared-write write-around loop
ignores `fawin` (fixed 16 pages). With `fawin=128` the miss bounce buffer is 512 KiB per fault. The cache-hit
path keeps a 16-entry stack array for windows up to 16 and only zero-fills the 128-entry one for larger windows.

x86_64 KVM perfab (`L` only, FSROWS subset, 3 reps; second sweep 5 reps; load average 4-10 on the host, spread
of a cell is +-10-20 %, so differences below that are noise). ns/page, exec = us/exec:

| prefarr | fawin/align | root cached | f2fs cached | xfs cached | tmpfs cached | f2fs cold | exec f2fs/tmpfs | sparse1m f2fs (ns/touch, RSS pages/touch) |
|---|---|---|---|---|---|---|---|---|
| 0 | 16/0 (today) | 272-347 | 328 | 291 | 407 | 1578 | 79/82 | 3851, 16 |
| 0 | 32/0 | 242-309 | 280 | 301 | 288 | 1409 | 77/82 | 8508, 32 |
| 0 | 32/1 | 239-270 | 230 | 261 | 292 | 1376 | 78/79 | 7340, 32 |
| 0 | 64/0 | 219-277 | 219 | 221 | 286 | 1445 | 87/82 | 14803, 64 |
| 0 | 64/1 | 211-247 | 229 | 269 | 293 | 1364 | 83/83 | 12533, 64 |
| 0 | 128/0 | 215 | 212 | 225 | 253 | 1364 | 92/91 | - |
| 1 | 16/0 (today) | 133-134 | 137-240 | 137-203 | 146-148 | 1368 | 69-77/67-68 | 1665, 16 |
| 1 | 32/0 | 116-119 | 119-123 | 120-127 | 131-150 | 1256 | 70/69-71 | 2255, 32 |
| 1 | 32/1 | 115-123 | 120-130 | 118-123 | 140-146 | 1240 | 69-71/69 | 2446, 32 |
| 1 | 64/0 | 107-109 | 119-120 | 106-116 | 127-134 | 1249 | 74/74-75 | 4187, 64 |
| 1 | 64/1 | 112-118 | 113 | 122-130 | 121-135 | 1235 | 78-80/75 | 3413, 64 |
| 1 | 128/0 | 106 | 117 | 123 | 131 | 1357 | 89/84 | - |

Reading: the fixed per-fault cost is only ~15-20 ns/page of the 130 left after prefarr (16 -> 32 pages: -12 to
-15 %, 64: -18 to -20 %, 128: no more). Cold is read-bound (+-8 %). exec_small is level up to 32 and +7 % at 64,
+15-25 % at 128 (it maps pages the process never touches). The sparse touch is the cost: a window of W pages is
installed per touch, so a touch every MiB costs ~W x 55 ns more and RSS per touch rises 16 -> W pages (a 64 KiB
stride is covered by any window: RSS is the whole file in every cell, the row only shows the cost of the extra
installs, 3.5 -> 2.7 us at prefarr 0 and 1.8 -> 0.9 us at prefarr 1 because fewer faults).
Full `--groups fs` default vs 32/1 (prefarr=1, 3 reps): mmap_fault_cached root 154 -> 116, f2fs 138 -> 121,
xfs 174 -> 123, tmpfs 178 -> 162; every other fs row within noise except `open_close_t4` (+40-64 % on
root/f2fs, a row without any mmap or fault path: host-load noise, not re-run).

Recommendation: keep the default 16/0. 32/aligned gives -12-25 % on the fault row but makes the sparse-touch
row 1.4-2x worse (RSS per touch 16 -> 32), which fails the "<= today on every row" rule. A flip is a separate
decision (an adaptive window that grows only on sequential faults, design D4 optional, would avoid the sparse cost).

## P2 farun (`mm.farun=0|1`, default 0): built, not measured

A shared mapping of a memfd on memfs (`memfd.memfs=1`) is mapped as runs whatever this option says, since 2026-12-28.

Since 2026-12-25 it also covers the pages a fault has just read, and the writable neighbours of a store to a tmpfs file or a
memfd (`written` bits of `install_cached_run`). A page that is not in the cache is read with a window of `mm.fawin`, and
readahead decides how much more goes into the cache. Since 2026-12-30 such a read keeps the history of `mm.faadapt` (a reader in
order starts its window anew no longer at every page that had to be read), and `mm.faadapt` leaves executable mappings at the
window of `mm.fawin`: `exec_small` lost 7 % at a fixed 64 pages. `MADV_SEQUENTIAL` still widens those.

The cached neighbours of a file fault (forward and backward part of the window) are installed by
`install_cached_run`: one `try_prepare`, one page-table walk per leaf table (`paging::map_run`), one copy into the
frame table and, on aarch64, one `dsb ishst; isb` instead of one per page.

Since 2026-12-30 the faulting page of a read fault is part of that run, on every file and not only on memfds of memfs: one
page-cache lookup and one table walk for the fault, where there were two of each with this option and one walk and barrier per
page without it. A store to a page of a private mapping that is not mapped yet makes the process's copy at once
(`install_own_copy`): one exception and no flush, where the page was first mapped read-only and the store faulted again. When the
page before it is written too, that fault maps no neighbours, since stores in order would have to take each of them away again.
Stores to shared mappings of files on a disk file system keep the old path (their `page_mkwrite` may sleep), and so does everything with
`mm.fawin` above 64 or `mm.faalign=1`. `/bin/mmapbench file` has the rows (`f_*` a file of the root, `m_*` a memfd).

Not yet measured. To decide about the default (quiet host, 5 pairs), with the image's
cmdline changed between the two sides:

* rows `mmap_fault_cached`, `mmap_sparse`, `mmap_sparse1m`, `exec_small` on root, f2fs, xfs and tmpfs;
* rows `memfd_map`, `memfd_rfault`, `memfd_fault`, `memfd_shm` of `/bin/memfdbench`;
* cells `mm.farun=0`, `mm.farun=1`, `mm.faadapt=1`, `mm.farun=1 mm.faadapt=1`; the memfd rows also with `memfd.memfs=1`;
* on x86_64 under KVM and on a Pi 5 (Cortex-A76), where one barrier for a run instead of one a page counts most;
* the file rows, once for each cell, with `FSROWS` naming the rows (`scripts/perfab/perfab.sh` is quiet by itself, and runs on a
  Pi 5 too): `PERFAB_L_CMDLINE="mm.farun=1" FSROWS="mmap_cached mmap_sparse mmap_sparse1m exec" scripts/perfab/perfab.sh --no-a --groups fs --reps 5 all`;
* the memfd rows: boot the image with the words of the cell and run `/bin/memfdbench`, five boots of each cell in turn;
* flip `mm.farun` if the fault rows gain and nothing loses more than 2 %; flip `mm.faadapt` only if `mmap_sparse1m`
  (time and `rss_pages_per_touch`) also stays level.
