# Profiling user code in the guest (pcsample + pcprof)

The guest has no `perf`. Instead every CPU's timer tick records the interrupted PC
(`sched/src/pcsample.rs`, always on, ~100 Hz per CPU) and `/proc/pcsample` returns the
samples taken since the previous read: `cpu tgid pid sc mode pc` (mode `u` user, `k` kernel,
`i` idle, `sc` = syscall number or 4095). Kernel time is under-sampled (syscalls run with IRQs
masked): use `/proc/sysstat` for the user/kernel split and pcsample for where user time goes.

`scripts/pcprof.py` symbolises a capture on the host from the binaries in the build output
(any directory that mirrors the guest root) and the `/proc/<pid>/maps` captured at
the same time:

```sh
# in the guest (serial root shell, or ffsession.py --post "..."):
cat /proc/pcsample >/dev/null; sleep 15; cat /proc/pcsample > /tmp/pcs.txt
for p in $(ls /proc); do [ -r /proc/$p/maps ] && { echo "=== MAPS $p"; cat /proc/$p/maps; }; done >> /tmp/pcs.txt
cat /tmp/pcs.txt
# on the host:
scripts/pcprof.py post.txt --root <guest root copy> --tgid <content pid> --bucket 0x1000 --disasm 4
```

It prints samples per thread and mode, per mapped file, the hottest symbols and addresses and
the hottest N-byte blocks. Stripped binaries (Alpine's `libxul.so`) have no symbols, so use
`--bucket` to find the hot function and `--disasm`/`objdump -d` to identify it from its
instructions (xmm = SSE, ymm = AVX2, NEON, scalar). No stack unwinding: the samples are leaf PCs.

## Canvas-2D benchmark

`.claude/skills/run-leandros/canvasperf.html`: 1500 gradient arcs + 40 text lines at 1900x1000
per `requestAnimationFrame`, `console.log("CANVASPERF fps=N")` each second. Run it with
`ffsession.py <arch> <tag> --put .claude/skills/run-leandros/canvasperf.html:/tmp/canvasperf.html,.claude/skills/run-leandros/canvasperf-post.sh:/tmp/canvasperf-post.sh
--url file:///tmp/canvasperf.html --prefs 'devtools.console.stdout.content=true' --post "sh /tmp/canvasperf-post.sh"`;
the FPS lines land in `ff.log`, and `canvasperf-post.sh` writes them to `/tmp/canvasperf.txt` in the guest
and prints them, so they are in `post.txt` (the guest has no sed/awk: average the last 8 samples on the host).
x86_64 KVM guest, virgl, 2026-12-03 (lane conwriters): ~7.5 fps steady (7.1-7.9; 3-6.5 in the first 5 s).

## Slower code, or only code that lies elsewhere

A change moves every function behind it. A hot loop that then crosses a cache or fetch line can be some percent slower or
faster although nobody touched it, and in opposite directions on different processors. `scripts/speed-control.py` makes the
control that tells the two apart: the base's code, linked so that each function lies where the new kernel has it.

```
python3 scripts/speed-control.py x86_64 <base kernel> <new kernel> <checkout of the base>   # rewrites its linkers/x86_64.ld
# build that checkout as usual, then measure it against the new kernel
python3 scripts/speed-control.py --check <base kernel> <new kernel> <control kernel>
```

The functions of `linkers/hot-order.txt` stay in front of the kernel's assembly, as in the new kernel. Code without an
address in the new kernel follows the last function, and `.rodata`, `.data` and `.bss` lie behind it, moved by whole 2 MiB.

The kernels are the unstripped files `target/final-<arch>/kernel`. What the new kernel loses to the base but not to the
control comes from where the code lies. All three must be built on the same kind of host. Only the kernel of the disk image is
placed, not the direct-boot kernel. The rewritten linker script is thrown away and never merged.
