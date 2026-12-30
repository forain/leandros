# Profiling

The guest has no `perf`. Every CPU's timer tick records the interrupted PC, and a host script turns a capture into symbols. This page also holds the canvas benchmark and the control build that tells slower code from code that only moved.

## pcsample and pcprof

The tick handler records the interrupted PC on every CPU (`sched/src/pcsample.rs`, always on, about 100 Hz per CPU). `/proc/pcsample` returns the samples taken since the previous read, one per line: `cpu tgid pid sc mode pc` (mode `u` user, `k` kernel, `i` idle; `sc` is the syscall number or 4095). Kernel time is under-sampled because syscalls run with interrupts masked: use `/proc/sysstat` for the split between user and kernel ([debugging](debugging.md#procfs-counters)) and pcsample for where user time goes.

`scripts/pcprof.py` symbolises a capture on the host from the binaries of the build output (any directory that mirrors the guest root) and the `/proc/<pid>/maps` captured at the same time:

```sh
# in the guest (serial root shell, or ffsession.py --post "..."):
cat /proc/pcsample >/dev/null; sleep 15; cat /proc/pcsample > /tmp/pcs.txt
for p in $(ls /proc); do [ -r /proc/$p/maps ] && { echo "=== MAPS $p"; cat /proc/$p/maps; }; done >> /tmp/pcs.txt
cat /tmp/pcs.txt
# on the host:
scripts/pcprof.py post.txt --root <guest root copy> --tgid <pid> --bucket 0x1000 --disasm 4
```

It prints samples per thread and mode, per mapped file, the hottest symbols and addresses, and the hottest blocks of N bytes. Stripped binaries (Alpine's `libxul.so`) have no symbols: use `--bucket` to find the hot function and `--disasm` to identify it from its instructions. The samples are leaf PCs; there is no stack unwinding.

For kernel time, boot with `sched.prof=1` and read `/proc/lockstat` ([perf notes](perf/README.md)).

## Canvas-2D benchmark

`.claude/skills/run-leandros/canvasperf.html` draws 1500 gradient arcs and 40 text lines at 1900x1000 per `requestAnimationFrame` and logs `CANVASPERF fps=N` each second:

```sh
D=.claude/skills/run-leandros
python3 $D/ffsession.py <arch> <tag> --put $D/canvasperf.html:/tmp/canvasperf.html,$D/canvasperf-post.sh:/tmp/canvasperf-post.sh \
  --url file:///tmp/canvasperf.html --prefs 'devtools.console.stdout.content=true' --post "sh /tmp/canvasperf-post.sh"
```

The FPS lines land in `ff.log` and in `post.txt`; average the last eight samples on the host. An x86-64 KVM guest with virgl ran at about 7.5 fps in December 2026.

## Slower code, or only code that lies elsewhere

A change moves every function behind it. A hot loop that then crosses a cache or fetch line can be some percent slower or faster although nobody touched it, and in opposite directions on different processors. `scripts/speed-control.py` makes the control that tells the two apart: the base's code, linked so that each function lies where the new kernel has it.

```
python3 scripts/speed-control.py x86_64 <base kernel> <new kernel> <checkout of the base>   # rewrites its linkers/x86_64.ld
# build that checkout as usual, then measure it against the new kernel
python3 scripts/speed-control.py --check <base kernel> <new kernel> <control kernel>
```

The kernels are the unstripped files `target/final-<arch>/kernel`. What the new kernel loses to the base but not to the control comes from where the code lies. The functions of `linkers/hot-order.txt` stay in front of the kernel's assembly, as in the new kernel; code without an address in the new kernel follows the last function, and `.rodata`, `.data` and `.bss` lie behind all of the code, moved by whole 2 MiB. A function is found again when its crate has another hash. All three kernels must be built on the same kind of host. Only the kernel of the disk image is placed, not the direct-boot kernel. The rewritten linker script is thrown away and never merged.
