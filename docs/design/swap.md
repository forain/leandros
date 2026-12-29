# Swap memory

Design, not code. Line numbers are those of main `c33ae71c6`. "Assumed" marks what was not measured or not verified in the source.

**Goal.** Anonymous memory that nobody uses goes to a swap partition, so that a machine short of memory slows down instead of killing a program. `vm.swap=1` turns it on (default off). Partitions only; the on-disk format is Linux SWAPSPACE2, unchanged.

## 1. Main choices

| Question | Choice |
|---|---|
| Where is the entry of a swapped page? | In the VMA's frame table (`VmaRegion::lazy_pages`), **not in the page table**. The hardware PTE is 0. |
| Slot state | One 64-bit atomic word per slot: frame, count, cgroup, flags. It is slot map, reference count and swap cache in one. |
| Mappings of an anonymous page | There is no reverse map (`sched/src/aswalk.rs:1`) and none is added. A clock hand walks address spaces. |
| Age | The front hand removes the PTE, a fault puts it back. The back hand takes pages whose PTE is still missing. |
| Who writes, who reclaims | One kernel thread, `swapd`, from preallocated memory. While swap is active it also drives page cache reclaim. Others wait for it for a bounded time, with no lock held. |
| First version | Private anonymous memory, one active area. Postponed: read-ahead, private file copies, shm and tmpfs, several areas, discard. |

**Cost when off.** `vm.swap` is a static `AtomicBool` like the `mm.*` knobs. Nothing is allocated and no thread exists until the first `swapon`; without `vm.swap=1` that returns ENOSYS as today. What remains: a test of bit 0 on a value already loaded (one per fault on a present entry, one per page in fork and exit), one `usize` and one flag per VMA. The limit is 2 % on each benchmark of section 15. Setting `vm.swap=0` after use only blocks new `swapon` calls; `swapoff` ends the use.

## 2. Entry format and typed access

`lazy_pages[i]` is authoritative today: a page-aligned frame address, or 0 for "absent". PTEs are derived from it and may be missing (PROT_NONE, `drop_entries`, a half-done `mprotect`); the fault handler repairs them. The low 12 bits are always 0, so they can carry a tag:

```
frame:  [63:12] frame address            [11:0] 0
swap:   [63:44] 0  [43:12] slot offset   [11:4] 0  [3:1] area (0..7)  [0] 1
absent: 0
```

32 bits of offset are what the header's `last_page` can express. The first version uses area 0 only; the bits stay.

**Page tables.** On x86_64 and aarch64 a swapped page has PTE 0, the same as a page never touched. So:

- Software bits: neither architecture uses any today (`arch/x86_64/src/paging.rs:8-30`), and swap adds none.
- `MAP_GUARD`, lazy and COW are properties of the VMA, not markers in a PTE or slot. A swapped page in a PROT_NONE VMA is still found.
- `arch_prune_user_tables` may still free empty tables, and `TableList` stays correct.
- Stage 2 and the hardware walkers never see an entry. On x86_64 no non-present PTE carries address bits, so L1TF needs no inverted offsets.

The price: every reader of `lazy_pages` must know the tag (section 9), and the 8-byte table entry of a swapped page stays in memory (0.2 %).

**Typed access comes first**, so that the compiler finds the readers and not a list:

- `Index`, `IndexMut` and the `get` that returns a reference are removed: they hand out raw words. There is one read, `slot(i) -> Slot::{Absent, Frame(phys), Swap(entry)}`, and one write, `set(i, Slot)`.
- `present*` and `count_present` report frames only, `entries*` both. `take_range`, `into_chunks` and `last_part` hand over `Slot`s.
- Raw slices exist only as `raw_chunks`, for fork and split. `chunks_from_slot` (`mm/src/pagevec.rs:249`, used by fork) and `set_frames` (`:413`) are replaced.
- **`try_split_off` must change**: its unaligned branch sizes and copies the tail with `present_from` (`:381`, `:392`) and would lose every entry in it. It copies raw words.
- `lazy_count` and `rss` keep counting frames; `VmaRegion::swap_count` counts entries.

## 3. Slots

`swapon` allocates one word for each of the `last_page + 1` slots, in chunks of 64 KiB, so no large contiguous block is needed:

```
word: [31:0] frame number in the cache (0 = none)  [47:32] count  [57:48] cgroup
      [58] LOCK  [59] WRITING  [60] READING  [61] ONLY_COPY  [62] BAD  [63] CLEAN (reserved, always 0)
```

8 bytes per 4 KiB slot: 16 MiB for 8 GiB. The 10 cgroup bits match the frame tags (`mm/src/memcg.rs:34`). A free slot is word 0. Slot 0 (the header) and the header's bad pages are BAD from the start. CLEAN is kept for "slot kept after swap-in, frame unchanged", which would save the second write of a page that is only read; the first version frees the slot instead.

- **count** = table entries that name the slot, plus plans in progress on it. The cache is not counted.
- **One function increments the count** and refuses at the limit, so a carry can never reach the cgroup field. Fork refuses with ENOMEM already at `65535 − MAX_TASKS`. A task holds at most one plan, so a fault always finds room; a compile-time check ties the numbers to `MAX_TASKS` (32768, `sched/src/runqueue.rs:35`). A child that fails half-way gives its counts back through `release_contents`.
- **A plan owns its count** in a type whose `Drop` gives it back without sleeping. So every way out of a fault, a debugger access (`TraceeMem`, `sched/src/lib.rs:12640-12870`) or a kill returns it.
- **Release** always works, in any state of the area, and never waits. Count to 0 drops the cached frame's reference and frees the slot, except under WRITING or READING: then whoever finishes the transfer reads the count again under LOCK and does it.
- **Allocation** only by `swapd`: runs of adjacent slots, next-fit, from a free bitmap with a cursor; shorter runs when fragmented.
- **LOCK** is a bit spin lock with interrupts masked, held for a few instructions and never across anything that waits. Contexts that may interrupt a holder only try it.
- **Waiting** for READING or WRITING uses a fixed table of wait queues, hashed by slot. Slot waits and I/O waits **loop on their condition, never on the wake-up**: a sleeping swap-in inside `futex_wait` (`sched/src/futex.rs:585`, `:843`) can be made ready by an unrelated `futex_wake` (`:982`), and the frame may not be filled yet.
- **Lifetime of the words**: everyone who reads a word without holding a count (emergency reclaim, `/proc`, a waiter that was woken) first takes a reference on the area, which fails once the area is *closing* (section 8). The words are freed when this reference is 0.

A frame shared after a fork may get one slot per user and be written more than once. That is correct and only costs space. A table from frame to slot would avoid it. If a measurement asks for one, it needs an encoding that holds area *and* offset (35 bits), and a hit is only a hint: under LOCK the word must be in use, name this very frame and belong to an area that takes pages.

## 4. Swap cache

The cache is the frame field of the word. It owns one `pageref` reference to its frame. Two rules keep it right:

> **A frame in the cache is never writable anywhere.** The cache's reference makes `pageref::sharers` > 1, so it is mapped read-only and a write goes through `promote`, which copies.

> **A cached frame is dropped only** under LOCK, with WRITING, READING and ONLY_COPY clear, and with the cache as its only owner. This holds for all who drop: finisher, shrinker, emergency reclaim, swapoff. Otherwise the next fault would read the slot's old content, which is another program's page.

Today only a VMA with `cow` set looks at the count (`pte_flags`, `vmm.rs:5792`), so **swap-out sets `region.cow`** on each VMA it takes a page from. `promote` then reuses a page with one owner in place. The flag stays set; what that costs in `COW_LOCK` (one global lock, `cow.rs:38`) is measured in step 5b.

A cached frame is either also on disk (can be dropped) or marked ONLY_COPY (not yet written, or the write failed). `swapon` requires the frame-count array (`mm.prefarr=1`, the default): without it a reference may allocate memory.

### Swap-out (`swapd`)

A batch is up to `SWAP_BATCH` pages, may span address spaces, and is written with at most 8 device commands: above `FEW_CHUNKS` = 8 chunks (`nvme.rs:1390`) `rw_pages` first tries to allocate. `SWAP_BATCH` is one constant in one place, 256 to start with, measured in step 4b.

1. Allocate slots, *before* any address space is locked.
2. Take the address space's `busy` (`acquire_foreign_as`, checks `closed`). Skip the space if its "unanswered flush" flag cannot be cleared (section 5). Choose at most 64 pages per hold (section 6).
3. `notify_range_invalidate` (KVM), clear the PTEs, flush **every candidate address, also one whose PTE is already 0**: the hand or `mprotect` may have cleared it with a flush that was never answered. Wait for the ticket. **Not answered in time: stop.** The table still names the frames, a fault repairs the PTEs, the slots go back.
4. Take `COW_LOCK`. For each page: still `!is_pinned`? Set the word (frame, count 1, cgroup, WRITING, ONLY_COPY), replace the table entry, set `region.cow`. The mapping's frame reference becomes the cache's. Release `COW_LOCK`, then `busy`.
5. When the batch is full or the walk ends: write with no lock held. Done: clear WRITING and ONLY_COPY, wake, and drop the frame if the rule above allows it (now the memory is free).

A frame still mapped by a fork relative stays in memory until the hand reaches that one too. Its content cannot change meanwhile.

### Swap-in

`plan_fault_in` (`mm/src/vmm.rs:2316`) sees `Slot::Swap` and returns a new `FaultPlan::Swap { entry, va, write, .. }` that owns a count, so the slot cannot be freed and reused. If the caller may not sleep (`irqctx::can_sleep()`, `sched/src/irqctx.rs:161`), the fault **fails here** and never waits. Otherwise:

1. Unlock the address space.
2. Cached: take a frame reference under LOCK. READING: wait. Else allocate a frame, charged to the *slot's* cgroup, set READING (lost the race: free it and wait), read, put it in the cache, wake.
3. Lock again. If the VMA at `va` still has *this entry*: read the VMA's rights again; if it is executable, call `pagecache::sync_icache` on the frame **before** the PTE is set, also on a cache hit; put the frame into the table; drop the entry's count and the plan's. The last user frees the slot, and the frame is then exclusively its own. Map writable only if `sharers` ≤ 1; else a write takes `promote` as usual.
4. If not (munmap, a sibling was faster): drop reference and count, return Handled; the access repeats.

Holding the plan's count excludes ABA: equal entry means equal content. A page still being written is served from the cache. A major fault is counted only if the disk was read. Because step 3 reads the rights again, `mprotect(PROT_EXEC)` on a swapped page needs nothing itself.

## 5. Locks, flushes and races

Existing order (`mm/src/cow.rs`): address space `busy` → `COW_LOCK` → `pageref` locks. New leaves below them:

```
busy → COW_LOCK → pageref → slot LOCK
busy → COW_LOCK → free bitmap
SWAPON (sleeping: swapon, swapoff, hibernation) → RUN_QUEUE / busy (via aswalk) → …
```

- LOCK and the bitmap lock are never held together, nor while a frame is freed.
- `busy` is a spin flag whose waiters spin with interrupts masked (`sched/src/lib.rs:8918`). **No disk I/O, no slot wait and no frame allocation that may wait under `busy` or `COW_LOCK`.** Every swap I/O entry asserts `!lockwatch::as_busy_held_here()`.
- `SWAPON` is never taken by a fault or by `swapd`.

**Flushes.** On x86_64 a flush waits for a bounded time and may stay unanswered. `tlb_flush_range` does not report that, and mremap ignores it (`vmm.rs:4088`): a CPU could go on writing through an old address to a frame that swap has freed. So:

- The flush functions return their answer, marked `must_use`. Each address space has an "unanswered flush" flag, set by any flush of it that was not answered.
- While it is set, `swapd` takes no page from the space. It first flushes the whole space on all CPUs that have it loaded; an answer clears the flag.
- *Ageing* needs no prompt flush: until it happens, a page in use only looks old. One flush per visit to an address space. *Swap-out* needs the strict flush of step 3. Swap-in (invalid → valid) needs none.
- On aarch64 flushes are broadcast and complete, but more than 16 pages flush everything (`RANGE_TLBI_MAX`, `arch/aarch64/src/paging.rs:231`). That is why ageing flushes rarely and batches are large.

Entries change only under `busy` of their address space (or while nobody else can reach it: fork child, exec, exit). That settles most races:

| Against | Swap-out | Swap-in (between unlock and relock) |
|---|---|---|
| Fault | Serialised by `busy`; afterwards the fault finds the entry and the cached frame | Two faults: one reads, the other waits; the second finds a frame in the table |
| Write by a sibling thread | Impossible after step 3: PTE gone and flush answered *before* the entry is set | – |
| munmap, DONTNEED, brk, exit | They wait for `busy`, then drop the count; WRITING delays the slot's release | Entry gone: result dropped |
| exit | `closed` is checked under `busy` | The faulting thread is of the group; a killed one finishes the read (`killunwind::FaultMark`) |
| exec | New image is not listed until it is installed | The old space's entries go with it |
| fork | The parent is locked per step; each step copies frame or entry, whichever is there. The child is not listed before it is complete | The child has its own count |
| mprotect | PTE absent: only VMA flags change | Rights are read again at step 3 |
| mremap | The value moves with the slot; an unanswered flush of the old address sets the flag | Looked up by `va`: not found, dropped; the access faults at the new place |
| Pin (DMA, KVM) | A pin needs `busy` of the same space, or finds the frame shared and copies it; `is_pinned` is checked again under `COW_LOCK` | `pin_user_page_inner` gives up → `prefault_user_page` → retry |

During a fork the parent's flush is deferred to `clone_as_finish`, so a sibling thread may still write through an old TLB entry to a frame that is already shared. This is safe for swap because step 3 flushes the parent itself and the child is not listed yet. Step 3 of section 15 adds a debug check that no cached frame has a writable PTE.

## 6. One set of memory marks, one reclaimer

Today the page cache reclaims below RAM/8 up to RAM/6 (`mm/src/pagecache.rs:310`), and init kills the largest process below RAM/10 (`userland/init/src/memguard.rs`). A swap start mark near the reserve (at most RAM/32, `mm/src/buddy.rs:174`) would never be reached on a desktop. So one function, `mm::marks()`, owns all of them. **With swap inactive it returns today's values.** With swap active:

| Mark (free memory) | Value to start with | What happens |
|---|---|---|
| `age` | RAM/5 | Below it the hands age slowly in the background; nothing is taken |
| `high` | RAM/6 | `swapd` stops |
| `low` | RAM/8 | `swapd` starts: page cache, shrinkers and anonymous pages, in balance |
| `hard_floor` | RAM/12 | Cache fills bypass the cache, as today |
| `guard` | 1.5 × reserve | init's guard acts even without the signal below; judged on `MemAvailable` |
| reserve | RAM/32, 8 to 256 MiB | User allocations stop here; the OOM hook runs (section 10), as today |

**One reclaimer.** Today reclaim runs from several places: reads of `/proc/meminfo` (`servers/vfs/src/lib.rs:13666`), f2fs (`servers/f2fs/src/lib.rs:3635`), kernel modules (`kernel/src/kmod/exports/fsk.rs:123`) and cache fills. While swap is active these calls only wake `swapd`, which calls the same reclaim functions itself. **Fallback:** if `swapd` has not reported progress for 1 s (it may wait for a hung disk), they reclaim the cache themselves as with swap off. Emergency reclaim is not changed.

**Balance**: of each round's want, `swappiness / 200` comes from anonymous memory (default 60, so 30 %), the rest from cache and shrinkers; if one side gives less than half of its share, the other takes over. 0 means swap only when the cache gives nothing. Limit: cache reclaim skips mapped file pages and the slab shrinker is off by default (`mm.kshrink`), so with large mapped programs the work falls on anonymous memory whatever swappiness says. Skipped mapped pages are counted.

**Signal "swap cannot keep up"** (`behind`), computed by `swapd` over a sliding 10 s: free memory stayed below `high`, and

- more than half as many pages were read back as were swapped out, or
- a full round of the hand met less than its want, or
- no slot is free, or the area takes no pages because of errors.

**init's guard.** `/proc/leandros_swap` shows whether swap is active, `behind` and the `guard` mark. While swap is active, the guard kills only after 1 s of `behind`, or below the `guard` mark. A kill by the kernel counts as its own for the 2 s of grace, so there are never two victims for one shortage. Without the file, or with swap inactive, it behaves as today.

## 7. Finding and ageing pages

`swapd` keeps a cursor (process, address, generation). It walks **processes, not tasks**, with a batch of 512 pids allocated at `swapon` and filled by `process_pids_from` (`sched/src/lib.rs:2495`), as `oom.rs` does; the "one pid at a time" branch of `aswalk` scans the run queues once per process. Empty 2 MiB chunks are skipped as chunks. A child missed during a fork is found on the next round.

Per 512-page chunk of each eligible VMA, in holds of `busy` of at most 64 pages for swap-out and 128 for ageing:

- **Front hand**: remove the PTEs of present pages. A page in use costs one minor fault, which repairs the PTE (`vmm.rs:2399`). On x86_64, a PTE with ACCESSED set only has the bit cleared; it is removed when the bit is still clear on the next pass.
- **Back hand**, later: a page that is present in the table but has no PTE was not used. It is a candidate.

"Was it used?" is one function per architecture. On aarch64 AF is always set by software (`arch/aarch64/src/paging.rs:277`) and the Pi 4's cores have no hardware AF, so a bit there would cost the same fault. PTEs are read with a new range variant of `arch_leaf_pte` (`mm/src/paging.rs:82`).

The gap between the hands is a quarter of the resident anonymous pages, halved when a round yields too little, but never below 1/16 or 1 s of time. A shorter gap would choose at random; a round that finds nothing old reports `behind` instead. Ageing from the `age` mark on means that there is a history when swapping starts. Above that mark nothing is scanned.

**Never taken:**

| Page | How it is known |
|---|---|
| Pinned: DMA, io_uring, KVM guest memory (`kernel/src/kvm/memslot.rs:119-196`) | `pageref::is_pinned` |
| mlocked | VMA flag of the mlock work (prerequisite, section 15) |
| Shared: tmpfs, memfd, SysV and POSIX shm, vmo, MAP_SHARED | `private_anon()` false |
| Private copies of file pages | Not `private_anon()` |
| Device ranges | `file_cap == usize::MAX` |
| MTE-tagged | `PageFlags::TAGGED`: tags have no place on disk |
| Eager VMAs | `!lazy`. `try_make_lazy` (`vmm.rs:5515`) allocates, so `swapd` never calls it. `swapon` converts existing ones in its caller's context, later ones are converted by their owner when created. What fails is skipped and counted |
| Kernel stacks, page tables, heap | Not in any VMA |

Huge user pages do not exist. If they come, they are split before swap-out.

## 8. Writing without memory, errors, swapoff

Allocated at the first `swapon` and never freed: `swapd` with its stack, the batch descriptor, the pid batch, `SWAP_BATCH` bounce pages if the device needs them. Per area: words and bitmap. **`swapd` allocates nothing after that.** A failure-injection mode refuses every allocation by this thread to prove it.

| Device | Path | Allocation in it |
|---|---|---|
| NVMe | New `blkdev::rw_pages_owned(owner, …)`: `rw_pages` (`drivers/src/blkdev.rs:945`) refuses fenced ranges and takes no owner | None up to 8 chunks: stack request, PRP pages per queue (`nvme.rs:1839`) |
| virtio-blk | `raw_write_flags(.., Some(&owner))` (`blkdev.rs:1356`) from the bounce pages | None seen: buffers allocated at init |
| SD card (Pi) | **None yet**: the SD façade has no raw access and no owner write path. `swapon` refuses it | To be checked with that path |
| USB storage | As virtio-blk | **xHCI: not verified.** `swapon` refuses USB until it is |

The store behind `swapd` is a trait (write pages, read page, state). The test store of step 3 is its first implementation; a compressed store in memory could be another, which would suit the Pi.

**Deadlocks**

- *File systems*: never entered. Swap files, loop devices and anything `stacked()` are refused with EINVAL.
- *Drivers*: `swapd` takes the disk's lock. A holder of that lock that allocates and waits for `swapd` would block it. Hence: kernel allocations made with a block-device lock held never wait for swap, and every wait for `swapd` is bounded by the budget of section 10. The worst case is a late OOM kill, not a hang.
- *Reads* need one frame. It comes from `buddy_alloc_user` and its reserve rules; a refusal goes to the OOM policy as `Fault::Oom`. A killed task may go deeper (`dying_may_take`).
- *Suspend*: `swapd` parks before `blkdev::pm_freeze`.

**Hung request** (`BlkErr::Hung`, `ZcRes::Hung(epoch)`, `blkdev.rs:963`): the device may still touch the memory or the slot until `dma_epoch` moves on.

- *Write*: WRITING and ONLY_COPY stay, so neither frame nor slot is reused; the area takes no new pages. Readers are served from the cache.
- *Read*: the frame is never mapped. It goes to a small fixed list until the epoch moves (list full: it is leaked and counted). READING ends as an error and waiters are woken; a new attempt uses another frame.

**Write error**: the frame stays in the cache as ONLY_COPY, so no data is lost; the slot becomes BAD when its count reaches 0. After 16 errors in a row the area takes no new pages (logged once).

**Read error**: the entry stays, nothing is cached, waiters are woken. The fault returns `Fault::Bus`: SIGBUS to the program that touched the page, EFAULT inside a system call. A later access tries again. A removed partition gives the same result; pages in the cache survive.

**swapoff** (interruptible)

1. *Draining*: the area takes no new pages; wait for `swapd`'s batch. Faults through existing entries go on.
2. For each address space, for each entry of the area: read in as in section 4, install.
3. Repeat until all counts are 0. The slot counts decide, not the walk, so a child missed during a fork costs a round and nothing is lost. New counts come only from existing ones, so 0 is final.
4. *Closing*: no new references on the area; wait until there are none and no transfer is hung. Then `fence_release`, free words and bitmap.

Not enough memory: ENOMEM, checked roughly beforehand and exactly during the walk, which allocates only above the reserve and never triggers a kill. After ENOMEM, EINTR or EIO the area works again as before. **Power-off** does not run swapoff.

## 9. Code that would misread an entry

"Frames" = right once `PageVec` reports frames only. All in `mm/src/vmm.rs` unless named. The typed access of section 2 finds the sites; this list is for the review.

**Would free, map or copy an entry as if it were a frame (memory corruption):**

| Site | Change |
|---|---|
| 1376–1387 `release_contents` | Drop the count, also when the flush was not answered |
| 3457 `unmap_range_inner`; 3665, 3678 `drop_pages`; behind them `Gone::push`, `Deferred.free_pages` | Entries are released directly, never put on the frame lists. 3678 replaces the whole table: only if it holds no entries either |
| 2337, 2356 `plan_fault_in` | `FaultPlan::Swap` before the frame branch |
| 2872 `is_shared_readonly_file_page`, 3007 `unshare_cow_page`, 3025 `page_ready` | An entry is "not ready" |
| 3863 `try_join` (also 3853–3858); 3253–3299 `try_split_at` | Move entries too; add up or divide `swap_count` |
| 4085, 4105 `mremap_move` | Do not map entries; the move itself is right. Use the flush's answer |
| 2614 fault-around; 4854 `mprotect_pages`; 4723, 4731 `sync_new_exec`; 4199–4211 `zap_backing_by`; 4291 `wrprotect_if` | Frames |
| 4373 `virt_to_phys` | None for an entry |
| 4904–4914 `pin_user_block` | An entry: answer No. A VMA with `cow` is refused today; allow it when each page has `sharers` ≤ 1, or a guest loses 2 MiB blocks for ever after one swapped page |
| 4952 `pin_user_page_inner` | Give up, so that the caller prefaults. `pin_user_pages` (`sched/src/lib.rs:9100`) counts its 4 retries per page, not per range |
| 5477 `promote`, 5527 `try_make_lazy` | Only ever see frames; assert it |
| `mm/src/cow.rs:455-492` `clone_as_step`; 407–426 other VMAs | Entry: count + 1, no `map_page`, no `copy_if_pinned` |

**Would take a swapped page for an untouched one, or skip it (silent data loss):**

| Site | Change |
|---|---|
| 5736 `has_pages` as used at 3606, 3650 (zap), 5742 `walk_cost`; 3346 `unmap_tail` | Count entries. At 3398 and 4837 frames are enough |
| 2618, 2654–2663 anonymous install; 4626 `store_hidden` | Install only over `Absent` |
| 4530 `load_no_access` (fills in zeros), 4585, 4592 `debug_store` | New `HiddenLoad::Swap`, fetched by `fetch_hidden` (`sched/src/lib.rs:12740`) |
| 5039 `next_resident`; `kernel/src/coredump.rs:90`, `:193` (skips a VMA with rss 0) | Report entries too; the dump reads them in |
| 2925 `is_absent_file_page`, 2968 ff., 5078 `populate_step` | Stop at an entry, unlock, `prefault_user_page`, go on |
| File and object pages: 2228–2263, 2489–2533, 2595–2604, 2694–2834, 2850, 2862, 3730, 5635–5704 | `Absent` only. Matters once file copies can be swapped |

**Match on `FaultPlan`** (the compiler finds them): `sched/src/lib.rs:9214`, `:12726`, `:12848`; `user_page_fault` for callers under `busy` returns "not now", the caller unlocks and prefaults. `TraceeMem` runs as the debugger: a refused charge is given to the *slot's* group, not to the running task's.

**Kernel readers that hold `busy`** and today never meet absent anonymous memory that was once written. They must unlock, bring the page in, and repeat: the aio ring (`kernel/src/aio.rs:141-151`, `:224`; today EAGAIN, and a completion would be lost), `/proc/<pid>/cmdline` and `environ` (`sched/src/lib.rs:7015,7024`), `copy_to_task`, `copy_from_task`, `zero_task` (`:12697,12708`). Right as they are: frame-pointer walks (`kernel/src/syscall.rs:2363,2544,25137`; they stop early), diagnostics under RUN_QUEUE or in an interrupt (`sched/src/lib.rs:9527,9777,12676,12680`), the ELF loader (new, unlisted space).

**Counters**: 3151 `table_consistent`, 4333 `audit_frames`, 5801 `resident_pages`, 5823 `file_anon_split`, 5877 `mem_counters`, 5996–6014 `vma_census_from`: frames; swap reported beside them. mincore (`kernel/src/syscall.rs:7946`): a swapped page is "not resident", as on Linux.

### Prefault, then copy with a spin lock held

An anonymous page once touched never vanished; now it can, between the prefault and the copy. Rules:

1. A swap plan fails when the caller may not sleep (section 4). It never sleeps with a spin lock held.
2. A copy under a spin lock uses `copy_raw_nofault` (`sched/src/uaccess.rs:526`). When it comes up short, the caller drops the lock, brings the page in and repeats. `servers/vfs/src/pipe.rs` is the model.
3. The result of a user copy is never ignored.
4. A prefault looks at the *same* page again (bounded), unshares it for a write, and reports failure. Today `prefault_range` (`vmm.rs:2940`) and `prefault_current_range` (`sched/src/lib.rs:9137`) go on to the next page.

All callers of `prefault_user`, `prefault_user_ro` and `prefault_current_range`. Step 2 settles each "open" and fills in this table:

| Caller | State |
|---|---|
| `servers/net/src/lib.rs`: 7473 `unix_conn_send`, 7571 `handle_send_k`, 8302 `unix_conn_recv`, 8437 `handle_recv`, 9831, 9836 `handle_recvmsg` | **Unsafe** on UNIX sockets: copies below 1024 bytes fault (`:626`, `:650`) with `UNIX_CONNS` held (`:8165`, `:8236`, `:8458`, `read_dgram` `:858`). TCP copies without the lock: safe |
| `net` 9163 `handle_sendmsg_x`, 9363 `udp_recv_direct` | Open |
| `kernel/src/syscall.rs`: 5774 `sys_pread64`, 10638, 10667 `read_once`, 10942 `readv_once` | f2fs ignores the copy's result (`servers/f2fs/src/lib.rs:7321,7378,7382`): prerequisite. Other file systems open; pipe and pty safe |
| 5833 `sys_pwrite64`, 6057 `rw_vectored_on`, 10337–10379 `sys_write_inner` | Open per file system and device; pipe and pty safe |
| 26872, 26915, 26916 `do_clone`, `clone_or_fork_inner`; `sched/src/clone.rs:356` | CHILD_SETTID may be lost (`clone.rs:812`): prerequisite. With swap the page is brought into the unlisted child, or the fork fails |
| `sched/src/lib.rs:11873` thread exit | The clear and its wake-up may be lost: prerequisite. Falls back to a store that faults, and always wakes |
| `sched/src/signal.rs:1792`, `robust.rs:139`, `rseq.rs:351`, `syscall.rs:17558` `sys_pipe2` | Safe: no lock held, or a fallback exists |
| `syscall.rs`: 2654, 2664 `sys_secprobe`, 5566 `sys_getrandom`, 6252 `sys_times`, 16799 `fstatat_into`, 17422 `sys_getgroups`, 18454 `sys_readlinkat`, 18524 `sys_statfs`, 18536 `sys_fstatfs` | Open |
| `kernel/src/uring.rs:583` `at_once`; `aio.rs:496` `transfer`, `:563` `getevents` | Open |
| `kernel/src/kmod/exports/kvm.rs:109`, `lib/kmod-abi/src/lib.rs:748`, `modules/kvm/src/kenv.rs`, `kernel/src/kvm/{memslot,kenv}.rs`, `aarch64/{run,mte}.rs` | `memslot.rs:127` and `mte.rs:145` retry; the others open |
| FUSE, NFS, evdev, DRM, packet sockets (behind the read and write paths above) | Open |

## 10. OOM killer, cgroups, emergency reclaim

**One wait policy.** `sched/src/oom.rs` already has a machine for "somebody is writing pages out, wait before killing" (`wb::first`: ask, poll, end; 2 s without progress, 30 s at most, 4 s for kernel allocations and groups). `swapd` becomes a second source of progress in it and brings no waits of its own:

- *Ask* wakes `swapd` beside the flushers. *Poll* reads pages freed by either. Progress is the same number for both.
- `useful()` (`:324`) says "do not wait" when there are no dirty cache pages. It gets a second term: swap is active, takes pages, has free slots, is not `behind`, and the caller is not `swapd`. When `behind` is set the judge goes on to `pick` at once.
- **Nobody sleeps while `PICKING` is held.** `step` returns "wait" and `on_fault_oom` yields after it, as today. A holder of a sleeping lock that others wait for (`current_klocks_awaited`) waits one round only.
- `pick` scores rss + swap; killing also frees slots.

**Memory cgroups**

- An entry's cgroup is in the slot word, taken from the frame's tag. `memory.swap.current/max/events`, plus `high` and `peak`, become real (`servers/vfs/src/cgroupfs.rs:112-135,475`); max defaults to "max". A group at `memory.swap.max` does not swap.
- `memcg_step` uses the same machine (`wb::group`): `swapd` gets a request that names the group and walks **only the processes of that group**, before other work, since the group path gives up after 4 s. Pages tagged otherwise are skipped.
- Swap-in charges the slot's group, needing `memcg::alloc_for(cg, …)`.
- When a group is removed: end slot allocations for it, re-tag its slots to the parent, each under LOCK, and only then free its number. Otherwise a new group with the same number would be charged.

**Emergency reclaim** (`mm/src/pagecache.rs:1743`; any context, any locks held) never writes. It may drop cached frames by the rule of section 4: at most 128 words per call, area reference and LOCK by try only, no allocation. An ordinary shrinker does the same at leisure.

## 11. swapon, header, security

**Header** (page 0 of the partition): at 1024 version (1), `last_page`, `nr_badpages`, UUID, label; bad pages from 1536 (at most 637); `SWAPSPACE2` at 4086. `swapon` reads it once into kernel memory and checks that copy:

| Check | Error |
|---|---|
| CAP_SYS_ADMIN in the initial user namespace (as today, `syscall.rs:3296`) | EPERM |
| Block device; not stacked; not read-only | ENOTBLK, EINVAL, EROFS |
| `mm.prefarr=1` | EINVAL, reason in the log |
| Signature, version 1, `last_page` ≥ 1 and inside the partition, bad pages ≤ 637 and each in 1..=`last_page` | EINVAL |
| A hibernation image, ours or foreign (section 12) | EINVAL, reason in the log |
| A header made for another page size (signature at the end of a 16 or 64 KiB page) or byte-swapped | EINVAL, reason in the log |
| Mounted, fenced, claimed, or already swap, also through the whole disk | EBUSY |
| An area is already active (first version) | EPERM (as Linux at its limit) |

The partition is claimed with `fence_owned` and against eject; nobody else can write it, raw writes by root included. **Swap never writes page 0.** The priority flag is accepted; the discard flags are accepted and ignored.

**Contents**

- Swapped pages are other processes' secrets in the clear on disk, also after swapoff and power-off. Reading the raw partition needs what reading any disk needs (`0660 root:disk`, `servers/vfs/src/devtmpfs.rs:125`). `swapon` warns when others may read it, as Linux does.
- A slot is read only through an entry, and an entry is created only by swap-out. No user value is ever interpreted as an entry. A slot's page is overwritten as a whole, never partly.
- **Encryption** (user decision): AES-XTS with a random key per boot, tweak = area and slot, in `swapd` between page and bounce page. The format on disk stays valid. It does not exclude hibernation: the key is in memory, so it is in the image, and the *image* then needs protection of its own.
- A damaged or malicious slot can only damage the page's owner: contents are never trusted by the kernel.

## 12. Interface for hibernation

This page owns the functions; section 3 of `docs/design/hibernate.md` says how they are used, and that page owns marker, image states and phases. Swap implements them for the active area; with `vm.swap=0` hibernation brings a small version of its own.

```rust
/// By partition identity. Busy, NoHeader, ForeignImage, OtherArea, TooManyBad (> 600: the list would come too near to bytes 4054-4095).
fn claim(part: PartId) -> Result<ImageStore, StoreErr>;
impl ImageStore {
    fn free_slots(&self) -> u64;
    /// All or nothing. Stops swap-out, reads from disk and the *reuse* of slots, waits for I/O in progress, then lists free runs in `out`.
    fn reserve(&mut self, slots: u64, out: &mut ExtentTable) -> Result<(), StoreErr>;
    fn extent(&self, slot: u64) -> (u64, u64);                  // byte offset on the partition, length
    fn owner(&self) -> &FenceOwner;                             // the area's owner: raw writes go through this
}   // drop: swap runs again
/// Part of the first `swapon`; also for partscan, the installer and the resume code.
pub fn header_state(page: &[u8; 4096]) -> Header; // Swap{uuid,last_page} | ImageOurs | ImageForeign | Damaged | NotSwap
```

- **`reserve` changes no slot word** and takes nothing: a list of free runs is enough while nothing can be allocated. The snapshot shows these slots as free and contains only the "stopped" flag. `drop` clears it after a failure, `resumed()` after a resume.
- **Release goes on while stopped.** munmap, exit and failed forks release under `busy` and may not wait. They lower the count as always; a slot that reaches 0 keeps its bitmap bit, so it is not handed out. `drop` and `resumed()` collect such slots: bit set, word 0. A fault that needs the disk waits for `drop` with nothing held.
- **`swapd` is not frozen** with the other kernel threads. It runs until `reserve`, because hibernation frees memory by swapping out. The write gate closes after `reserve`; in its state "owner only" it lets the owner of the active area through.
- **One area.** Hibernation is refused while an area other than the `resume=` partition is active.
- **Space**: used swap + image ≤ area. Slots in use belong to the sleeping system and stay where they are. Cached frames and words are ordinary memory in the snapshot.
- **Page 0**: hibernation may change bytes 4054-4095 only, between `claim` and `drop`, or in boot before `swapon`. UUID, label and bad pages stay. The signature says who owns the partition: with anything but `SWAPSPACE2` swap must not touch it. Ours is `LEANHIBER1`, which Linux refuses for swap and does not resume from.
- **The resume path is the only automatic consumer of the marker.** It runs before any `swapon` and turns the marker back into `SWAPSPACE2`, whether it then uses or refuses the image. It may also overwrite the image's header and table pages and discard the image's slots: these are free in the saved system, and nobody else uses the partition yet.
- **`swapon`, `partscan` and the installer never remove an image.** `swapon` recognises one from its first version on and fails with EINVAL and a log line. If the disk appears too late for the resume path, the marker stays and `swapon` keeps failing with that message until the next start with the disk present, or until an administrator writes `discard` to `/sys/power/resume` (our own marker only). If the resume path cannot make an image invalid, swap stays off on that partition.
- `mkswap` by an administrator on an unused partition destroys an image, as it destroys anything else; the resume path then finds plain swap.
- `hibernated()` in `userland/leandros-install/src/shrink.rs:319` must learn the marker.

## 13. Counters and tools

Names are those of Linux from the start.

| Where | What |
|---|---|
| `/proc/meminfo` (`servers/vfs/src/lib.rs:13697`) | SwapTotal, SwapFree real; new SwapCached |
| `/proc/swaps` (new), `sysinfo` (`kernel/src/syscall.rs:6905`) | Columns Filename, Type, Size, Used, Priority; KiB; size without the header page. totalswap, freeswap |
| `/proc/<pid>/status` VmSwap (`lib.rs:14730`); smaps Swap (`procmem.rs:165`) | From `swap_count`. SwapPss later |
| `/proc/vmstat` (`lib.rs:12902`) | pswpin, pswpout, pgscan_anon, pgsteal_anon, pgscan_kswapd, pgsteal_kswapd; the missing pgpgout, pgfault, pgmajfault |
| `/proc/leandros_swap` | Active, `behind`, marks; batches; pages dropped for pin, flush or slot; VMAs not converted; mapped file pages skipped; frames kept after hung reads; errors; longest wait |
| `vm.swappiness` (`sysctl.rs:84`) | Writable, 0–200 |
| Tools | The busybox `mkswap`, `swapon`, `swapoff` of the Alpine userland. The native image gets its own only if it needs them. `init` handles fstab lines of type swap |

Slots used, `swap_count` and the words must agree; a test-only file compares them after every test. Tests and pages that expect "no swap" change with step 4a: the Alpine golden files, `userland/privtest`, `docs/kernel/syscalls.md`, `docs/servers/security.md`.

## 14. Rejected alternatives

| Alternative | Why not |
|---|---|
| Entry in a non-present PTE, as Linux | PTEs are not authoritative here and may be missing at any time; both architectures need an encoding, x86_64 also the L1TF inversion. The readers of `lazy_pages` would need the change all the same |
| A side table (map from page to slot) per VMA | Allocates during swap-out, and split, join, move and fork would have two things to keep in step |
| `anon_vma`, per-frame owner lists, one owner hint | Memory and time on each fork and fault with swap off too; a hint is wrong after fork and mremap |
| LRU lists | A list link per frame and a lock on each fault. Clock with "PTE missing" gives a second-chance order without either |
| Swap-out by the task that needs memory | It may hold locks that the driver needs, on stacks of unknown depth |
| Several writer threads | One request already runs its commands in parallel; a larger batch gives the same depth |
| Never freeing the words after swapoff | Simple, but keeps 16 MiB for 8 GiB for ever; the area reference is small |
| Swap files | Block maps, holes, and recursion into file systems. Later, if at all |
| Own format on disk | Existing tools, installers and Linux could not use or recognise the partition |

## 15. Steps

Each step merges on its own, with `vm.swap` off by default and nothing to pay for it but what the last column checks. Steps 1 to 3 and 5 touch the memory core: a review of the code and a full run alone.

**Prerequisites, separate work:** (a) mlock, mlock2, mlockall, munlock, MAP_LOCKED set a VMA flag and respect RLIMIT_MEMLOCK (today `syscall.rs:3173` records nothing); needed before 4b. (b) Ignored results of user copies: f2fs read, CHILD_SETTID, the store at thread exit; needed before 3.

| # | Step | Tests | Measured |
|---|---|---|---|
| 1 | Typed `PageVec`, `swap_count`; no entries exist yet | On the host: split at every offset around a chunk border with frames, entries and holes mixed; the same for join, move, take, clone, `set_run`; `failinj::PAGEVEC` | Off cost: fork and exit of a large process, all benchmarks |
| 2 | Audit of prefault and spin locks: rules 1 to 4 and the table of section 9, `pin_user_pages` per page, aio retry | A debug check names every faulting copy made where sleeping is not allowed. Injection: the PTE of a touched page is dropped at random before a copy, and the fault answers "not now" where it may not sleep; sockets, files, pipes, aio, clone with content checks | UNIX socket and pipe throughput and latency |
| 3 | Slot words, bitmap, cache, `FaultPlan::Swap`, all sites of section 9, flush answers and flag, against a **test store in memory** (`vm.swap=test`); swap-out by `MADV_PAGEOUT` only, with a delay on reads; check "no cached frame is writable" | Each race of section 5 with content checks; fork trees; count at its limits; each site by name. FUTEX_WAIT on a swapped word with a wake during the read; a JIT page out and in on aarch64. Injection: read error, no frame, flush not answered (also in mremap) | Off cost again: fork, exit, fault; time per slot operation |
| 4a | `swapon`, `swapoff`, `header_state` with all image states, claim, counters, fstab; the area takes no pages yet | Bad headers of each kind, images ours and foreign, other page size; area used twice; mounted or stacked device; no rights; a header made by Linux accepted | Nothing allocated or started without `swapon` |
| 4b | The writer: `rw_pages_owned`, virtio path, `swapd` for `MADV_PAGEOUT` | Write, read and hung-request errors in both directions; partition removed in use; swapoff with full memory, with EINTR, during a fork storm; mlocked pages stay; `swapd` with every allocation refused | MiB/s out and in by batch size, against Linux on the same disk |
| 5a | `mm::marks()`, single reclaimer with its fallback, init reads `/proc/leandros_swap`. The guard steps back only once 5c is in | Marks equal to today's with swap inactive; a stalled `swapd` does not stop cache reclaim; guard with and without the file | Cache-heavy load with swap off and on |
| 5b | Hands, background ageing, balance | Memory use of 2 × RAM with checksums, also with fork and threads; a KVM guest keeps running | Minor faults due to ageing; round time with 1000 processes; longest `busy` hold and fault latency with many threads; `COW_LOCK` contention; work set 1.5 × RAM against Linux |
| 5c | `swapd` in `wb`, `behind`, emergency drop, the guard's new rule | Frozen disk: bounded wait, then a kill; no sleep under `PICKING`; one victim per shortage; **with a graphical login**, since the guard runs only there; the hog runs in a child | Time to the kill; longest stall |
| 6 | cgroup files, limits, walk by group | Limit handled inside the group, neighbour untouched; small group on a large machine; rmdir with pages in swap, number used again at once; `swap.max` 0 | cgroup charge path, off and on |
| 7 | `claim`, `reserve`, `drop` for hibernation; before step 16 of `hibernate.md` | Failure at each point; munmap and exit while stopped; no slot lost | – |

Later, each on its own evidence: private file copies (the `written` bit must then stay set for an entry), tmpfs, memfd and shm (entries in the object's own `PageVec`, `mm/src/shmem.rs:182`), more areas with priorities, discard, CLEAN slots, a table from frame to slot, read-ahead. Read-ahead checks count > 0 and sets READING in *one* hold of LOCK, and runs when a frame is available above the reserve and `swapd` is not behind.

Step 3 comes before the disk on purpose: the hard part is that anonymous memory can be missing, and a store in memory makes those races fast and repeatable. A VM can show that everything works; ageing cost on aarch64, NVMe throughput and the 24 h trial need real machines.

**Benchmarks for the off cost** (both architectures, limit 2 %): fork with much memory, first touch and fault-around, exit and munmap of large mappings, exec, mprotect, parallel build. Each with `vm.swap=0` against the base; from step 4b on also with an area on but no pressure.

**Before the default can change**: 24 h of parallel build and browser on a guest with little memory, on both architectures, without a wrong byte or a hang.

## 16. Decisions for the user

1. **Should swapped memory be encrypted on the disk?** Without it, somebody who gets the disk can read what was swapped out. With it, swapping costs CPU time, on the Pi 4 much of it. Proposal: plain first, as Linux does; encryption later as an option.
2. **May swap turn itself on** when a swap partition is set up in fstab? Proposal: yes, but only after the 24 h trial has passed; off until then.
3. **Slow or kill?** When programs use far more memory than there is, swapping makes the whole machine crawl. Proposal: with a graphical login, end the largest program after about 10 s of that; on a server without one, stay slow and kill only when memory really runs out. Linux waits much longer.
4. **May the memory guard step back?** Today init ends the largest program when less than a tenth of memory is available. With swap on it would do so only when swap cannot keep up, or at about half of that. Proposal: yes, otherwise swap would never start on a desktop.
5. **One swap partition only at first?** Proposal: yes. Several partitions with priorities come later, and hibernation needs a single one anyway.
6. **Swap on SD cards (Pi)?** It wears the card and is slow, and the driver lacks a safe write path. Proposal: refused for now; later by hand only, never set up by the installer. Compressed swap in memory would fit the Pi better, as a later project.
7. **Use Linux's swap partition in dual boot?** The format is the same, and an image of either system is recognised and left alone. Proposal: only when the user chooses it.
8. **How large should the installer make the partition?** Proposal: 4 GiB, at most the size of RAM; if hibernation is wanted, the size of RAM.
9. **Memory of virtual machines stays in RAM**, because it is pinned. Making it swappable would be a project of its own. Proposal: accept.

## 17. Weakest points

- Kernel code that relies on a prefaulted page (section 9): the callers are listed, but several are still open, and the injection finds only paths that a test runs.
- Ageing by unmapping costs minor faults and, on x86_64, interrupts to other CPUs. All marks, gaps and the 10 s of `behind` are starting values; none is measured.
- A frame shared by many forks is freed only when the hand has passed all of them, and may be written once per user.
- A set that is only read but larger than RAM is written again on each cycle until CLEAN is used.
- Balance: mapped file pages cannot be reclaimed today, so anonymous memory carries more than its share.
- Driver allocations on the USB path are not verified; hence the refusal in section 8.
