# fork / exec cost (lane forkmeasure, 2026-12-12)

> **Historical numbers** (2026-12-12). The method and `scripts/forkexec` still work; take new numbers before quoting any.

Goal: `fork_exec_wait` was 0.42x Linux in perfab (174 us vs 73 us). Method: in-guest microbench
`scripts/forkexec/forkbench.c` (variants built by `scripts/forkexec/build.sh`, driver `run-guest.sh`), x86_64 KVM guest
(2 vCPU, pinned, perfab `L` guest), `sched.prof=1`, median of 3 boots. Iterations: fork/vfork 20000, spawn/exec 3000
per cell (5 chunks, median chunk). Phase stamps: `scripts/forkexec/stampdiff.py` over two `/proc/lockstat` reads
(`prof_stamp` rows, labels `fk_*` / `ex_*`).

Variants: static = 39 KiB musl static, dyn = 5 KiB dynamic (ld-musl from f2fs root), big = 2 MiB static whose `nop`
touches every page of its rodata, ec2bench = the 1.7 MiB static perfab binary (`nop`). tmpfs = /tmp, f2fs = /root.

## Still to measure (since 2026-12-25)

On a quiet x86_64 machine and a quiet Pi 5, from the current main, about one hour each:

* process start against Linux: `scripts/perfab/perfab.sh --groups micro --cases "fork forkx futex ctxsw" --reps 5 all`
  (`fork_exit_wait`, `fork_exec_wait`, `futex_pingpong`), and the table below with `scripts/forkexec/run-guest.sh`;
* waking a thread through a pipe: `/bin/wakelat` on LeandrOS, five boots (rows `pipe*`, the `_pinned` ones apart; aim: a round
  trip under 20 us);
* CPUs that share no L2/L3: the same perfab line with `PERFAB_CPUS` naming two cores of one cache and then two of different
  caches. A Pi 5 has a private L2 for each core and one L3, so there the first and only pair is the answer.

A row needs work if it is slower than Linux on the same machine by more than the spread of its five runs.

## Before / after (us per operation, median of 3 boots, quiet host)

| case | before (main 47ab90da) | after (forkperf + lazy tmpfs exec) |
|---|---|---|
| fork + exit + wait | 57.2 | 40.7 |
| vfork + exit + wait | 40.4 | 26.7 |
| posix_spawn tiny static (tmpfs) | 106.4 | 62.4 |
| fork+exec+wait static tiny, tmpfs | 116.8 | 66.7 |
| fork+exec+wait dynamic tiny, tmpfs | 149.8 | 108.2 |
| fork+exec+wait 2 MiB static (all pages touched), tmpfs | 302.3 | 203.9 |
| fork+exec+wait ec2bench, tmpfs | 178.9 | 72.1 |
| fork+exec+wait static tiny, f2fs | 129.2 | 72.9 |
| fork+exec+wait dynamic tiny, f2fs | 156.0 | 104.0 |
| fork+exec+wait 2 MiB static, f2fs | 287.2 | 256.5 |
| fork+exec+wait ec2bench, f2fs | 127.4 | 91.1 |

## Where the time went (stamps, WIP kernel, ec2bench from tmpfs, 171 us)

* `op_out->ex_hdr` + `ex_hdr->op_in` = 31 us and `ex_as_new->ex_load` = 6.6 us: reading the whole 1.7 MiB image into a
  kernel Vec and copying it page by page into the new space. Tmpfs files (`VnodeKind::TmpFile`) were never eligible
  for the demand-paged exec path (only `MountedFile`), so they paid it on every exec, scaling with binary size
  (tiny static 117 us, ec2bench 179 us, same fork). With f2fs the same binary was 127 us.
* fork itself (static, quiet): `fk_as` (clone_as) 5.7 us, `fk_task->fk_enq` 2.9 us, rest ~3 us.
* `ra_rq->ra_close` 3.4-5.4 us (exit side), `ex_args->ex_stack` 2.6-4.2 us.
* Dynamic start-up (ld.so) adds ~40 us over a static binary (f2fs and tmpfs alike).
* The forkperf commits (ORPHANS scan skip, replace_address_space scan skip, top-page-only stack zeroing) account for
  fork 57 -> 41 us and the static-f2fs exec 129 -> 73 us.

## Change

`exec` of a tmpfs image maps its non-writable PT_LOADs lazily from the file's own (CoW private) VMO pages
(`AddressSpace::map_private_vmo_lazy`, `elf::load_lazy_vmo`), copies only the writable segments (.data/.bss), and falls
back to the eager loader when a read-only segment has a BSS tail or is not page-congruent. Test: `exectest` case 12.
