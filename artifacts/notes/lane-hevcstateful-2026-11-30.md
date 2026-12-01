# lane hevcstateful (2026-11-30): stateful V4L2 HEVC decoder on the Pi 5

Branch lane/hevcstateful (= lane/v4l2m2m + lane/hevccore + this lane). Node /dev/video19 `rpi-hevc-dec`.

Layout
- drivers/src/rpi_hevc/front.rs: pure core (Annex-B chunks -> parameter sets -> slice headers -> DPB -> job plan -> output
  events, de-SAND). Backend trait for the hardware. Built on the host by the fuzz harness through `#[path]`.
- kernel/src/v4l2/hevc_stateful.rs: the node, the hardware backend (frames, scratch buffers, polled decode), sessions.
- kernel/src/v4l2/m2m.rs: `StreamDec` hook + `schedule_stream` (decoupled output, drain, resolution change, seek).
- vdec-test node /dev/video12 + vdectest `test_stream` cover `schedule_stream` in QEMU on both arches.

Pi results (first Pi, kexec trial, Alpine ffmpeg 9.1 `hevc_v4l2m2m`, `-fflags +genpts -fps_mode passthrough -f framecrc -`)
- intra / ipp / bpyr (208x120): 10/10 frames, adler column identical to the software crc files.
- 1080p30 x265 (300 frames, 10 s): 300/300 identical (software NV12 framecrc made on the host).
- speed: 300 frames 1080p in 1.6 s (about 188 fps), utime 0.05 s, stime 1.65 s: the wait for the hardware polls inside the
  kernel (one core busy). IRQ completion + a worker thread is the fix.
- Firefox's own probe: `/usr/lib/firefox/gfxtest v4l2 -d /dev/video19` -> V4L2_SUPPORTED TRUE, capture NV12, output HEVC.
- Not done: Firefox playing a file with hardware decode (blocked by the libavcodec .so.62 vs Alpine .63 issue, lane ffavc62;
  a headless run logged `Hw codec disabled by gfxVars`), DMA40 de-SAND (CPU copy today), software CPU baseline (Alpine
  `ffmpeg -c:v hevc` SEGVs at 1080p on the Pi: data abort FAR 0x34ec, with or without asm/threads).
- ffmpeg CLI cannot do a mid-stream resolution change with any v4l2m2m driver (full reinit, no resend); the kernel side is
  checked by vdectest `test_stream` with the fake streaming node instead.

Incident: the first kernel (PU/coeff scratch sized as job::pu_coeff_sizes) was followed by a corrupt /usr/bin/ffmpeg on the Pi
root (sha1 differed from the apk db, SIGILL on start). Reinstalled with apk. Decoder DMA overflowing a scratch buffer is the
prime suspect; scratch is now 4x PU / 2x coeff with a canary in the last 64 bytes checked after every decode ([hevcsf] log
line on a hit or a failed run); none seen in the final runs (4 clips, 330 pictures). pu_coeff_sizes needs a second look.

Security notes for the in-kernel parser path
- front.rs and hevc_stateful.rs deny clippy indexing_slicing/unwrap/expect/panic; hevcparse is forbid(unsafe_code).
- Caps: pictures 4096x4096, 600 slices and 24 MiB per picture, 24 MiB carried bytes, 20000 NALs per chunk, 48 queued frames,
  64 timestamps remembered, 2 sessions. A hostile stream gives V4L2_BUF_FLAG_ERROR (OUTPUT) or ERROR frames (CAPTURE).
- Fuzz: `cargo build --release -p hevcparse --example fuzz` (see lib/hevcparse/README.md); drives the sequencer and the front
  in random chunking, with seeks, drains, failing hardware and source changes. >= 11 min, 0 panics.
