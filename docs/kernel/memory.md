# Memory management

The `mm` crate owns physical memory (buddy allocator, slab heap, a pool for interrupt context), the virtual memory of each process (an `AddressSpace` with a list of mappings, demand paging, copy-on-write fork, a page cache shared by `read(2)` and `mmap`), and the kernel's own device mappings. All of it is in use on both architectures. There is no swap (a design exists: [design/swap.md](../design/swap.md)), no huge pages for programs and no address-space randomisation.

## Layers

| Layer | Code | Summary |
|---|---|---|
| Physical pages | [mm/src/buddy.rs](../../mm/src/buddy.rs) | Blocks of 4 KiB to 1 GiB (order 0 to 18), per-CPU lists of single pages, every `free()` checked |
| Kernel heap | [mm/src/slab.rs](../../mm/src/slab.rs), [mm/src/vheap.rs](../../mm/src/vheap.rs) | Size classes 16 B to 4 KiB; larger requests are buddy blocks, or scattered pages mapped side by side |
| Heap for interrupts | [mm/src/atomic_pool.rs](../../mm/src/atomic_pool.rs) | 256 KiB set aside at boot; never blocks |
| Address spaces | [mm/src/vmm.rs](../../mm/src/vmm.rs), [mm/src/vmaindex.rs](../../mm/src/vmaindex.rs), [mm/src/pagevec.rs](../../mm/src/pagevec.rs) | Page-table root, table of mappings with a sorted index, per-mapping table of frames |
| Fork | [mm/src/cow.rs](../../mm/src/cow.rs) | `clone_as` shares private pages copy-on-write |
| Sharing | [mm/src/pageref.rs](../../mm/src/pageref.rs), [mm/src/pagecache.rs](../../mm/src/pagecache.rs), [mm/src/shmem.rs](../../mm/src/shmem.rs) | Reference count per frame; one cached frame per (file, page); objects behind shared anonymous memory |
| Limits | [mm/src/memcg.rs](../../mm/src/memcg.rs), [sched/src/oom.rs](../../sched/src/oom.rs), [kernel/src/mlock.rs](../../kernel/src/mlock.rs) | Memory limit per cgroup, OOM killer, locked memory |
| Kernel mappings | [mm/src/kva.rs](../../mm/src/kva.rs), [mm/src/paging.rs](../../mm/src/paging.rs) | `ioremap`/`vmap` in a 256 GiB window, cache type per mapping |
| Page tables | [arch/x86_64/src/paging.rs](../../arch/x86_64/src/paging.rs), [arch/aarch64/src/paging.rs](../../arch/aarch64/src/paging.rs) | 4 levels, 4 KiB leaves, TLB invalidation |
| User copies | [sched/src/uaccess.rs](../../sched/src/uaccess.rs) | The only way from kernel code into user memory |

`mm::init_with_map` ([mm/src/lib.rs](../../mm/src/lib.rs)) runs once from `kernel_main`, before the architecture is set up ([boot.md](boot.md)). All RAM is reached through the higher-half direct map (HHDM, `mm::phys_to_virt`).

## Boot options and `/proc` files

| Option | Default | Effect |
|---|---|---|
| `pcache=0` | on | `read(2)` is not cached; file pages are cached only while mapped |
| `pcache.max_mb=N` | half of RAM | Cap of the page cache |
| `mm.pcp=0` | on | No per-CPU lists of single pages |
| `mm.mag=0` | on | No per-CPU slab magazines |
| `mm.prefarr=0` | on | Reference counts in a tree instead of one counter per frame |
| `mm.refaudit=1` | off | `/proc/lockstat` recounts page-table references against the counters |
| `mm.forkskip=0` | on | Fork shares clean file pages too instead of leaving them to the child's faults |
| `mm.fawin=N` | 16 | Fault-around window of file mappings, in pages; it doubles up to 64 while a mapping that is not executable is read in order |
| `mm.faalign=1` | off | Align that window |
| `mm.tmplazy=1` | off | Every private mapping of a tmpfs file is copy-on-write and demand-paged (otherwise only those above 256 MiB) |
| `mm.copytrack=0` | on | Writes to a private copy of a tmpfs file are not noted ([below](#shared-tmpfs-and-memfd-mappings-vmos)) |
| `memfd.memfs=1` | off | Memfds are files of memfs and use the page cache ([servers/vfs.md](../servers/vfs.md)) |
| `mm.shmmax_mb=N` | 0, no limit | Limit for shared anonymous memory, System V segments, memfds and built-in tmpfs together |
| `mm.kshrink=1` | off | File systems give back names and metadata when memory stays short |
| `memcg=1` | off | `memory.max` of cgroups is enforced |
| `kalloc.kill=1` | off | A failed allocation without an error path ends the process, not the machine |
| `mm.failinj=1`, `kmem.failinj=1` | off | Failure injection for tests: `/proc/sys/vm/failnth`, `/proc/sys/vm/kfail` |
| `mm.reserve=a-b[,…]` | none | Physical ranges kept out of the allocator |
| `mm.hhdmfill=0`, `mm.nomap=0` | on | See [HHDM contract](#hhdm-contract) |
| `pan=strict\|audit\|off` | `strict` | See [SMEP/SMAP and PAN](#smepsmap-and-pan-are-on-uaccess-is-the-only-way-in) |

| File | Content |
|---|---|
| `/proc/meminfo` | Linux fields; `Cached`, `Dirty`, `Shmem` and `MemAvailable` are real, `Mlocked` and the swap fields are not counted |
| `/proc/kmemstat` | Kernel allocator counters: `scattered_heap_*`, `tlb_lost_pages`, `oom_*`, `kfail_locked` |
| `/proc/pcache` | Page cache: `cached_pages`, `cap_pages`, `dirty_pages`, `memory_file_pages`, `hits`, `misses`, `readahead`, `fills`, `mkclean_ptes`, … |
| `/proc/leandros_shrink`, `/proc/vmstat` | Shrinker counters; a minimal `vmstat` |
| `/proc/leandros_asfree` | The last 256 address-space teardowns, and root-only switches that tests use to hold one up |
| `/proc/<pid>/status`, `smaps`, `smaps_rollup` | `VmRSS` split, `VmPTE` (page tables only), `VmLck`, `Locked`, `Pss` |

Ctrl-T on the console prints a census of the buddy allocator by allocating source line.

## Physical memory

### Buddy allocator

- **Orders 0 to 18** (`MAX_ORDER` = 19): blocks of 4 KiB to 1 GiB, naturally aligned.
- **Built from the boot memory map**, without the first megabyte (page 0 is the null of the free lists; the AP trampoline and firmware tables live there) and without the reserved ranges (`reserve_range`: kernel image, initrd, Pi framebuffer, `mm.reserve=`). `PHYS_END` is the top of managed RAM.
- **Free lists are linked through the free blocks themselves.** A bitmap with one bit per page marks the head of each free block, so `free()` finds its buddy with one bit test. The bitmap is sized from the real RAM and carved from the first region that fits.
- **Every free is checked, in release builds too**: bounds, alignment, reserved ranges, double free. A bad free is refused, leaked and reported (`[BUDDY] BAD FREE refused: … from file:line`); a corrupt list link stops the kernel at the corrupt node (`[BUDDY] CORRUPT LINK`). *Why:* a double free once corrupted the lists and faulted much later in unrelated code.
- **Per-CPU lists**: each CPU keeps up to 64 free single pages and moves 32 at a time, so the global lock is taken once per 32 pages. A failed allocation drains all lists first. A bitmap marks parked frames, so their double free is refused as well.
- **Accounting per source line**: `alloc` is `#[track_caller]` and charges live and peak pages to its caller (`site_census`).
- **`alloc_below(order, limit)`** serves devices that address only part of RAM.

### Kernel heap

The global allocator is `mm::slab::SlabAllocator`: nine classes from 16 B to 4 KiB, with per-CPU magazines. A page whose last object is freed goes back to the buddy allocator once its class holds 4 empty pages (`EMPTY_RESERVE`).

A request above 4 KiB is one buddy block. When memory is too fragmented for that, it gets single pages mapped side by side ([mm/src/vheap.rs](../../mm/src/vheap.rs): a 2 GiB window, at most a quarter of RAM, a guard page after each block). Such memory is contiguous for the CPU only, so **DMA buffers come from `buddy` or `atomic_pool`, never from the heap**; `virt_to_phys_range` refuses a range that crosses to a page that is not adjacent. Hard-interrupt context and a panicking kernel get no such block. Tests: suites `vheap`, `oomkscatter`, `oomkfrag`.

In hard-interrupt context the allocator uses the [atomic pool](../../mm/src/atomic_pool.rs) first: 256 KiB in classes of 32 B to 4 KiB, whose lock is only taken with interrupts masked. It never grows; an empty class logs once.

**What happens when the heap finds no memory:**

- A small request (up to 32 KiB) from a context that may sleep waits for reclaim and the OOM killer and tries again. One under a spin lock, or a larger one, answers null at once.
- Paths whose size a program chooses use `try_reserve` and answer `ENOMEM` or `ENOBUFS`, drop the packet, or use a smaller buffer. `scripts/alloclint.py` counts the variable-size sites without an error path per crate and refuses new ones.
- Code that must not fail halfway (an XFS transaction) reserves a pool first (`mm::slab::nofail`). Trees that grow under a spin lock take nodes from a stock filled before (`fscore::stock`); the frame table of a mapping grows through `mm::spare` (the fault handler gets the block without the lock and the access is tried again).
- `kalloc.kill=1` ends the current process instead of the machine when an allocation without an error path fails and the task holds no lock (`oom_kalloc_kills`). It leaks what the system call held; it is for finding such sites (suite `oomkfailkill`).
- With `kmem.failinj=1`, `/proc/sys/vm/kfail` makes chosen allocations fail. A failure asked for under a lock is logged (`[kfail] under a lock`, `kfail_locked`) and not carried out, unless `locked 1` is written: then every allocation of the writer under a spin lock is refused (suite `oomklocked`).

### The reserve and the OOM killer

| Free memory | Who may still allocate |
|---|---|
| above RAM/8 | everyone; below it the page cache gives pages back (up to RAM/6) |
| below the reserve: RAM/32, 8 to 256 MiB (`buddy::reserve_pages`) | The kernel only. User pages, page tables for programs, and fills of the page cache, tmpfs, memfds and shared memory stop here |
| below a quarter of the reserve (`buddy::kernel_low`) | Only what cannot wait: interrupts, code under a spin lock, kernel threads, nofail scopes. A kernel request that may sleep reclaims and waits, and gets a page here only after 10 s (`oom_kslow_dips`) |

A user allocation that meets the reserve ends in the OOM policy ([sched/src/oom.rs](../../sched/src/oom.rs)): `fork` and `clone` answer `ENOMEM`, a tmpfs write waits, other fills answer `ENOMEM`, and a page fault calls the killer.

- **Before a victim is chosen** the pages behind a late TLB flush are collected, and dirty file data is written back so that it can be reclaimed: XFS and FUSE mounts write everything, f2fs the pages no mapping holds. The wait ends when a round finds nothing to write, 2 s after the last progress, and after 30 s in any case (4 s when a kernel allocation or the holder of a sleeping lock waits).
- **The victim** is the process with the largest footprint: resident pages, kernel stacks, the tables of its mappings and its page tables, plus `oom_score_adj` scaled to RAM. Never pid 1, a kernel thread or `oom_score_adj` −1000. It gets `SIGKILL` and a line in Linux's words (`Out of memory: Killed process N (name) …`). No second victim is chosen while the first is still releasing memory.
- **A process being killed** may take user pages down to the last quarter of the reserve and kernel memory to the end, so it reaches its exit instead of a second program being stopped (`oom_dying_took`).
- init has a guard of its own that ends the largest program when free memory falls under RAM/10 ([userland/init/src/memguard.rs](../../userland/init/src/memguard.rs)).

Tests: `runtests --suite oomtest` (1 GiB guest; `oomtest16` in 16 GiB), `oomfloor`, `oomtables`, `oomkheap`, `oomkslow`, `oomknofail`, `oomkfail`, `oomfail`.

<a id="page-references-fault-around-and-limits-december-2026"></a>
### Limits per cgroup and for the machine

**`memcg=1`** ([mm/src/memcg.rs](../../mm/src/memcg.rs)). A table with two bytes per frame names the cgroup each page is charged to, from allocation to release. A process that moves leaves its charges behind; `rmdir` hands what is left to the parent.

- Charged: anonymous memory, shared memory (tmpfs, memfd, shared anonymous, System V), page cache, page tables, socket buffers (a listener's count for the cgroup that called `listen`), kernel stacks and pipe buffers. Other kernel memory is not charged.
- `memory.stat` has `anon`, `file`, `shmem`, `pagetables`, `kernel_stack`, `sock` and `kernel`; `memory.current`, `memory.peak` and `memory.events` read the counters. `memory.high`, `memory.low` and `memory.min` are stored only.
- At `memory.max` of the cgroup or an ancestor, clean cache pages of that subtree go first and dirty ones are written back. Only then the OOM killer chooses among the processes below that node (`memory.oom.group` ends them together). A dying task may pass the limit.
- `fork`, `pipe` and the first use of a socket wait for room as a page fault does. A listener's next socket is made only within the limit; SYNs are dropped while there is no room.
- There are 1023 cgroup numbers. A removed cgroup keeps its number while a pipe or socket made in it is open; such cgroups are `nr_dying_descendants` and, unlike on Linux, count for `cgroup.max.descendants`.

Test: `runtests --suite memcg`.

**For the whole machine**, off by default: `mm.shmmax_mb` for shared memory without a `size=` of its own, `net.maxmem_mb` for socket buffers (`sockmem:` in `/proc/net/nic`). Test: `runtests --suite memlimits`.

### Shrinkers and `drop_caches`

`mm::shrink` ([mm/src/shrink.rs](../../mm/src/shrink.rs)) is a fixed table of callbacks that give memory back: `register`, `unregister`, `shrink_all(level, reason, want)`. A full table refuses a new shrinker and tells the caller.

| Level | What goes |
|---|---|
| 0 | Cached names and inodes |
| 1 | Page cache, and the f2fs block cache (what it holds is page cache on Linux) |
| 2 | File-system metadata |
| 3 | Block layer |

Writing to `/proc/sys/vm/drop_caches` is `shrink_all`, done before the write returns, so a read afterwards is cold. With `mm.kshrink=1` the thread `kshrink` also runs levels 0 and 2 when free memory stays under the low mark although the page cache gave what it could, at most every ten seconds. The file-system side is in [servers/fscore.md](../servers/fscore.md). Test: `runtests --suite droptest`.

## Address spaces

An `AddressSpace` is a page-table root, a table of mappings (VMAs) with a sorted index (the VMA of an address, the VMAs of a range and the first free gap in O(log n)), the heap break, and `busy`: the flag that gives exclusive access for every change (fault, `mmap`, `munmap`, `mprotect`, `brk`, fork). `busy` is held **instead of** the run-queue lock. The threads of a process share one `Arc<AddressSpace>`; the running task's pointer is published per CPU (`CURRENT_AS`), so its own faults take only `busy` ([scheduler.md](scheduler.md)).

Equal neighbouring private anonymous VMAs are joined after `mmap` and `mprotect`, except the last 8 ranges whose protection goes back and forth. `vm.max_map_count` is 65530. Growing the table can fail with `ENOMEM` and leaves no partial state.

| Kind of mapping | Backing |
|---|---|
| Anonymous, demand-paged (`map_lazy`) | One zeroed 4 KiB frame per fault, recorded in the VMA's `PageVec`. Heap, stacks, anonymous `mmap` |
| Anonymous, eager (`map`) | One contiguous zeroed block. ELF loader's eager path and a few kernel callers |
| Shared anonymous | Pages come from the VMA's object ([shared anonymous memory](#shared-anonymous-memory)) |
| Private file (`map_private_file`) | Faults read the file or take the page cache's frame, copy-on-write |
| Shared file | The page cache's frames ([page cache](#the-unified-page-cache)) |
| tmpfs file, memfd | The file's own frames ([VMOs](#shared-tmpfs-and-memfd-mappings-vmos)) |
| Device (`map_device`) | An MMIO range; aliased across fork, never copied or freed, never split |

Anonymous and private-file mappings can be 64 GiB each. Mappings that are populated at `mmap` time (device ranges, eager copies) are limited to 256 MiB. The kernel memory of a mapping (frame table, bitmap of written pages, page tables) counts for its process in the OOM score.

### User address-space layout

| Region | Address |
|---|---|
| Program image and `brk` heap | from `0x20_0000` (`MAIN_DYN_BASE`), heap grows up |
| Dynamic loader | `0x3000_0000` (`INTERP_BASE`) |
| `mmap` without a usable hint | lowest free range in `0x4000_0000..0x7f00_0000_0000`, first fit (`find_free_range`) |
| AArch64 signal-return page | `0x7fff_ff00_0000` |
| Main stack | 8 MiB below `0x7fff_ffff_f000` |
| End of user space (`USER_VA_END`) | `0x7fff_ffff_f000` on x86-64 (the last page stays free, as on Linux), `0x8000_0000_0000` on AArch64 |

The main stack is one demand-paged 8 MiB mapping. `execve` populates the pages with the arguments and 4 pages below the stack pointer. Nothing is mapped below it, so running off its end is `SIGSEGV`. The ELF side is in [processes.md](processes.md).

### Demand paging and the fault path

Both architectures call `sched::handle_page_fault(addr, is_write)`, for faults from user mode and for kernel faults on user addresses (a system call that touches a page not yet present).

1. Take the address space (`lock_leader_address_space`).
2. `AddressSpace::plan_user_page_fault` decides: zero-fill, copy-on-write, a page-cache hit, a page of an object, a file read, or no access.
3. A file read is done with the address space **unlocked**: the file is pinned, the window is read, the lock is taken again and `install_file_fault` checks that the mapping is still the same before it installs. *Why:* a file read under `busy` stalled every sibling thread's faults for as long as the disk took.
4. The result is handled, `SIGSEGV`, `SIGBUS` (past the end of the file, or a read error), or out of memory (the fault waits or calls the OOM killer, and the access is repeated).

**Fault-around.**

- File mappings: a window of 16 pages (`mm.fawin`); cached neighbours are mapped without a read. Each VMA keeps its own state: `MADV_RANDOM` turns the window off, `MADV_SEQUENTIAL` widens it, `MADV_NORMAL` resets it.
- Anonymous memory: a first touch whose previous page is resident takes one aligned block of up to 64 pages (`ANON_AROUND`), zeroed and mapped in the same fault. Sparse touches get one page. `minflt` counts pages, not exceptions.
- tmpfs files and memfds: 32 pages (`VMO_FAULT_AROUND`).

**When a fault kills the task** the kernel log gets two lines (`sched::log_user_fault_kill`), at most 64 per boot: `[FAULTVMA] pid=.. tid=.. comm=.. addr=.. pc=.. vma=<start>-<end> <rwx><s|p> <anon|file(cap,off)>` and `[FAULTVMA] prev=.. next=..`. Test: `sigtest faultvma`.

### Copy-on-write fork

`cow::clone_as` builds the child's address space and copies no page:

- **Private pages** become read-only in parent and child and get a reference; a write fault copies that one page.
- **Clean pages of a private file mapping** that still are the cache's frames are left out; the child faults them in from the cache. This is decided once per mapping. `mm.forkskip=0` shares them like any page.
- Consecutive pages with the same rights are written as a run of up to 32 (`cow::SharedRun`): one walk per page table on each side, before `COW_LOCK` is let go.
- **Shared mappings** keep their rights; a shared anonymous VMA hands its object to the child.
- **Device mappings** are aliased.
- **Pinned pages** (DMA, a KVM guest: `pin_user_page`) are copied for the child at fork, as Linux does. A pin is counted apart from sharers, so a pinned page with one owner is written in place.
- **`MADV_DONTFORK`**: the child gets nothing for the range. **`MADV_WIPEONFORK`**: the child gets the mapping without its pages. Locks of `mlock` are not handed down.

A write fault replaces the entry in this order: unmap, flush, map the new frame, drop the reference of the shared one. `COW_LOCK` serialises all compound reference changes, because parent and child hold different `busy` flags. A fork from a process with threads first stops its siblings, so none can write through a stale TLB entry into a frame the child shares ([processes.md](processes.md)). Kernel stores go through the direct map and would pass a read-only entry, so `write_user_buf` unshares a page before every store.

`fork` fails with `ENOMEM` when memory is short; it does not panic. A fork whose copy is disturbed begins it anew (suite `forkrestart`).

*Why lazy:* an eager copy of all writable memory was tried and cost 90 ms for a compositor's fork against 13 ms. The lost writes it was meant to cure had two other causes, both closed above.

Tests: `forktest` (`cow_isolation`, `cow_kernel_write`, `cow_runs`, `cow_threads_fork`, `cow_socket_fork`, `cow_fork_cost`, `madv_dontfork`, `madv_wipeonfork`).

### `madvise`, `mprotect`, `mremap`

| Call | Behaviour that differs from what one might expect |
|---|---|
| `MADV_DONTNEED` | Private anonymous memory reads as zeros afterwards. Shared anonymous memory keeps its data (the next touch maps the same frame). tmpfs, memfd and page-cache mappings are left alone. Refused for locked memory; `MADV_DONTNEED_LOCKED` exists |
| `MADV_FREE` | Drops the pages at once, like `MADV_DONTNEED`; private anonymous memory only. Linux frees lazily. Suite `allocbench` measures what that costs an allocator and a program with jemalloc; `userland/allocbench/gobench.go` does so for Go |
| `MADV_REMOVE` | Punches a hole into shared anonymous memory, a System V segment, a tmpfs file or a memfd, in every process. A file of a mounted volume answers `EOPNOTSUPP`; use `fallocate` |
| `MADV_POPULATE_READ`/`WRITE` | Fault the range in by the ordinary path |
| `MADV_GUARD_INSTALL`/`REMOVE` | Private anonymous memory. A guard is a VMA without rights (`MAP_GUARD`), not a mark in the page table: it costs a VMA, shows in `/proc/<pid>/maps`, and `mremap` of a range that contains one is `EFAULT` |
| `mprotect` | Over a hole: changes the part before the hole and answers `ENOMEM`. Private pages that become writable count for `RLIMIT_DATA` |
| `mremap` | Never copies: growth extends the VMA, a move carries the page-table entries, for every kind of mapping. `MREMAP_FIXED` and `MREMAP_DONTUNMAP` (private anonymous, equal sizes) work. The old range must lie in one VMA (`EFAULT`); `old_size == 0` is `EINVAL` |
| `mincore` | `ENOMEM` means "not mapped" |

### Locked memory

`mlock`, `mlock2`, `munlock`, `mlockall` and `munlockall` ([kernel/src/mlock.rs](../../kernel/src/mlock.rs)) set a flag on the mapping, which is split and joined with it, and a count per address space.

- `mlock` and `mlockall` bring the pages in; `MLOCK_ONFAULT` and `MCL_ONFAULT` only mark. `MCL_FUTURE` and `MAP_LOCKED` cover new mappings, `brk`, `shmat` and growth by `mremap`.
- `RLIMIT_MEMLOCK` holds unless the caller has `CAP_IPC_LOCK` (`EPERM`, `ENOMEM` or `EAGAIN` as on Linux). It is checked in the same hold that adds to the count, so `VmLck` never passes it.
- `fork` does not hand locks down; `execve` drops them.
- `madvise` `DONTNEED`, `FREE`, `COLD`, `PAGEOUT` and `msync(MS_INVALIDATE)` refuse locked memory.
- `VmLck` in `/proc/<pid>/status` and `Locked` in `smaps` are real.

Not as on Linux: a call that takes several holds and meets the limit late keeps what it locked before. `mlockall` counts the main stack from its lowest used page up (at least 33 pages); later growth of the stack is neither counted nor locked until the next `mlockall`. `Mlocked` in `/proc/meminfo` is not counted. There is no swap, so today a lock only brings pages in and holds them against `MADV_DONTNEED`.

Test: `syscalltest --mlock`.

### Long walks are done in bounded holds

Work on a range is split into holds of `busy` of about `WALK_BUDGET` (2048) pages, with interrupts let in between: `madvise`, `mprotect`, `mincore`, `munmap`, `brk`, `mremap`, `fork` and the teardown at exit. What a sibling thread sees between two holds is what it could have seen just before or just after the call. Still in one hold: a device range, an eager block (at most 256 MiB), and one split of a large VMA at an address that is not a multiple of 2 MiB from its start. Tests: `memtest range_calls`, `range_moves`.

### `MAP_FIXED` and `MREMAP_FIXED` leave no hole

A fixed mapping over a large range is replaced in several holds. Each hold that removes VMAs leaves a `PROT_NONE` placeholder (`unmap_chunked_reserve`), which the final map replaces atomically. *Why:* without it a sibling thread's `mmap` could be placed in the gap and then silently replaced. A failed map leaves the range unmapped, as on Linux. Test: `/bin/mmapfixrace`.

<a id="teardown-is-the-owners-decision-not-the-last-arcs"></a>
### Teardown

An exiting or exec-ing process closes its address space itself: `closed` is set under `busy`, then `release_contents()` frees the mappings, pages and the whole page-table tree. This happens **before** the task becomes a zombie, so memory is back when `wait4` returns. *Why not the last `Arc`:* a stray reference (a `/proc` reader) used to postpone the free, and `sysinfo` right after `wait4` showed a leak that was none.

- Readers of another process (`/proc/<pid>/smaps`, `status`, `cmdline`) keep only a `Weak` reference while they wait, spin on `busy` for 50 µs, then sleep 1 ms at a time, and give up after 2 s or on `SIGKILL`.
- Processes in different thread groups that share one space (`vfork`): the last user frees it, so `wait4` of the other promises nothing.
- On AArch64 a CPU that leaves a task loads an all-zero user root, so no CPU keeps a freed root ([arch-aarch64.md](arch-aarch64.md)).

Test: `memtest wait_releases_memory_exactly`; `killmt` for deaths with many threads.

## Shared memory

### The unified page cache

[mm/src/pagecache.rs](../../mm/src/pagecache.rs) caches the data of regular files by **(file key, page index)**. The file system chooses the key ((mount, inode) for f2fs): rename does not change it and hard links share it. One frame serves `read(2)` and every mapping of the page, and it stays after close and after the last unmap. Executable images are found by inode, so one binary run by fifty processes has one set of text pages.

- **Reads.** A hit copies from pinned frames without the file-system lock. A miss puts `FILLING` placeholders in, reads the run with no lock held and publishes it; others who miss the same page wait for that fill. Sequential misses double a read-ahead window up to 2 MiB; a random miss reads what was asked.
- **Writes go through the cache.** Every change runs under the file-system lock and is applied to the cached pages in place, so a shared mapping sees it. *Why not drop the page on write:* there is no reverse map, so a mapped frame cannot be taken from its processes, and the file would split into the mapping's old copy and the new one.
- **Truncate** frees the pages past the end, zeroes the new tail, and removes those pages from every address space that maps them, private copies included; the next touch is `SIGBUS`. Not covered: `open(O_TRUNC)`.
- **Writable shared mappings** need a descriptor open `O_RDWR` (else `EACCES`). The frame is mapped read-only until the first store, which marks it dirty. Stores are visible to `read(2)` at once.
- **Write-back** by `msync`, `fsync`, `sync`, shutdown and a background task. Before it copies a dirty page that is mapped, it write-protects the page in every address space (`sched::wrprotect_cache_all`) and counts it clean only if no store came meanwhile. Every walk over all address spaces goes through `aswalk::for_each`, which also covers a child that a fork has not enqueued yet.
- **Eviction** is a clock over clean, unmapped, unpinned pages. It runs before a fill (cap: half of RAM or `pcache.max_mb`; free memory below RAM/8), from a background task every 100 ms, and when the buddy allocator fails (`emergency_reclaim`: try-locks only, no allocation). Dirty pages are never evicted.
- **Block devices are not cached.** A private or read-only mapping of `/dev/vda` is a copy made by `mmap`. A writable shared one is `ENODEV`, and `mprotect(PROT_WRITE)` on a read-only shared one `EACCES` (Linux allows both). Use `pwrite`.
- **AArch64**: a page is cleaned for instruction fetch before it becomes executable, and a write to a file whose pages are mapped executable (also by a later `mprotect`) reaches instruction fetch.

Lock order: `CACHE` → `pageref` → buddy/slab. `CACHE` is one global lock, never held across I/O.

Tests: `pcachetest` (coherency, `fork_writeback`, `fork_truncate`, `mprotect_wb`), `memtest execsync`.

### Shared tmpfs and memfd mappings (VMOs)

A tmpfs file or memfd keeps its bytes in a per-inode frame store (`TmpVmo`, [servers/vfs.md](../servers/vfs.md)). A shared mapping maps those very frames, and `read`/`write` work on them through the direct map, so both always agree. This is what Wayland `wl_shm` pools use.

- **`mmap` touches no page.** It creates the VMA (`map_shared_vmo_lazy`); pages arrive by faults, 32 at a time, with the address space unlocked. The VMA counts itself on the object, so a memfd that is closed after `mmap` lives until its last mapping goes.
- **Past the end of the file** an access is `SIGBUS`, allocates nothing, and works once the file has grown.
- **Without memory** a fault calls the OOM killer; it does not raise `SIGBUS`.
- **Private mappings** are a copy made at `mmap` up to 256 MiB. Larger ones, and all with `mm.tmplazy=1`, are copy-on-write aliases of the file's frames: later writes to the file show in pages the mapping has not stored to.
- **Written pages of a private copy** count as anonymous in `smaps` and `RssAnon`, the others as file pages, as on Linux. The copy is therefore mapped read-only; the first write to a page faults, `VmaRegion::promote` makes it writable in place and sets its bit in `written`, which fork, split, `mremap` and `mprotect` keep. `mm.copytrack=0` saves that fault and shows no page as anonymous. The dirty bit of the page tables does not serve: not every aarch64 CPU sets it, and a remap loses it.
- **Seals** (`F_ADD_SEALS`, `F_GET_SEALS`) live in the object. `F_SEAL_WRITE` waits for writable mappings to go.
- Dmabufs and borrowed objects are mapped eagerly.
- Lock order: pin frames under the VFS locks first, then take `busy`. Never the VFS lock inside `busy`.

With `memfd.memfs=1` a memfd is a file of memfs instead and its pages are page-cache pages (`memory_file_pages`: they count as used memory, not toward the cap and not as `Dirty`). Suite `memfdmemfs`.

Tests: `shmtest memfd_lazy`, `scmtest`, `memfdtest`.

### Shared anonymous memory

`mmap(MAP_SHARED | MAP_ANONYMOUS)` and a shared mapping of `/dev/zero` name an [`mm::shmem::ShmObj`](../../mm/src/shmem.rs): a sparse map from page offset to frame. The VMA holds an `Arc` to it; fork and every split clone the `Arc`. An absent page comes from `ShmObj::get_or_alloc`, so all mappings of a page share one frame, also one first touched after the fork. The object holds one reference per frame and each mapping one more. It frees its frames when the last VMA that names it goes, and until then keeps every page it ever had, as Linux does. Lock order: `busy`, the object's lock, `pageref`.

Accounting: the pages are `RssShmem`. In `smaps` the object's own reference is not a mapper, so `Pss` divides by the number of processes that map the page. `Shmem:` in `/proc/meminfo` counts the frames of live objects, tmpfs and memfds.

Test: `shmtest`.

## Kernel mappings

- **HHDM**: all RAM, mapped by the boot loader in 1 GiB and 2 MiB blocks. The kernel never splits those entries, so the HHDM cannot give a range another cache type.
- **`map_kernel_device`**: the early device mappings (LAPIC, UART, GIC, ECAM, framebuffer) at `phys + HHDM offset`.
- **KVA window** ([mm/src/kva.rs](../../mm/src/kva.rs)): 256 GiB at `0xffff_f000_0000_0000`, 4 KiB entries. `ioremap(phys, len, Uncached|WriteCombining|WriteBack)` and `vmap(pages, mode)`, with a guard page after each mapping. A freed range is used again once every CPU has confirmed its flush. On x86-64 every user root copies the kernel half when it is made, so the window's top-level entry is created before the first process.
- **Cache types.** `NOCACHE`/`MMIO` is strongly ordered device memory. `WRITECOMBINE` is uncached *normal* memory. They are kept apart on purpose: device memory faults on an unaligned access, so a buffer that a program copies through must be normal memory, while a device's registers must never be readable by speculation. See [arch-aarch64.md](arch-aarch64.md) and [arch-x86_64.md](arch-x86_64.md).
- **`/dev/mem`** (char 1:1) follows Linux `STRICT_DEVMEM`. The offset is the physical address; `CAP_SYS_RAWIO` in the initial namespace is checked at open. Any range that touches RAM is `EPERM` for `read`, `write` and `mmap` (`mm::buddy::is_devmem_ram`). Device ranges are mapped uncached. There is no `/dev/kmem`. Test: `runtests --suite devmem`.

### HHDM contract

- Limine (base revision 6 requested) maps every entry of the memory map except reserved and bad memory. `early_hhdm_fill` checks this and fills gaps on x86-64 (`mm.hhdmfill=0` turns it off); AArch64 has the same in `boot/src/hhdm_a64.rs`.
- AArch64 takes the device tree's `no-map` ranges out of the HHDM (`mm.nomap=0` turns it off).
- A kernel started by kexec on x86-64 gets the ACPI tables as plain reserved memory, which is not mapped. `direct_hhdm::map_acpi` walks from the RSDP and maps just those pages (`direct.acpimap=0` turns it off). Test: `runtests --suite kexecacpi`.

## TLB invalidation

Every unmap, loss of rights and copy-on-write flushes only its range of only its address space.

- **x86-64**: each CPU publishes the root it has loaded. The flush interrupt (vector 0xFD) goes only to CPUs that have this root; a process with one thread gets a local `invlpg`. Every CPU that spins with interrupts masked serves pending flushes itself.
- **AArch64**: broadcast `tlbi vaae1is` per page, the whole space above 16 pages; no interrupt. Complete on return.

**Memory is given back only after every CPU has confirmed the flush** (x86-64). `munmap` and its relatives start the flush, hand frames and page tables to `free_after_flush`, and wait outside `busy`. A wait that times out never frees: the entry stays on a list that the next `munmap`, `madvise(MADV_DONTNEED)`, fixed `mmap` or `mremap` drains, and that anyone short of memory collects before an allocation is refused. `mprotect`, copy-on-write and `mremap` moves still wait under the lock; what they give up is kept for good if a CPU never answers (`tlb_lost_pages`). The KVA window and kernel stacks follow the same rule. *Why:* a timed-out wait that freed anyway left a remote CPU with a stale entry to a frame in new use.

## How the kernel touches user memory

1. **`sched::uaccess`** ([sched/src/uaccess.rs](../../sched/src/uaccess.rs)): `copy_from_user`, `copy_to_user`, `read_user`, `write_user`. A fault on a page that can be brought in is served like a user fault. One that cannot lands on a fixup address, and the copy returns the bytes not copied; the caller answers `EFAULT`. Only legal **with no spin lock held**; `prefault()` makes a buffer resident before a lock is taken, and `copy_raw_nofault` is the copy for under a lock (it comes up short instead of faulting).
2. **`AddressSpace::read_user_buf` / `write_user_buf`**: walk the page tables and copy through the direct map. They never fault (an absent page returns `false`). For another task's memory.
3. **Copies to a named task** (`sched::copy_to_task`, `copy_from_task`, `zero_task`; evdev, DRM): the caller's own process uses (1); another process goes through (2) under its `busy`, present pages only, with the VMA's rights honoured.

**The result of a copy is never dropped.** A store that fails is `EFAULT` for the call (`poll` revents, `gettimeofday`, `getcpu`, `sendfile`'s offset, `rt_sigtimedwait`, direct reads of f2fs, DRM ioctls and others), or it is repeated after the page was brought in (the thread-id words of `clone` and thread exit, see [threads-and-futex.md](threads-and-futex.md)). Test: `syscalltest uaccess_readonly`, `uptrtest` (26 system calls on anonymous, file, copy-on-write and stack pages, plus `EFAULT` cases).

The rule about locks is in [invariants.md](invariants.md#never-touch-user-memory-under-an-irq-off-spinlock).

<a id="smap-is-a-discipline-here-not-a-hardware-feature"></a>
### SMEP/SMAP and PAN are on; `uaccess` is the only way in

The hardware refuses a kernel access to user memory outside a `uaccess` copy or a `UserAccess` window.

- **AArch64**: `PSTATE.PAN`, set at every exception entry (`SCTLR_EL1.SPAN = 0`). User pages are never executable for the kernel (PXN).
- **x86-64**: `CR4.SMEP` and `CR4.SMAP` on every CPU that has them; the copies run between `stac` and `clac`. A context switch saves the `AC` flag, so a window survives a block and never leaks to another task. `CR0.WP` is set, so kernel stores honour read-only entries.
- **`pan=strict|audit|off`**. `strict` (default): a raw access kills the task on AArch64 and stops the kernel on x86-64 (`SMAP violation at <rip> addr <cr2>`, `SMEP violation`). `audit` logs the first 64 and lets them pass. `off` is for bisecting.
- Copies to **another** task's memory go through the direct map, which is kernel memory and not checked.

A driver handles an ioctl argument like this: copy in, work on the kernel buffer with no lock held, copy out. Tests: `privtest` (`kernel_smap_traps_raw_access`, `kernel_uaccess_under_smap_ok`, `kernel_smep_refuses_user_code`).

<a id="wx-is-enforced-at-both-entry-points"></a>
## W^X: no memory is writable and executable at once

There is no exception for a program, no boot option and no `personality` that turns this off. *Why:* a bug that writes to memory cannot place code that runs. Linux allows such memory, so a few programs need a setting.

| Request | Answer |
|---|---|
| `mmap` with `PROT_WRITE\|PROT_EXEC`, any kind of mapping | `EINVAL` |
| `mprotect` to `PROT_WRITE\|PROT_EXEC` | `EINVAL`; the protection stays as it was |
| `shmat` with `SHM_EXEC` and without `SHM_RDONLY` | `EINVAL` |
| `PT_LOAD` segment with `PF_W` and `PF_X`, in a program or its loader | No error: it is mapped without write, so a store into it is `SIGSEGV` |

An error found first (`EACCES` on a `noexec` mount, `ENOMEM`) is given instead. A shared library with such a segment, or with text relocations (`DT_TEXTREL`), does not load.

The rule is per mapping. A program that makes code at run time writes first and then calls `mprotect` to read and execute, or maps one memfd twice, once writable and once executable. Tests: `wx_*` in `memtest`, `wx_segment_*` in `exectest`.

**Programs that need a setting.** "Run" means run on LeandrOS; the others are taken from the program's source and were not run here.

| Program | Setting |
|---|---|
| QEMU with TCG | `-accel tcg,split-wx=on`; without it QEMU stops at the start. Run ([farmvm.md](../development/farmvm.md)) |
| Firefox | `javascript.options.content_process_write_protect_code` = `true`, set in the shipped [policy](../../ports/firefox/leandros-policy.js). Run |
| Node.js, V8 | `--jitless`. Much slower; no WebAssembly |
| WebKitGTK, JavaScriptCore | `JSC_useJIT=0` in the environment. Slower |
| PHP, regular expressions | `pcre.jit=0` |
| PHP, thread-safe build with the opcache JIT | `opcache.jit_buffer_size=0`. A build without thread safety needs nothing |
| .NET, LuaJIT, Erlang/OTP 26 or later | Leave the defaults (`EnableWriteXorExecute` 1; `LUAJIT_SECURITY_MCODE` not 0; no `+JMsingle true`, no `+JPperf true`) |
| OpenJDK (HotSpot) | No setting known: its code cache asks for all three rights. Expect it not to start |
| Python `ctypes` callbacks | No setting known: `MemoryError`. Run |
| Libraries with text relocations or a writable and executable segment | Build them again without |

## `ENOMEM` must name its cause

`ENOMEM` from this kernel has many causes, few of them about RAM; two investigations hunted a leak that was a full fixed table. Every `ENOMEM` in the memory, address-space and exec paths therefore returns through `enomem_site("…")` or `enomem_map_site("…")` ([kernel/src/syscall.rs](../../kernel/src/syscall.rs)). With `DBG_ENOMEM` built in (committed `false`; 64 lines at most) they print the site and, for a failed mapping, `mm::vmm::last_map_fail()`: `vma-overlap`, `buddy-order-unavailable`, `va-overflow`, `pte-install`, `no-heap`, `bad-filecap`. `sys_brk` is covered although `brk` has no errno (a heap that cannot grow answers the old break). `sys_mincore` is not: its `ENOMEM` is a normal answer. Fixed tables say when they are full in one line (`[IPC] port::create failed`, `[SCHED] task table FULL`).

## Limits

- **No swap.** [design/swap.md](../design/swap.md) is the plan.
- **No address-space randomisation**, for programs or the kernel: two processes that run the same code get the same layout.
- **No huge pages** for programs or the KVA window (a 256 MiB BAR costs 512 KiB of page tables).
- **No reverse map.** Truncate, hole punch, write-back and `MADV_REMOVE` visit every process, and only when the object is known to be mapped.
- **A fault whose file read raced a truncate** may still install one stale page past the new end.
- **An eager private copy** (a tmpfs private mapping up to 256 MiB) counts every page as `RssFile`, written or not, and does not follow a truncate.
- **`MADV_FREE` is not lazy**, and guards cost a VMA (see the table above).

## Code and tests

| What | Where |
|---|---|
| Physical allocators | [mm/src/buddy.rs](../../mm/src/buddy.rs), [mm/src/slab.rs](../../mm/src/slab.rs), [mm/src/vheap.rs](../../mm/src/vheap.rs), [mm/src/atomic_pool.rs](../../mm/src/atomic_pool.rs) |
| Address spaces, faults, accounting | [mm/src/vmm.rs](../../mm/src/vmm.rs), [mm/src/vmaindex.rs](../../mm/src/vmaindex.rs), [mm/src/pagevec.rs](../../mm/src/pagevec.rs) |
| Fork and sharing | [mm/src/cow.rs](../../mm/src/cow.rs), [mm/src/pageref.rs](../../mm/src/pageref.rs), [mm/src/pagecache.rs](../../mm/src/pagecache.rs), [mm/src/shmem.rs](../../mm/src/shmem.rs) |
| Limits and shortage | [mm/src/memcg.rs](../../mm/src/memcg.rs), [mm/src/shrink.rs](../../mm/src/shrink.rs), [sched/src/oom.rs](../../sched/src/oom.rs), [mm/src/kfail.rs](../../mm/src/kfail.rs), [mm/src/failinj.rs](../../mm/src/failinj.rs) |
| Kernel address space | [mm/src/kva.rs](../../mm/src/kva.rs), [mm/src/paging.rs](../../mm/src/paging.rs) |
| Fault entry, address-space locking, walks over all spaces | `handle_page_fault`, `lock_leader_address_space` in [sched/src/lib.rs](../../sched/src/lib.rs); [sched/src/aswalk.rs](../../sched/src/aswalk.rs) |
| User copies | [sched/src/uaccess.rs](../../sched/src/uaccess.rs) |
| `mmap` family, `mlock`, `enomem_site` | [kernel/src/syscall.rs](../../kernel/src/syscall.rs), [kernel/src/mlock.rs](../../kernel/src/mlock.rs) |

Test programs are in [userland/](../../userland); how to run them is in [development/testing.md](../development/testing.md).

| Program | Covers |
|---|---|
| `memtest` | Copy-on-write, `mremap`, buddy churn, shared mappings, `fill_ram_no_leak`, file mappings (`sigbus_past_eof`, `survives_unlink`, `no_leak`), `wx_*`, `range_calls`, `execsync`, exact release at `wait4`. Run it with the greeter stopped: a starting greeter takes free RAM and fails the leak checks |
| `pcachetest` | Page-cache coherency, write-back against fork and truncate |
| `forktest` | Fork and `madvise` flags |
| `shmtest`, `scmtest`, `memfdtest`, `sysvtest` | Shared anonymous memory, memfds and seals, System V segments |
| `uptrtest`, `syscalltest` | User pointers of system calls, `mlock_*` |
| `oomtest` | Shortage, failure injection, cgroup and machine limits |
| `mmapfixrace`, `killmt`, `devmemtest`, `droptest` | As named in the sections above |
| `mmapbench`, `memfdbench` | Measurements; see [mmapfault](../development/perf/mmapfault.md) |

## See also

- [invariants.md](invariants.md): user memory under locks, checked arithmetic
- [processes.md](processes.md): fork, `execve`, the ELF loader
- [scheduler.md](scheduler.md): `busy` and the run-queue lock
- [servers/vfs.md](../servers/vfs.md): tmpfs, memfd and the object store
- [arch-x86_64.md](arch-x86_64.md), [arch-aarch64.md](arch-aarch64.md): page tables, cache types, flushes
