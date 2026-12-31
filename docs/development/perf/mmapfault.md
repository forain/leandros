# Mapped-file faults

This page is about the cost of a page fault on a file page that is already in the page cache: the perfab row `mmap_fault_cached` (a 64 MiB private mapping, one byte touched in every page). It lists the counters that split the cost into stages, the last numbers, and the options that change the path. How the fault path works is in [Memory management](../../kernel/memory.md).

## Stage counters

`sched.prof=1` turns on timers around the stages of the path (`mm::lockprof`). `/proc/lockstat` then prints one line `prof_stage NAME calls total_ns pages` for each stage. With the option off, each hook is one load and a branch that is not taken.

| Stage | What it times |
|---|---|
| `fault` | The whole path of a fault that finds its page in the cache: lookup, run lookup, installs |
| `lookup`, `lookup_run` | The page-cache lookup of the first page and of the following pages, with the cache lock and the reference increment |
| `cache_hold` | The time the cache lock is held inside those two |
| `ref_inc`, `ref_dec` | Taking and dropping a page reference |
| `install`, `map` | Bookkeeping for one page, and the page-table write inside it |
| `unref` | Dropping the reference of a page at `munmap`, exit or a failed install |
| `pin_run`, `read_copy` | The `read` path on a cached page: pin and copy, for each call |

For counters that cover only the timed loop of a row, run

```bash
STATS=1 PERFAB_L_CMDLINE=sched.prof=1 FSROWS="mmap_cached seqread_cached" \
    scripts/perfab/perfab.sh --no-a --groups fs run
```

and subtract the `{"ls":...}` lines of each case in `raw.jsonl`.

## Numbers

Measured 2026-12-13 in an x86_64 KVM guest with 2 vCPUs, default options (`mm.prefarr=1`, window of 16 pages), ns for each 4 KiB page.

| Row | tmpfs | f2fs | xfs |
|---|---:|---:|---:|
| `mmap_fault_cached`, 9 samples, `sched.prof=1` | 204 | 185 | 182 |
| the same with `mm.prefarr=0` | 372 | 330 | 345 |

Every fault maps a full window, so 16 pages cost one fault. Of the time for one page, the reference count takes about 5 ns, the cache lock is held for about 30 ns, the install takes 26 ns (10 ns of it the page-table write), and the fixed cost of entering and leaving the fault handler is 15 to 20 ns at 16 pages for each fault. `munmap` of such a page costs 7 ns in `unref`.

The per-frame reference counts (`mm.prefarr`, on by default) are what halved this row: before, every reference was an insert into one tree under a mutex, 70 to 165 ns for each page, made while the cache lock was held.

A cached `read` of the same files cost 307 ns (f2fs), 310 ns (xfs) and 425 ns (tmpfs) for each page that day, about 70% of it in `read_copy`.

## The fault-around window

`mm.fawin=<pages>` sets how many cached pages one fault maps (a power of two from 1 to 128, default 16); it is also the read window of a fault that misses the cache. `mm.faalign=1` aligns the window to a multiple of its size in the file, so pages before the faulting one are mapped too. A window never crosses the end of the mapping, stops at a page that is already mapped, and takes only pages that are in the cache. The write-around loop of shared writable mappings always uses 16 pages. With `mm.fawin=128` the buffer of a fault that misses is 512 KiB.

Sweep of 2026-12-13 (x86_64 KVM, 3 to 5 repetitions, host load average 4 to 10, so differences below 20% are noise):

| `fawin` / `faalign` | `mmap_fault_cached` f2fs (ns per page) | `exec_small` f2fs (µs) | `mmap_sparse1m` f2fs (ns per touch) | Resident pages per touch |
|---|---:|---:|---:|---:|
| 16 / 0 (default) | 137 to 240 | 69 to 77 | 1665 | 16 |
| 32 / 0 | 119 to 123 | 70 | 2255 | 32 |
| 32 / 1 | 120 to 130 | 69 to 71 | 2446 | 32 |
| 64 / 0 | 119 to 120 | 74 | 4187 | 64 |
| 64 / 1 | 113 | 78 to 80 | 3413 | 64 |
| 128 / 0 | 117 | 89 | | |

The default stays at 16 pages without alignment. A window of 32 pages makes the dense row 12 to 25% faster, but a program that touches one page in every MiB (`mmap_sparse1m`) pays for the pages it never uses: 1.4 to 2 times the time and twice the resident memory. `exec_small` gets slower from 64 pages on for the same reason. `mm.faadapt=1` grows the window only on sequential faults and would avoid that cost; it acts on cached pages only and is not measured yet.

## Deciding about `mm.farun` and `mm.faadapt`

`mm.farun=1` installs the page of a read fault and its cached neighbours as one run (`install_cached_run`): one page-table walk for each leaf table and, on aarch64, one barrier for the run instead of one for each page. It also covers the pages a fault has just read and the writable neighbours of a store to a tmpfs file or a memfd. A shared mapping of a memfd on memfs (`memfd.memfs=1`) is always mapped as runs. The first store to a cached page of a private mapping makes its copy in that one fault instead of two. With `mm.faalign=1` or a window over 64 pages, and for shared stores to a file on disk, the faulting page is still mapped alone.

`mm.faadapt=1` doubles the window up to 64 pages while faults come in order. A page that had to be read keeps the window; it does not grow there. Executable mappings grow only with `MADV_SEQUENTIAL`.

Neither option has been measured. The plan:

- Rows `mmap_fault_cached`, `mmap_sparse`, `mmap_sparse1m` and `exec_small` on the root, f2fs, xfs and tmpfs, one run for each cell: `PERFAB_L_CMDLINE="mm.farun=1" FSROWS="mmap_cached mmap_sparse mmap_sparse1m exec" scripts/perfab/perfab.sh --no-a --groups fs --reps 5 all`.
- Rows `memfd_map`, `memfd_rfault`, `memfd_fault` and `memfd_shm` of `/bin/memfdbench`: boot the image with the words of the cell, five boots of each cell in turn.
- Rows of `/bin/mmapbench file [rounds]`: `f_*` on a file of the root, `m_*` on a memfd. `read`, `sread`, `sparse`, `store`, `store1` and `map1` are faults, `pread` and `preadnew` cached reads (for `fscore.readpin`); `sparse_rss` is pages for each sparse touch, not a time.
- Cells: `mm.farun=0`, `mm.farun=1`, `mm.faadapt=1`, and both; the memfd rows also with `memfd.memfs=1`.
- Machines: x86_64 under KVM and a Pi 5, where one barrier for a run counts most.
- Turn `mm.farun` on if the fault rows gain and no row loses more than 2%. Turn `mm.faadapt` on only if `mmap_sparse1m` (time and `rss_pages_per_touch`) also stays level.

## Checking the reference counts

`mm.refaudit=1` makes every read of `/proc/lockstat` count the lazily mapped user pages of all address spaces against the reference counters, in two passes, and print `refaudit array A under U owner_missing M over O unstable S flagged F`. `under` (fewer references than mappings) and `owner_missing` (a shared file page without the cache's own reference) must be 0. `over` is informational, and `unstable` counts mismatches that changed between the passes. The kernel test `ktest=pinrace` (suite `pinrace`) runs pin and unpin on two CPUs against readers on two others.
