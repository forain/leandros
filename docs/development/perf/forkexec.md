# Process start

This page records what `fork`, `vfork`, `posix_spawn` and `exec` cost in a guest and how to measure them. The last measurement is from 2026-12-12; a comparison with Linux on a quiet machine is still owed (see [Performance notes](README.md#measurements-still-to-take)).

## How to measure

The benchmark is `scripts/forkexec/forkbench.c`. It runs inside the guest and prints one line for each case.

```bash
scripts/forkexec/build.sh /tmp/forkexec-bin        # host: fb-static, fb-dyn, fb-big (zig cc, x86_64 musl)
# copy the three files and the static ec2bench into the guest, then in the guest:
sh run-guest.sh <dir> [N_EXEC] [N_FORK]            # defaults 3000 and 20000
```

`run-guest.sh` copies the programs to `/tmp` (tmpfs) and `/root/fb` (the f2fs root) and runs every case from both. Take the median of three boots.

| Program | What it is |
|---|---|
| `fb-static` | 39 KiB static musl binary |
| `fb-dyn` | 5 KiB dynamic binary; the loader comes from the f2fs root |
| `fb-big` | 2 MiB static binary that touches every page of its read-only data |
| `ec2bench` | the 1.7 MiB static benchmark binary of perfab, run as `nop` |

For the time between the steps of one `fork` or `exec`, boot with `sched.prof=1`, read `/proc/lockstat` before and after a run, and give both files to `scripts/forkexec/stampdiff.py before.txt after.txt [N]`. It prints the `prof_stamp` pairs; the points are named `fk_*` (fork), `ex_*` (exec) and `ra_*` (exit).

perfab has the same paths as rows against Linux: `scripts/perfab/perfab.sh --groups micro --cases "fork forkx" --reps 5 all` (`fork_exit_wait`, `fork_exec_wait` and the `forkx` rows with a dynamic and a 2 MiB binary).

## Numbers

Measured 2026-12-12: x86_64 KVM guest with 2 pinned vCPUs, `sched.prof=1`, quiet host, median of 3 boots, µs for each operation.

| Case | from tmpfs | from f2fs |
|---|---:|---:|
| `fork` + exit + wait | 40.7 | |
| `vfork` + exit + wait | 26.7 | |
| `posix_spawn` of the tiny static binary | 62.4 | |
| `fork` + `exec` + wait, tiny static | 66.7 | 72.9 |
| `fork` + `exec` + wait, tiny dynamic | 108.2 | 104.0 |
| `fork` + `exec` + wait, 2 MiB static, all pages touched | 203.9 | 256.5 |
| `fork` + `exec` + wait, `ec2bench` | 72.1 | 91.1 |

For comparison, Linux did the perfab row `fork_exec_wait` (the `ec2bench` binary) in 73 µs on the same machine before these numbers were taken, when LeandrOS needed 174 µs.

## Where the time goes

- **Dynamic start-up** adds about 40 µs over a static binary, on f2fs and tmpfs alike. That is the loader's own work.
- **A large binary whose pages are all touched** pays for the faults of all its pages; this is the slowest case, and it is slower from f2fs than from tmpfs.
- **Exec from tmpfs** maps the read-only segments of the image lazily from the file's own pages (`AddressSpace::map_private_vmo_lazy`, `elf::load_lazy_vmo`) and copies only the writable segments. A read-only segment with a BSS tail, or one that is not aligned with the file's pages, makes the loader copy the whole image as before. Before this change an exec from tmpfs read the whole file into kernel memory and copied it page by page, so its cost grew with the size of the binary (179 µs for `ec2bench`).
- **`fork` itself**: the copy of the address space took 5.7 µs and the steps from the new task to its place on the run queue 2.9 µs when the stamps were last read.
