# V4L2 memory-to-memory and Pi 5 HEVC decode

LeandrOS carries a Linux-style V4L2 memory-to-memory (m2m) framework and, on the Raspberry Pi 5, a hardware HEVC decoder exposed through it in the two ways Linux userspace expects: a **stateless** request-API node and a **stateful** node. This page describes the framework, the two nodes, what the userland above them (FFmpeg, Firefox) does and the knobs. The camera node (`/dev/video0`, UVC) is separate, see [PC hardware](../hardware/pc.md#webcam).

## Overview

| Piece | Where | Role |
|---|---|---|
| m2m core | [`kernel/src/v4l2/m2m.rs`](../../kernel/src/v4l2/m2m.rs) | Per-open OUTPUT and CAPTURE queues, buffer ioctls, the stateful decoder state machine, controls, events |
| buffers | [`kernel/src/v4l2/mem.rs`](../../kernel/src/v4l2/mem.rs) | MMAP, USERPTR and DMABUF buffers; `EXPBUF` exports the PRIME dma-buf |
| media controller | [`kernel/src/v4l2/media.rs`](../../kernel/src/v4l2/media.rs) | `/dev/mediaN`, `MEDIA_IOC_G_TOPOLOGY`, the request API (`MEDIA_IOC_REQUEST_ALLOC`, request fds) |
| stateless node | [`kernel/src/v4l2/hevc.rs`](../../kernel/src/v4l2/hevc.rs) | `/dev/video19` + `/dev/media2`, as Linux `rpi-hevc-dec` |
| stateful node | [`kernel/src/v4l2/hevc_stateful.rs`](../../kernel/src/v4l2/hevc_stateful.rs) | `/dev/video20`, for FFmpeg `hevc_v4l2m2m` and Firefox |
| decoder core | [`drivers/src/rpi_hevc/`](../../drivers/src/rpi_hevc/mod.rs) | Register map, job and command builder, SAND layout, the panic-free bitstream front end (`front.rs`, `lib/hevcparse`) |
| test codec | [`kernel/src/v4l2/vdectest.rs`](../../kernel/src/v4l2/vdectest.rs) | A synthetic decoder on `/dev/video10`..`13` (`vdec.test=1`) so the framework is testable on any machine |

## The framework

An open of a node is a context with an OUTPUT queue (coded data in) and a CAPTURE queue (frames out); both single-plane and `_MPLANE` buffer types work. A job runs when both queues have a buffer. The ioctl set follows Linux: `QUERYCAP`, `ENUM_FMT`, `G/S/TRY_FMT`, `REQBUFS`, `CREATE_BUFS`, `QUERYBUF`, `QBUF`, `DQBUF`, `PREPARE_BUF`, `EXPBUF`, `STREAMON/OFF`, extended controls (including dynamic arrays through `QUERY_EXT_CTRL`), `G/S_SELECTION` (CAPTURE `COMPOSE`), `QUERYMENU`, events and `G/S_PRIORITY`. Buffer memory can be MMAP (one contiguous DRM dumb object per buffer, so `EXPBUF` is the PRIME dma-buf and imports into v3d or virtio-gpu unchanged), USERPTR (a bounce copy at `QBUF`/`DQBUF`) or DMABUF import. `NV12M` (two memory planes) is supported on MPLANE types. `POLLPRI` reports events, and `select()` exception sets see them. `CREATE_BUFS` keeps the per-buffer length it was created with and `QUERYBUF` reports it (vb2 semantics). A CAPTURE `TRY_FMT` never returns a size smaller than the one requested.

**Stateful decoders** follow the kernel's dev-decoder rules: the first parsed header raises `SOURCE_CHANGE`, the client sets up CAPTURE, a `DECODER_CMD` stop drains (the last CAPTURE buffer carries `V4L2_BUF_FLAG_LAST`, then `DQBUF` fails with `EPIPE` and an EOS event arrives), a `STREAMOFF`/`STREAMON` of OUTPUT is a seek, and a resolution change raises `SOURCE_CHANGE` again. **Stateless decoders** take one OUTPUT buffer plus the request's controls per job, only through the request API: the client allocates a request from the media node, binds controls and buffers with `request_fd`, queues the request and waits for `POLLPRI`.

The framework is checked with `v4l2-compliance` (Alpine's `v4l-utils` are in the image) against the test codec, `v4l2-compliance -d /dev/video13` (suite `v4l2comp`): all but a few items pass on both architectures. `vdectest` checks every path and the Linux UAPI struct sizes, offsets and ioctl numbers (suite `vdec`). sysfs: `/sys/class/video4linux`, `/sys/class/media` and `/sys/dev/char/<major>:<minor>` exist for every registered node, and the libudev shim lists the HEVC video and media nodes.

## The Pi 5 HEVC decoder

Enable with `CONFIG_RPI_HEVC` (`drv-rpi-hevc`, depends on the Pi 5 board; default `n` in Kconfig, **`y` in `configs/rpi5_defconfig`**). The hardware is the BCM2712 HEVC block with its IOMMU; it reaches memory below 4 GiB, decodes 8-bit 4:2:0 only and writes frames in the **SAND128** column layout. Bring-up options on the kernel command line: `hevc.probe=1` (read-mostly register probe), `hevc.test` (a core self-test), `hevc.trace=1` (a log line per picture, off by default), and `hevc.v4l2=0` removes the V4L2 nodes.

### Stateless: `/dev/video19` + `/dev/media2`

Exposed exactly like Linux's `rpi-hevc-dec` (rpi-6.12.y): OUTPUT `V4L2_PIX_FMT_HEVC_SLICE` (`S265`), frame-based decoding with Annex-B start codes, and the `V4L2_CID_STATELESS_HEVC_*` controls (SPS, PPS, slice params, scaling matrix, decode params, decode mode, start code, entry-point offsets) bound to requests. CAPTURE is linear `NV12` or `NC12` (SAND128 columns; `bytesperline` is the luma rows per column, as rpivid does, and the luma height is reported); frames export as dma-bufs. Decoding completes on the decoder IRQ (SPI 98). This is the interface the Raspberry Pi FFmpeg fork's `hevc_v4l2request` hwaccel (`ffmpeg -hwaccel drm`) drives.

The core decodes into frames of its own and copies each one into the CAPTURE buffer. With **`hevc.zerocopy=1`** on the kernel command line (off by default; tried on a Pi 5) an `NC12` frame is decoded straight into its CAPTURE buffer and later pictures read their references there, as Linux does; that saves one frame copy per picture and one frame of memory per buffer. It applies to MMAP buffers that lie below 4 GiB (they are allocated there) and have at least 64 KiB behind the frame for a guard pattern; every other buffer is decoded the old way, and both kinds mix. If the guard of a CAPTURE buffer is damaged the frame gets `V4L2_BUF_FLAG_ERROR` and the session goes back to copying. After a hardware timeout the CAPTURE buffers are never freed, because the core may still write to them.

**Main10.** With **`hevc.main10=1`** (off by default; tried on a Pi 5 up to 2160p, every picture equal to the software decoder's) the stateless node decodes 10-bit 4:2:0 streams: once the client has set a 10-bit SPS, `ENUM_FMT` offers `NC30` (three samples per 32-bit word, 96 samples per 128-byte column) and nothing else, as Linux does. Without it a 10-bit stream finds no format of its depth and the client decodes in software. With **`hevc.main10=2`** the stateful node takes such streams, too: it announces them with `P010` as the only CAPTURE format (16-bit samples, the 10 bits at the top) and converts each frame as it does for `NV12`. The pictures are right (`v4l2-ctl` on a Pi 5), but FFmpeg's `hevc_v4l2m2m` crashes on them: its V4L2 wrapper sets the chroma pointer for `NV12`, `NV21` and `YUV420P` in one plane only, not for `P010`, whatever driver it talks to. So `=1` leaves the stateful node at 8 bits, and players there decode 10-bit video in software.

### Stateful: `/dev/video20`

OUTPUT `HEVC` (an Annex-B byte stream, any chunking), CAPTURE linear `NV12` (the SAND frame is converted per frame). This is what FFmpeg's `hevc_v4l2m2m` and Firefox's V4L2 probe need. The OUTPUT buffer size scales with the frame (4 to 16 MiB) and honours a larger client request. Up to **eight sessions** can be open; they share the one decoder picture by picture, and a ninth open fails with `EBUSY`. The frames of all sessions together take at most a quarter of the memory and never more than 1 GiB: beyond that, requesting CAPTURE buffers for a further stream fails with `ENOMEM`, and a picture for which a running stream finds no room comes out with `V4L2_BUF_FLAG_ERROR`. Anything outside what the hardware does (non-4:2:0, 10-bit without `hevc.main10=2`) is refused at format negotiation, so a client falls back to software decoding instead of getting corrupt frames. A hostile or damaged stream produces `V4L2_BUF_FLAG_ERROR`, never a fault: the parsing front end is panic-free, bounds-checked and fuzzed on the host.

Correctness was measured against software decoding with `framecrc`: the full clip set up to 2160p is bit-identical on the stateful node, and the stateless node matches software on the matrix of WPP, multiple slices, scaling lists and QP/deblock offsets.

**Buffer and selection details (December 2026).** `CREATE_BUFS` keeps, per buffer, the plane lengths it was created with and `QUERYBUF` reports them (vb2 semantics; `v4l2-compliance` `test-buffers`). The selection ioctls accept the single-plane `CAPTURE`/`OUTPUT` types on multi-plane nodes, because rpi-ffmpeg reads the stateful crop with `G_SELECTION` type `CAPTURE`.

## Userland

- **FFmpeg on aarch64** is the `rpi-ffmpeg9` APK from the public LeandrOS APK repository (`forain/leandros-apk`, repository `leandros`, signed index pinned by `ports/apk/keys`): FFmpeg 9.1 plus the Raspberry Pi patch set (DRM_PRIME `hevc_v4l2m2m`, the V4L2 Request HEVC hwaccel, SAND and `NV12_COL128`, the `unsand` filter). `ports/alpine/world.aarch64` lists `rpi-ffmpeg9-libs` (it provides and replaces the `ffmpeg-lib*` names, `libavcodec.so.63`) and `rpi-ffmpeg9-tools` (`/usr/bin/ffmpeg`, `ffprobe`). x86_64 keeps Alpine's stock FFmpeg. Try `ffmpeg -hwaccel drm -i clip.hevc -f null -` (stateless) or `ffmpeg -c:v hevc_v4l2m2m -i clip.hevc -f null -` (stateful).
- **Firefox** dlopens `libavcodec.so.62` or older for system FFmpeg, so Alpine's `ffmpeg8-libavcodec` (`.62`) is installed beside `.63` on both architectures; on x86_64 and the laptop that gives H.264 and VA-API decode. On the Pi, Firefox loads the fork's `.63` and plays HEVC through `hevc_v4l2m2m` on `/dev/video20` with its RDD process at about 2 % CPU (63 % in software).

### What the Pi 5 decodes in hardware

The BCM2712 has one video decoder, and it does HEVC only (the H.264 block of the Pi 4 is gone). LeandrOS drives it for 8-bit 4:2:0.

| Video | Decoded by | Where one meets it |
|---|---|---|
| HEVC Main (8-bit 4:2:0), up to 4096x4096 | hardware, `/dev/video19` or `/dev/video20` | MP4 (`hvc1`/`hev1`), MKV, MPEG-TS |
| HEVC Main10 and other profiles | CPU | HDR films, some phone cameras |
| H.264, VP8, VP9, AV1 | CPU | most web video; YouTube serves VP9, AV1 and H.264, never HEVC |

So Firefox shows hardware decode only for a site or file that offers HEVC in MP4 or MKV; a YouTube video always runs on the CPU, on every operating system. `about:support` → *Media* lists the codecs, and `about:processes` shows the load of the RDD process. A headless Firefox reports `Hw codec disabled by gfxVars` and decodes in software: check in a desktop session.

MP4 and MKV files give each packet a timestamp in display order while the packets come in decode order. The stateful node returns the OUTPUT buffer's timestamp with the frame it belongs to, in display order. An `ffmpeg` that dropped about half the frames of a clip with B-frames (149 of 295) had its own fault, in the fork's packet tracking; `rpi-ffmpeg9` has carried the fix (`leandros-v4l2-pts-reorder.patch`) since its release 2. To check: `ffmpeg -c:v hevc_v4l2m2m -i clip.mp4 -f framecrc -` must print as many frames as `ffmpeg -i clip.mp4 -f framecrc -`.

## Limitations

- Only 8-bit 4:2:0 HEVC is decoded in hardware; Main10 falls back to software (unless `hevc.main10=1`).
- Eight stateful sessions at a time (eight 1080p videos at once were tried on a Pi 5).
- After a decoder timeout the hardware may still write to memory, so the decoder stays off until a reboot and the buffers of that job are never reused. There is no way to end a job from outside: Linux's driver and device tree know neither a reset line nor a power domain for this block, and switching its firmware clock off for 10 ms and on again only pauses it (on a Pi 5 every register kept its value). `hevc.reset=1` on the kernel command line therefore waits up to 2 s more and goes on only when the job ended after all: the status bit of its phase was set at the timeout and is clear now, its completion was signalled, none of the job's buffers changes in the next 100 ms, and the guards are intact, also the one behind a CAPTURE buffer it decoded into. A job that never ends still switches the decoder off, and so does the fourth timeout without a decoded picture between them. Off by default until tried on a board. To try it: `hevc.reset=3 hevc.test=stress` gives up the first job that is still running in phase 1, `hevc.reset=4` in phase 2. The log must say `[hevc] timeout: ... the job ended` and `no writes afterwards`, that clip fails and the later ones match (`[hevc] test done: 5 clips match, 1 had a timeout`). A kexec after a job was given up is refused with `EBUSY` before anything is shut down (`[kexec] refused: hevc-job may still write to memory`): restart the board through the firmware instead, which resets the block. A restart or power-off still works and logs `FAILED: hevc`.
- The Pi can only be tested on hardware; QEMU runs the framework through `vdectest`, `camtest` and `v4l2-compliance`, and the QEMU suites SKIP the HEVC hardware cases.
- mpv and VLC from Alpine link the stock `libavcodec.so.63` and do not use the Pi hwaccel.

## Code and tests

- [`kernel/src/v4l2/`](../../kernel/src/v4l2/mod.rs) (framework and nodes), [`drivers/src/rpi_hevc/`](../../drivers/src/rpi_hevc/mod.rs) (core), `lib/hevcparse` (parser), host tests in [`drivers/hevc-tests`](../../drivers/hevc-tests).
- [`userland/hevcstatelesstest`](../../userland/hevcstatelesstest/src/main.rs) — a v4l2-request client that decodes intra/P/B clips on `/dev/video19` in NV12 and NC12 and compares with FFmpeg's output (Pi only). The V3D copies each frame right after its `DQBUF`, too: a frame that is still in the CPU caches fails as `the GPU sees stale lines in the frames`.
- [`userland/vdectest`](../../userland/vdectest), [`userland/camtest`](../../userland/camtest) — the framework and camera paths (suite `vdec`); suite `v4l2comp`; suite `ffreq` checks the FFmpeg build has the V4L2 hwaccels.

## See also

- [Raspberry Pi 5](../hardware/raspberry-pi-5.md) — the board.
- [pi-kms.md](pi-kms.md) — the display side of the same chip.
- [drm-kms.md](drm-kms.md#prime-and-dmabuf) — PRIME, which the exported decoder frames use.
