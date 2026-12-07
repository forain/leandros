# lockprof: kernel scaling measurements in a LeandrOS KVM guest

Lane lockprof (2026-12-06). Profile counters are opt-in: add `sched.prof=1` to the kernel command line,
then diff two reads of `/proc/lockstat` around a workload (`prof_fault`, `prof_sys`, `prof_mmlock`, `tlb` lines).

- `farmvm-start.sh SMP MEM`: boots the guest from `$LOCKPROF_VM` (boot image, two f2fs disks, a 180 GB f2fs disk with an Alpine chroot at `/big/sk`; ssh on 127.0.0.1:2242).
- `kb.sh JOBS TAG`: clean `cargo build` of the kernel inside the chroot (`/build/leandros` is the source), prints user/sys/real.
- `runb.sh JOBS TAG`: runs `kb.sh` with `/proc/lockstat` snapshots before/after, from outside the chroot.
- `stress.c`: `stress MODE N SECS`; modes mmthr (threads, one address space), mmproc (processes), forkexec, cow, futex, stat, filefault. Build it in the chroot: `gcc -O2 -o stress stress.c -lpthread`.
