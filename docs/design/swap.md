# Swap memory

Design, not code. Line numbers are those of main `c33ae71c6`. "Assumed" marks what was not measured or not verified in the source.

**Goal.** Anonymous memory that nobody uses goes to a swap partition, so that a machine short of memory slows down instead of killing a program. `vm.swap=1` turns it on (default off). Partitions only; the on-disk format is Linux SWAPSPACE2, unchanged.

## 1. Main choices

| Question | Choice |
|---|---|
| Where is the entry of a swapped page? | In the VMA's frame table (`VmaRegion::lazy_pages`), **not in the page table**. The hardware PTE is 0. |
| Slot state | One 64-bit atomic word per slot, allocated at `swapon`: frame, count, cgroup, flags. It is slot map, reference count and swap cache in one. |
| Mappings of an anonymous page | There is no reverse map (`sched/src/aswalk.rs:1`) and none is added. A clock hand walks address spaces. |
| Age | The front hand removes the PTE, a fault puts it back. The back hand takes pages whose PTE is still missing. |
| Who writes | One kernel thread, `swapd`, from preallocated memory. Everyone else waits for it, for a bounded time and with no lock held. |
| First version | Private anonymous memory only. tmpfs, memfd and shared memory follow. |

**Cost when off.** `vm.swap` is a static `AtomicBool` like the `mm.*` knobs. Nothing is allocated and no thread exists until the first `swapon`; without `vm.swap=1` that returns ENOSYS as today. What remains is a test of bit 0 on a value that the reader has already loaded, and one `usize` per VMA. The limit is 2 % on each benchmark of section 15; the target is no measurable difference.

## 2. Entry format

`lazy_pages[i]` is authoritative today: a page-aligned frame address, or 0 for "absent". PTEs are derived from it and may be missing (PROT_NONE, `drop_entries`, a half-done `mprotect`); the fault handler repairs them. The low 12 bits are always 0, so they can carry a tag:

```
frame:  [63:12] frame address            [11:0] 0
swap:   [63:44] 0  [43:12] slot offset   [11:4] 0  [3:1] area (0..7)  [0] 1
absent: 0
```

32 bits of offset are what the header's `last_page` can express. The format is private to the kernel and can change.

**Page tables.** On x86_64 and aarch64 a swapped page has PTE 0, the same as a page never touched. So:

- **No conflict with software bits.** Neither architecture uses any today (x86_64 9–11 and 52–62, `arch/x86_64/src/paging.rs:8-30`; aarch64 55–58), and swap adds none.
- **Guard pages** (`MAP_GUARD`), **lazy** and **COW** are properties of the VMA, not markers in a PTE or slot. A guard VMA holds no pages. A swapped page in a PROT_NONE VMA is still found, which a PTE encoding could not do here, since such a VMA has no PTEs.
- `arch_prune_user_tables` may still free empty tables, and `TableList`, which links unlinked tables through their first entry, stays correct.
- Stage 2 and the hardware walkers never see an entry. On x86_64 no non-present PTE carries address bits, so L1TF needs no inverted offsets.

The price: every reader of `lazy_pages` must know the tag (section 9), and the 8-byte table entry of a swapped page stays in memory (0.2 %).

**Typed access first.** `PageVec` stops handing out raw values: `slot(i) -> Slot::{Absent, Frame(phys), Swap(entry)}`; `get`, `present*`, `count_present` and `Index` report frames only; a new `entries*` reports both. `take_range`, `into_chunks` and `last_part` hand over `Slot`s, so the compiler finds their users. `set_run`, `try_split_off` and `clone` copy values and need no change. `lazy_count` and `rss` keep counting frames; `VmaRegion::swap_count` counts entries.

## 3. Slots

One area is one partition; at most 8. `swapon` allocates, for `last_page + 1` slots:

```
word: [31:0] frame number in the cache (0 = none)  [47:32] count  [57:48] cgroup
      [58] LOCK  [59] WRITING  [60] READING  [61] ONLY_COPY  [62] BAD  [63] 0
```

8 bytes per 4 KiB slot: 16 MiB for 8 GiB. The 10 cgroup bits match the frame tags (`mm/src/memcg.rs:34`). A free slot is word 0. Slot 0 (the header) and the header's bad pages are BAD from the start.

- **count** = table entries that name the slot, plus faults in progress on it. The cache is not counted.
- **Fork** copies the entry and adds 1 (`cow.rs:478,492`), as it does with `pageref` for a frame. At 65535 the fork fails with ENOMEM. A child that fails half-way gives its counts back through `release_contents`.
- **Release**: count to 0 drops the cached frame's reference and frees the slot, except under WRITING or READING: then whoever finishes the transfer does it.
- **Allocation** only by `swapd`: runs of up to 32 adjacent slots, next-fit, from a free bitmap with a per-area cursor; shorter runs when fragmented. Areas in order of priority, round robin among equals.
- **LOCK** is a bit spin lock with interrupts masked, held for a few instructions and never across anything that waits. Contexts that may interrupt a holder only try it.
- Waiters for READING or WRITING sleep on a fixed table of wait queues, hashed by slot.

**From frame to slot.** A frame shared after a fork should go to *one* slot when its second user is reached. `swapon` allocates `SLOT_OF`: `u32` per frame, 0.1 % of memory, valid while the frame is in the cache. This is an optimisation only: without a hit the page is written twice, which is correct.

## 4. Swap cache

The cache is the frame field of the word. The cache owns one `pageref` reference to its frame. The rule that keeps it coherent:

> **A frame in the cache is never writable anywhere.** The cache's reference makes `pageref::sharers` > 1, so it is mapped read-only and a write goes through `promote`, which copies.

Today only a VMA with `cow` set looks at the count (`pte_flags`, `vmm.rs:5792`), so **swap-out sets `region.cow`** on each VMA it takes a page from. `promote` then reuses a page with one owner in place.

There is therefore no dirty state. A cached frame is either also on disk (*clean*, can be dropped at any moment when the cache is its only owner) or marked ONLY_COPY (not yet written, or the write failed), and then never dropped while count > 0.

### Swap-out (`swapd`, one batch of up to 32 pages of one address space)

1. Allocate slots, *before* any address space is locked.
2. Take the address space's `busy` (`acquire_foreign_as`, checks `closed`). Choose pages (section 6).
3. `notify_range_invalidate` (KVM), clear the PTEs, start one flush ticket (`tlb_flush_range_start`), `flush_wait`. **Not answered in time: stop.** The table still names the frames, a fault repairs the PTEs, the slots go back.
4. Take `COW_LOCK`. For each page: still `!is_pinned`? If `SLOT_OF` names a slot, use that one. Set the word (frame, count, cgroup, WRITING, ONLY_COPY) and replace the table entry; set `region.cow`. The mapping's frame reference becomes the cache's; if the frame was already cached, it is released. Release `COW_LOCK`, then `busy`.
5. Write with no lock held. Done: clear WRITING and ONLY_COPY, wake, and drop the frame if the cache is its only owner (now the memory is free).

A frame still mapped by a fork relative stays in memory until the hand reaches that one too. Its content cannot change meanwhile (rule above).

### Swap-in

`plan_fault_in` (`mm/src/vmm.rs:2316`) sees `Slot::Swap` and returns a new `FaultPlan::Swap { entry, va, write, .. }`, **having added 1 to the count**, so the slot cannot be freed and reused. Then as with `FaultPlan::Read`:

1. Unlock the address space.
2. Cached: take a frame reference under LOCK. READING: wait. Else allocate a frame, set READING (lost the race: free it and wait), read, put it in the cache, wake.
3. Lock again. If the VMA at `va` still has *this entry*: put the frame into the table, drop the entry's count and the plan's count. The last user frees the slot, and the frame is then exclusively its own. Map writable only if `sharers` ≤ 1; else a write takes `promote` as usual.
4. If not (munmap, a sibling was faster): drop reference and count, return Handled; the access repeats.

Holding the plan's count excludes ABA: equal entry means equal content. Swap-in of a page still being written works at once from the cache. A major fault is counted only if the disk was read.

**Read-ahead**: up to 8 slots around the fault, only slots with count > 0 and the same cgroup, only while free memory is above the reserve plus the low mark; they go into the cache only. Off while less than a quarter of the last 64 were used.

## 5. Locks and races

Existing order (`mm/src/cow.rs`): address space `busy` → `COW_LOCK` → `pageref` locks. New leaves below them:

```
busy → COW_LOCK → pageref → slot LOCK
busy → COW_LOCK → free bitmap
SWAPON (sleeping: swapon, swapoff, hibernation) → RUN_QUEUE / busy (via aswalk) → …
```

- LOCK and the bitmap lock are never held together, nor while a frame is freed.
- `busy` is a spin flag whose holders never sleep (`sched/src/lib.rs:8918`). **No disk I/O, no slot wait and no frame allocation that may wait under `busy` or `COW_LOCK`.** Every swap I/O entry asserts `!lockwatch::as_busy_held_here()`.
- `SWAPON` is never taken by a fault or by `swapd`.

Entries change only under `busy` of their address space (or while nobody else can reach it: fork child, exec, exit). That settles most races:

| Against | Swap-out | Swap-in (between unlock and relock) |
|---|---|---|
| Fault | Serialised by `busy`; afterwards the fault finds the entry and the cached frame | Two faults: one reads, the other waits; the second finds a frame in the table |
| Write by a sibling thread | Impossible after step 3: PTE gone and flush answered *before* the entry is set | – |
| munmap, DONTNEED, brk, exit | They wait for `busy`, then drop the count; WRITING delays the slot's release | Entry gone: result dropped |
| exit | `closed` is checked under `busy` | The faulting thread is of the group; a killed one finishes the read (`killunwind::FaultMark`) |
| exec | New image is not listed until it is installed | The old space's entries go with it |
| fork | The parent is locked per step; each step copies frame or entry, whichever is there. The child is not listed before it is complete | The child has its own count; the parent's fault does not concern it |
| mprotect | PTE absent: only VMA flags change | Rights are read again at step 3 |
| mremap | The value moves with the slot | Looked up by `va`: not found, dropped; the access faults at the new place |
| madvise(DONTFORK, WIPEONFORK) | As for frames: not copied | – |
| Pin (DMA, KVM) | A pin needs `busy` of the same space, or finds the frame shared and copies it; `is_pinned` is checked again under `COW_LOCK` | `pin_user_page_inner` gives up → `prefault_user_page` → retry, as today |

**One thing a review must prove.** During a fork the parent's flush is deferred to `clone_as_finish`, so a sibling thread may still write through an old TLB entry to a frame that is already shared. This is safe for swap because step 3 flushes the parent itself and the child is not listed yet. Step 4 of section 15 adds a debug check that no cached frame has a writable PTE.

**TLB flushes**: one ticket per batch in step 3; one per batch for the front hand (section 6); none for swap-in (invalid → valid). On aarch64 the flush is a broadcast and the ticket is always empty.

## 6. Finding and ageing pages

`swapd` keeps a cursor (address-space id, address, generation). It lists processes as `sched::aswalk` does: one pid at a time, no allocation, no other lock held. A child missed during a fork is found on the next round.

Per address space, per 512-page chunk of each eligible VMA:

- **Front hand**: remove the PTEs of present pages, flush once. A page in use costs one minor fault, which repairs the PTE (`vmm.rs:2399`). On x86_64, a PTE with ACCESSED set only has the bit cleared (no flush, as Linux does); a PTE is removed when the bit is still clear on the next pass. This avoids most of those faults.
- **Back hand**, later: a page that is present in the table but has no PTE was not used. It is a candidate.

PTEs are read with a new range variant of `arch_leaf_pte` (`mm/src/paging.rs:82`), which today only sees kernel windows.

It works the same on both architectures. On aarch64 AF is always set by software (`arch/aarch64/src/paging.rs:277`) and the Pi 4's cores have no hardware AF, so a bit there would cost the same fault. The gap between the hands is a quarter of the resident anonymous pages, halved each time a round yields too little, down to zero.

The hands run only below the low mark or for `MADV_PAGEOUT`. With enough free memory nothing is scanned.

**Marks**: `swapd` wakes below `low = 2 × reserve_pages()` and stops at `high = 3 ×` (starting values, to be measured). **Balance** against the page cache: of each round's want, `swappiness / 200` comes from anonymous memory (default 60, so 30 %), the rest from `pagecache` and the shrinkers; if one side gives less than half of its share, the other takes over. 0 means swap only when the cache gives nothing.

**Never taken:**

| Page | How it is known |
|---|---|
| Pinned: DMA, io_uring, KVM guest memory (`kernel/src/kvm/memslot.rs:119-196`) | `pageref::is_pinned` |
| mlocked | New VMA flag. **Today mlock does nothing and records nothing** (`kernel/src/syscall.rs:3173`), so this is step 2, before any page moves |
| Shared: tmpfs, memfd, SysV and POSIX shm, vmo, MAP_SHARED | `private_anon()` false; step 8 |
| Private copies of file pages | Not `private_anon()`; step 7 (the `written` bit must then stay set for an entry) |
| Device ranges | `file_cap == usize::MAX` |
| MTE-tagged | `PageFlags::TAGGED`: tags have no place on disk |
| Eager VMAs | `!lazy`; `try_make_lazy` (`vmm.rs:5515`) converts them on the first visit if it has the memory |
| Kernel stacks, page tables, heap | Not in any VMA |

The write path needs no user process, since stacked devices are refused. Huge user pages do not exist (user mappings are 4 KiB). If they come, they are split before swap-out.

## 7. Writing without memory

Allocated at the first `swapon` and never freed: `swapd` with its stack, one batch descriptor (32 frames, slots, addresses), 32 bounce pages. Per area at `swapon`: words, bitmap. **`swapd` allocates nothing after that.** A failure-injection mode refuses every allocation by this thread to prove it.

| Device | Path | Allocation in it |
|---|---|---|
| NVMe | New `blkdev::rw_pages_owned(owner, …)`: `rw_pages` (`drivers/src/blkdev.rs:945`) refuses fenced ranges and takes no owner | None: stack request, PRP pages per queue (`nvme.rs:1839`) |
| virtio-blk | `raw_write_flags(.., Some(&owner))` (`blkdev.rs:1356`) from the bounce pages | None seen: buffers allocated at init |
| SD card (Pi) | **None yet**: the SD façade (`blkdev_sdhci.rs`) has no raw access, `raw_write_flags` does not know the card and `rw_pages` is `NoZc`. It needs an owner write path and a real fence first; until then `swapon` refuses it | To be checked with that path |
| USB storage | As virtio-blk | Disk layer: none seen. **xHCI: not verified** (assumed to need work). `swapon` refuses USB until it is |

Not used: `submit_batch`, `raw_write_batch`, `raw_read_batch` (they allocate `Vec`s).

**Deadlocks**

- *File systems*: never entered. Partitions only; swap files, loop devices (`kernel/src/loopdisk.rs`) and anything `stacked()` are refused with EINVAL.
- *Drivers*: `swapd` takes the disk's lock. A holder of that lock that allocates and waits for `swapd` would block it. Hence: kernel allocations made with a block-device lock held never wait for swap, and every wait for `swapd` is bounded (100 ms per step, 5 s in total, given up earlier when nothing was freed). The worst case is a late OOM kill, not a hang.
- *Reclaimers*: a task waits for `swapd` only where `on_fault_oom` runs today: no `busy`, no spin lock. For a holder of a sleeping lock others wait for (`current_klocks_awaited`) the wait is one step.
- *Reads* need one frame. It comes from `buddy_alloc_user` and its reserve rules; a refusal goes to the OOM policy as `Fault::Oom`. A killed task may go deeper (`dying_may_take`).
- *Suspend*: `swapd` parks before `blkdev::pm_freeze`.

**Hung request** (`BlkErr::Hung`: the device may still read the pages): the frames keep their reference and ONLY_COPY until `dma_epoch` moves on, the area takes no new pages, and `swapd` goes on with other areas.

## 8. Errors and swapoff

**Write error**: the frame stays in the cache as ONLY_COPY, so no data is lost; the slot becomes BAD when its count reaches 0. After 16 errors in a row the area takes no new pages (logged once).

**Read error**: the entry stays, nothing is cached, waiters are woken. The fault returns `Fault::Bus`: SIGBUS to the program that touched the page, EFAULT inside a system call. Others are not affected, and a later access tries again. A removed partition gives the same result; pages in the cache survive.

**swapoff** (interruptible)

1. The area takes no new pages; wait for `swapd`'s batch.
2. For each address space, for each entry of the area: read in as in section 4, install.
3. Repeat until all counts are 0. The slot counts decide, not the walk, so a child missed during a fork costs a round and nothing is lost. The same holds for faults in progress and, later, shm objects.
4. `fence_release`, free words and bitmap once no fault holds a count.

Not enough memory: ENOMEM, checked roughly beforehand (used slots against free plus reclaimable memory) and exactly during the walk, which allocates only above the reserve and never triggers a kill. After ENOMEM, EINTR or EIO the area works again as before.

**Power-off** does not run swapoff: nothing on the partition is needed any more.

## 9. Code that would misread an entry

"Frames" = right once `PageVec` reports frames only. "Change" = needs code. All in `mm/src/vmm.rs` unless named.

**Would free, map or copy an entry as if it were a frame (memory corruption):**

| Site | Change |
|---|---|
| 1376–1387 `release_contents` | Drop the count, also when the flush was not answered |
| 3457 `unmap_range_inner`; 3665, 3678 `drop_pages`; behind them `Gone::push`, `Deferred.free_pages` | Entries are released directly, never put on the frame lists. 3678 replaces the whole table: only if it holds no entries either |
| 2337, 2356 `plan_fault_in` | `FaultPlan::Swap` before the frame branch |
| 2614 fault-around (neighbour) | Frames |
| 2872 `is_shared_readonly_file_page`, 3007 `unshare_cow_page`, 3025 `page_ready` | An entry is "not ready" |
| 3863 `try_join` (also 3853–3858) | Move entries too; add up `swap_count` |
| 3253–3299 `try_split_at` | Values move unchanged; divide `swap_count` |
| 4085, 4105 `mremap_move` | Do not map entries; the move itself is right |
| 4854 `mprotect_pages`, 4723, 4731 `sync_new_exec` | Frames |
| 4199–4211 `zap_backing_by`, 4291 `wrprotect_if` | Frames (file and object pages only) |
| 4373 `virt_to_phys` | None for an entry |
| 4904–4914 `pin_user_block` | An entry is neither a base nor "untouched": answer No |
| 4952 `pin_user_page_inner` | Give up, so that the caller prefaults |
| 5477 `promote`, 5527 `try_make_lazy` | Only ever see frames; assert it |
| `mm/src/cow.rs:455-492` `clone_as_step`; 407–426 other VMAs | Entry: count + 1, no `map_page`, no `copy_if_pinned` |

**Would take a swapped page for an untouched one, or skip it (silent data loss, a false zero, or old data after MADV_DONTNEED):**

| Site | Change |
|---|---|
| 5736 `has_pages` as used at 3606, 3650 (zap), 5742 `walk_cost` | Count entries. At 3398 (`drop_entries`) and 4837 (`mprotect`) frames are enough |
| 3346 `unmap_tail` (`last_part`) | Count entries |
| 2618, 2654–2663 anonymous install; 4626 `store_hidden` | Install only over `Absent` |
| 4530 `load_no_access` (fills in zeros), 4585, 4592 `debug_store` | New `HiddenLoad::Swap`, fetched by `fetch_hidden` (`sched/src/lib.rs:12740`) |
| 5039 `next_resident`; `kernel/src/coredump.rs:90`, `:193` (skips a VMA with rss 0) | Report entries too; the dump reads them in |
| 2925 `is_absent_file_page` and the prefault walks that stop there (2968 ff., `sched/src/lib.rs:9116,9144`); 5078 `populate_step` | Stop at an entry, unlock, `prefault_user_page`, go on |
| File and object pages: 2228–2263, 2489–2533, 2595–2604, 2694–2834, 2850, 2862, 3730, 5635–5704 | `Absent` only. Matters from step 7 |

**Match on `FaultPlan`** (the compiler finds them): `sched/src/lib.rs:9214`, `:12726`, `:12848`; `user_page_fault` for callers under `busy`: returns "not now", the caller unlocks and prefaults.

**Kernel readers that hold `busy` and today never meet absent anonymous memory that was once written.** They must unlock, bring the page in, and repeat:

| Site | Today for an absent page |
|---|---|
| `kernel/src/aio.rs:148` (its comment: "no fault here reads a file"), `:224` | EAGAIN, or the ring is not recognised |
| `sched/src/lib.rs:7015,7024` `/proc/<pid>/cmdline`, `environ` | Empty or cut |
| `sched/src/lib.rs:12697,12708` `copy_to_task`, `copy_from_task`, `zero_task` | EFAULT |
| `sched/src/lib.rs:12797` `TraceeMem` | Goes on to a plan: right with the new variant |
| `kernel/src/syscall.rs:2363,2544,25137` frame-pointer walks | Stops early: acceptable |
| `sched/src/lib.rs:9527,9777,12676,12680` diagnostics under RUN_QUEUE or in an interrupt | "Not there": right, must not wait |
| `elf/src/lib.rs:288,506` | A new, unlisted space: cannot have entries |

**Kernel code that prefaults and then touches user memory with a spin lock held.** An anonymous page once touched never vanished; now it can between the two. A fault in a context that may not sleep must fail (`-EFAULT` to the retry loop), never sleep. To audit: every user of `prefault_user` and `prefault_user_ro` (`kernel/src/syscall.rs:995,1003`), `sched/src/uaccess.rs:615`, `sched/src/clone.rs:356`, `sched/src/signal.rs:1792`. The KVM callers (`memslot.rs:127`, `aarch64/mte.rs:145`) already retry; `init.rs:980` and `syscall.rs:9457` fill new spaces. **This is the largest open risk of the work**; step 4 finds such places with an injection that makes pages vanish.

**Counters**: 3151 `table_consistent`, 4333 `audit_frames`, 5801 `resident_pages`, 5823 `file_anon_split`, 5877 `mem_counters`, 5996–6014 `vma_census_from` (would call `pageref::get` on an entry): frames; swap reported beside them. `kernel/src/syscall.rs:4626` (`lazy_count`): right. `:7946` mincore: a swapped page is "not resident", as on Linux.

**Not affected**: futex keys (address or object), callers of `arch_leaf_pte` (kernel windows only), stage 2 (told by `notify_range_invalidate`). `/proc/<pid>/pagemap` does not exist.

## 10. OOM killer, cgroups, emergency reclaim

- **OOM killer** (`sched/src/oom.rs`, `step`): beside `wb::first`, before `pick`: wake `swapd`, wait as in section 7, retry while it frees something. Kill when no area has room, or two waits in a row freed fewer than 32 pages. `pick` scores rss + swap; killing also frees slots. Under thrashing the kill comes late: `swapd` counts pages read back within 1 s of being written, and when they exceed half of what it writes for 10 s, the wait is skipped.
- **Memory cgroups**: an entry's cgroup is in the slot word, taken from the frame's tag. `memory.swap.current/max/events`, plus `high` and `peak`, become real (`servers/vfs/src/cgroupfs.rs:112-135,475`); max defaults to "max". A group at `memory.swap.max` does not swap. In `memcg_step`, after the group's cache and before `EV_OOM`: `swapd` works on the group's processes, and pages tagged otherwise are skipped. Swap-in charges the *slot's* group, needing `memcg::alloc_for(cg, …)`. When a group is removed, its slots are re-tagged to the parent, so `node_idle` is not held up.
- **Emergency reclaim** (`mm/src/pagecache.rs:1743`; any context, any locks held): never writes. It may drop clean cached frames whose only owner is the cache: at most 128 words per call, LOCK by try only, no allocation. An ordinary shrinker does the same at leisure.
- The rule that user-driven allocations stay above `reserve_pages()` (`mm/src/buddy.rs:290`) is unchanged.

## 11. swapon, header, security

**Header** (page 0 of the partition): at 1024 version (1), `last_page`, `nr_badpages`, UUID, label; bad pages from 1536 (at most 637); `SWAPSPACE2` at 4086. `swapon` reads it once into kernel memory and checks that copy:

| Check | Error |
|---|---|
| CAP_SYS_ADMIN in the initial user namespace (as today, `syscall.rs:3296`) | EPERM |
| Block device; not stacked; not read-only | ENOTBLK, EINVAL, EROFS |
| Signature, version 1, `last_page` ≥ 1 and inside the partition, bad pages ≤ 637 and each in 1..=`last_page` | EINVAL |
| Any other signature, including every hibernation image (section 12) | EINVAL, with the reason in the log |
| Mounted, fenced, claimed, or already swap, also through the whole disk | EBUSY |
| More than 8 areas | EPERM (as Linux) |

A signature at another offset (16 or 64 KiB pages) is not found and thus refused; so is a byte-swapped header. The partition is claimed with `fence_owned` and against eject; nobody else can write it, raw writes by root included. **Swap never writes page 0.** Flags: priority; `SWAP_FLAG_DISCARD_ONCE` discards at `swapon`; per-page discard is accepted and ignored.

**Contents**

- Swapped pages are other processes' secrets in the clear on disk, also after power-off. Reading the raw partition needs what reading any disk needs; its node is `0660 root:disk` like every disk (`servers/vfs/src/devtmpfs.rs:125`). `swapon` warns when others may read it, as Linux does.
- A slot is read only through an entry, and an entry is created only by swap-out. No user value is ever interpreted as an entry. A slot's page is overwritten as a whole, never partly.
- `mlock` keeps its promise from step 2 on, with RLIMIT_MEMLOCK.
- **Encryption** (user decision, section 16): AES-XTS with a random key per boot, tweak = area and slot, in `swapd` between page and bounce page. The format on disk stays valid, since only slot contents differ. It does *not* exclude hibernation: the key is in memory, so it is in the image, and the resumed system can read its slots. But the image then holds the key, so the *image* needs protection of its own.
- A damaged or malicious slot can only damage the page's owner: contents are never trusted by the kernel.

## 12. Interface for hibernation

Follows section 3 of `docs/design/hibernate.md` and uses its names; the points about `swapd`, the write gate and several areas are not in that page yet. Swap implements it for an active area; with `vm.swap=0` hibernation brings a small version of its own.

```rust
/// By partition identity. Busy, NoHeader, ForeignImage, TooManyBad (> 600: the list would come too near to bytes 4054-4095).
fn claim(part: PartId) -> Result<ImageStore, StoreErr>;
impl ImageStore {
    fn free_slots(&self) -> u64;
    /// All or nothing. Stops swap-out, swap-in and slot release on every area, waits for I/O in progress, then lists free runs in `out`.
    fn reserve(&mut self, slots: u64, out: &mut ExtentTable) -> Result<(), StoreErr>;
    fn extent(&self, slot: u64) -> (u64, u64);                  // byte offset on the partition, length
    fn owner(&self) -> &FenceOwner;                             // the area's owner: raw writes go through this
}   // drop: swap runs again
/// For swapon, the installer and the resume code, which runs before any swapon.
pub fn header_state(page: &[u8; 4096]) -> Header; // Swap{uuid,last_page} | ImageOurs | ImageForeign | NotSwap
```

- **`reserve` changes no slot word.** Nothing can take a slot while swap is stopped, so a list of free runs is enough. The snapshot therefore shows them as free by itself, and neither a failure nor a resume has anything to clean up. Only the "stopped" flag is in the snapshot; `drop` clears it on both paths.
- **Between `claim` and `reserve` swap must work**, because hibernation frees memory by swapping out (its phase 7). So `swapd` is not frozen with the other kernel threads (phase 5), and the write gate (phase 6) must let through the owner of *every* active area, not only that of the image.
- **Slots in use belong to the sleeping system** and stay where they are: `used swap + image size ≤ area`. Cached frames and words are ordinary memory in the snapshot.
- **Page 0**: hibernation may change bytes 4054-4095 only, between `claim` and `drop` or in boot before `swapon`.
- **Several areas**: a resumed system needs all of them unchanged. `hibernate.md` has to cover the ones without the marker, for example by refusing hibernation while a second area is in use.
- **Signature ownership**: the 10 bytes at 4086 say who owns the partition. `SWAPSPACE2`: swap may use it. Anything else: swap must not touch it. Hibernation's marker is `LEANHIBER1`, unlike `S1SUSPEND`, `S2SUSPEND`, `ULSUSPEND` and `LINHIB0001`; Linux then refuses the partition for swap and does not try to resume from it. Only hibernation writes the marker, and it restores `SWAPSPACE2` *before* it uses the image, so that a failed resume never repeats. UUID, label and bad pages stay.
- **Resume** runs before `swapon` and before any mount, and writes nothing to the partition except page 0.
- **An image that is not resumed** (another kernel, a missing option) makes `swapon` fail. Discarding it is an explicit act of an administrator, for our own marker only, never automatic.
- `hibernated()` in `userland/leandros-install/src/shrink.rs:319` must learn the marker.

## 13. Counters and tools

| Where | What |
|---|---|
| `/proc/meminfo` (`servers/vfs/src/lib.rs:13697`) | SwapTotal, SwapFree real; new SwapCached |
| `/proc/swaps` (new), `sysinfo` (`kernel/src/syscall.rs:6905`) | Areas; totalswap, freeswap |
| `/proc/<pid>/status` VmSwap (`lib.rs:14730`), VmLck; smaps Swap, SwapPss, Locked (`procmem.rs:165`) | From `swap_count`; SwapPss divides by the slot's count |
| `/proc/vmstat` (`lib.rs:12902`) | pswpin, pswpout, swap_ra, swap_ra_hit, pgscan_anon, pgsteal_anon |
| `/proc/leandros_swap` | Batches, dropped for pin / flush / slot, errors, longest wait, words by state |
| `vm.swappiness` (`sysctl.rs:84`) | Writable, 0–200 |
| Tools | `mkswap` (writes the header, refuses a partition with other contents without `-f`, always refuses a hibernation image), `swapon -a/-s/-p`, `swapoff -a`; `init` handles fstab lines of type swap |

Slots used, `swap_count` and the words must agree; a test-only file compares them after every test.

## 14. Rejected alternatives

| Alternative | Why not |
|---|---|
| Entry in a non-present PTE, as Linux | PTEs are not authoritative here and may be missing at any time; both architectures need an encoding, x86_64 also the L1TF inversion; pruning, `TableList` and the "0 or present" assumption of `map_run`/`map_block` would change. The readers of `lazy_pages` would need the change all the same |
| A side table (map from page to slot) per VMA | Allocates during swap-out, and split, join, move and fork would have two things to keep in step |
| `anon_vma` or per-frame owner lists | Memory and time on each fork and fault with swap off too. The walk costs only under pressure |
| One owner hint per frame | Wrong after fork and mremap; the walk would be needed anyway |
| LRU lists | A list link per frame and a lock on each fault. Clock with "PTE missing" gives a second-chance order without either |
| Hardware access flag on aarch64 | Missing on the Pi 4; possible later as a prefilter, like ACCESSED on x86_64 |
| Swap-out by the task that needs memory | It may hold locks that the driver needs, on stacks of unknown depth |
| Keeping the slot after swap-in for a clean page | Saves a second write, but needs a dirty state and breaks the rule of section 4. Possible later if writes prove costly |
| Swap files | Block maps, holes, and recursion into file systems. Later, if at all |
| Own format on disk | Existing tools, installers and Linux could not use or recognise the partition |
| zram, zswap | Useful, but another feature. A compressed store could later take the place of `swapd`'s write |

## 15. Steps

Each step merges on its own, with `vm.swap` off by default. Steps 1 and 3 to 6 touch the memory core: a review of the code and a full run alone.

| # | Step | Tests | Measured |
|---|---|---|---|
| 1 | `PageVec` typed slots, `swap_count`; no entries exist yet | Unit tests for each `PageVec` operation with entries mixed in (split, join, move, take, clone; `failinj::PAGEVEC`) | Off cost, all benchmarks |
| 2 | mlock, mlock2, mlockall, MAP_LOCKED, munlock: VMA flag, RLIMIT_MEMLOCK, VmLck | Limits, fork (not inherited), split and join, exec, MCL_FUTURE; Linux as reference | mmap, fork |
| 3 | Slot words, bitmap, cache, `SLOT_OF`, as a module of its own with nobody using it | Unit tests, many threads: count, cache, LOCK, release during WRITING and READING; count at 65535; no slot lost | Bytes per slot; time per operation |
| 4 | `FaultPlan::Swap`, all sites of section 9, against a **test store in memory** (`vm.swap=test`): swap-out by `MADV_PAGEOUT` only, with a delay on reads; debug check "no cached frame is writable" | Each race of section 5 as a stress test with content checks; fork trees that share swapped pages; each site by name (core dump, ptrace, `/proc/<pid>/cmdline`, aio ring, PROT_NONE read, DONTNEED, pins, exit). Injection: pages vanish between prefault and use; a read error for one program; no memory for the frame; flush not answered | Off cost again |
| 5 | `swapon`, `swapoff`, header, `rw_pages_owned`, `swapd` writing for `MADV_PAGEOUT`; counters, tools | Bad headers of each kind; an area used twice; mounted or stacked device; no rights; partition removed in use; write, read and hung-request errors; swapoff with full memory, with EINTR, during a fork storm; a header made by Linux `mkswap` accepted, and Linux accepts ours | MiB/s out and in, against Linux on the same disk |
| 6 | Hands, marks, swappiness, direct waits, OOM hook, emergency drop, read-ahead | Memory use of 2 × RAM with checksums, also with fork and threads; `swapd` with every allocation refused; frozen disk: bounded wait, then a kill; the hog runs in a child; a KVM guest keeps running | Work set 1.5 × RAM against Linux; minor faults due to ageing; longest stall |
| 7 | cgroup files and limits; private file copies (`written`) | Group limit handled inside the group, neighbour untouched; rmdir with pages in swap; `swap.max` 0 | cgroup charge path, off and on |
| 8 | tmpfs, memfd, SysV and POSIX shm: entries in the object's own `PageVec` (`mm/src/shmem.rs:182`); after the tmpfs move is finished | Sealed files, holes, truncate during I/O; memory shared with graphics or video stays | memfdbench |
| 9 | Hibernation interface; installer partition | Slots reserved and freed on failure at each point; every foreign signature refused | – |

Step 4 comes before the disk on purpose: the hard part is that anonymous memory can be missing, and a store in memory makes those races fast and repeatable.

**Benchmarks for the off cost** (both architectures, limit 2 %): fork with much memory (`cow.rs` loop), first touch and fault-around, exit and munmap of large mappings, exec, mprotect, parallel build. Each with `vm.swap=0` against the base; then `vm.swap=1` with an area on but no pressure.

**Before the default can change**: 24 h of parallel build and browser on a guest with little memory, on both architectures, without a wrong byte or a hang.

## 16. Decisions for the user

1. **Plain or encrypted swap?** Proposal: plain in steps 5–8, as Linux does, then the per-boot key as an option. Encryption costs CPU time, on the Pi 4 much of it (no AES instructions).
2. **May swap be on by default** once the 24 h trial passes, whenever fstab names a partition? Until then: off.
3. **Swap on SD cards** (Pi): wears the card and is slow. It also needs a write path of its own first (section 7). Proposal: refused for now; later allowed by hand, never set up by the installer.
4. **Sharing Linux's swap partition** in dual boot: safe by format and signature. Proposal: only by explicit choice, never while it holds an image.
5. **Installer size**: small (proposal: 4 GiB, at most RAM) or enough for hibernation (`hibernate.md`: half of the RAM + 1 %, plus what is swapped out; proposal then: RAM size)?
6. **KVM guest memory** stays in RAM because it is pinned. Making it swappable would be a project of its own. Accept?
7. **Slow or kill?** Section 10 kills after about 10 s of thrashing. Linux waits much longer. Accept?

## 17. Weakest points

- Kernel code that relies on a prefaulted anonymous page (section 9): the list of callers is known, their safety is not.
- Ageing by unmapping costs minor faults and, on x86_64, interrupts to other CPUs. Its cost with many threads is assumed acceptable, not measured.
- Walking all address spaces is slow with thousands of processes; a frame shared by many forks is freed only when the hand has passed all of them.
- One writer with batches of 128 KiB may not use a fast NVMe disk fully (assumed enough).
- Driver allocations on the USB path are not verified; hence the refusal in section 7.
