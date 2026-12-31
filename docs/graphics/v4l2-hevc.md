# V4L2 memory-to-memory and Pi 5 HEVC decoding

LeandrOS has a Linux-compatible V4L2 memory-to-memory framework and, on the Raspberry Pi 5, a hardware HEVC decoder behind it, as a stateless node (request API) and as a stateful node. FFmpeg and Firefox use them unmodified. 8-bit HEVC is decoded by default; 10-bit is an option. The camera node (`/dev/video0`) is described in [Laptop](../hardware/laptop.md#webcam).

| Part | Place | Role |
|---|---|---|
| m2m core | [`kernel/src/v4l2/m2m.rs`](../../kernel/src/v4l2/m2m.rs) | Queues per open, buffer ioctls, the stateful state machine, controls, events |
| Buffers | [`kernel/src/v4l2/mem.rs`](../../kernel/src/v4l2/mem.rs) | MMAP, USERPTR and DMABUF buffers; `EXPBUF` |
| Media controller | [`kernel/src/v4l2/media.rs`](../../kernel/src/v4l2/media.rs) | `/dev/mediaN`, topology, the request API |
| Stateless node | [`kernel/src/v4l2/hevc.rs`](../../kernel/src/v4l2/hevc.rs) | `/dev/video19` and `/dev/media2`, as Linux's `rpi-hevc-dec` |
| Stateful node | [`kernel/src/v4l2/hevc_stateful.rs`](../../kernel/src/v4l2/hevc_stateful.rs) | `/dev/video20` |
| Decoder core | [`drivers/src/rpi_hevc/`](../../drivers/src/rpi_hevc/mod.rs), `lib/hevcparse` | Registers, jobs, the SAND layout, the bitstream parser |
| Test codec | [`kernel/src/v4l2/vdectest.rs`](../../kernel/src/v4l2/vdectest.rs) | A synthetic decoder on `/dev/video10` to `13` with `vdec.test=1` |

## The framework

An open of a node is a context with an OUTPUT queue (coded data in) and a CAPTURE queue (frames out), in the single-plane or the `_MPLANE` buffer types. A job runs when both queues have a buffer.

| Area | Supported |
|---|---|
| Ioctls | `QUERYCAP`, `ENUM_FMT`, `G/S/TRY_FMT`, `REQBUFS`, `CREATE_BUFS`, `QUERYBUF`, `QBUF`, `DQBUF`, `PREPARE_BUF`, `EXPBUF`, `STREAMON/OFF`, extended controls (with dynamic arrays), `G/S_SELECTION`, `QUERYMENU`, events, `G/S_PRIORITY`, `DECODER_CMD` |
| Buffer memory | MMAP (one contiguous DRM dumb buffer each, so `EXPBUF` gives a PRIME dma-buf that v3d and virtio-gpu import), USERPTR (copied at `QBUF` and `DQBUF`), DMABUF |
| Formats | `NV12M` (two memory planes) on the multi-plane types |
| Events | `POLLPRI`, also in the exception set of `select()` |
| sysfs | `/sys/class/video4linux`, `/sys/class/media`, `/sys/dev/char/<major>:<minor>`; the libudev shim lists the nodes |

A stateful decoder follows Linux's decoder rules: the first header raises `SOURCE_CHANGE`; a `DECODER_CMD` stop drains (the last buffer has `V4L2_BUF_FLAG_LAST`, then `DQBUF` is `EPIPE` and an EOS event comes); `STREAMOFF` and `STREAMON` of OUTPUT is a seek; a change of resolution raises `SOURCE_CHANGE` again.

A stateless decoder takes one OUTPUT buffer and the controls of a request per job: the client allocates a request from the media node, binds controls and buffers to it with `request_fd`, queues it and waits for `POLLPRI`.

## The Pi 5 HEVC decoder

The BCM2712 has one video decoder, for HEVC only, with its own IOMMU. It reaches memory below 4 GiB, decodes 4:2:0 and writes frames in the SAND128 column layout. The driver is built with `CONFIG_RPI_HEVC` (`y` in `configs/rpi5_defconfig`, otherwise `n`).

### Kernel command-line options

| Option | Default | Effect |
|---|---|---|
| `hevc.v4l2=0` | 1 | No V4L2 nodes |
| `hevc.main10=1` | off | 10-bit streams on the stateless node (`NC30`) |
| `hevc.main10=2` | off | Also on the stateful node (`P010`) |
| `hevc.zerocopy=1` | off | The stateless node decodes `NC12` straight into the CAPTURE buffer |
| `hevc.reset=1` | off | Go on after a timeout if the job has ended by itself; see [Timeouts](#timeouts) |
| `hevc.trace=1` | off | A log line per picture |
| `hevc.probe=1`, `hevc.test` | | Register probe and self-test of the core |

### What is decoded in hardware

| Video | Decoded by |
|---|---|
| HEVC Main (8-bit 4:2:0), up to 4096×4096 | Hardware |
| HEVC Main10 | Hardware with `hevc.main10`, otherwise the CPU |
| Other HEVC profiles, H.264, VP8, VP9, AV1 | The CPU |

Web video is mostly VP9, AV1 and H.264 (YouTube never serves HEVC), so Firefox shows hardware decoding only for a site or file that offers HEVC in MP4 or MKV.

### Stateless: `/dev/video19` and `/dev/media2`

The node looks like Linux's `rpi-hevc-dec`. OUTPUT is `V4L2_PIX_FMT_HEVC_SLICE` (`S265`), one frame per request with Annex-B start codes, and the `V4L2_CID_STATELESS_HEVC_*` controls. The decode parameters are checked against H.265 before the hardware gets them. CAPTURE is linear `NV12` or `NC12` (SAND128 columns; `bytesperline` is the luma rows per column). The Raspberry Pi FFmpeg fork's `hevc_v4l2request` hwaccel (`ffmpeg -hwaccel drm`) uses this node.

- The core decodes into frames of its own and copies each into the CAPTURE buffer. With `hevc.zerocopy=1` an `NC12` frame is decoded into its CAPTURE buffer and later pictures read their references there. That holds for MMAP buffers below 4 GiB with at least 64 KiB behind the frame for a guard pattern; other buffers are decoded by copy. A damaged guard gives the frame `V4L2_BUF_FLAG_ERROR` and the session goes back to copying.
- With `hevc.main10`, once the client has set a 10-bit SPS, `ENUM_FMT` offers only `NC30` (three samples per 32-bit word), as Linux does. Without the option a 10-bit stream finds no format and the client decodes in software.

### Stateful: `/dev/video20`

OUTPUT is `HEVC` (an Annex-B byte stream in any chunking), CAPTURE is linear `NV12`, converted from the SAND frame. FFmpeg's `hevc_v4l2m2m` and Firefox use this node.

- Up to eight sessions share the decoder picture by picture; a ninth open is `EBUSY`.
- The frames of all sessions take at most a quarter of memory and at most 1 GiB. Beyond that, requesting CAPTURE buffers is `ENOMEM`, and a picture without room comes out with `V4L2_BUF_FLAG_ERROR`.
- The OUTPUT buffer size follows the frame size (4 to 16 MiB), or a larger request of the client.
- A stream the hardware cannot decode is refused when the format is negotiated, so the client falls back to software.
- A damaged or hostile stream gives `V4L2_BUF_FLAG_ERROR`, never a fault: the parser is bounds-checked and fuzzed on the host.
- A frame carries the timestamp of the OUTPUT buffer it was decoded from, in display order.
- With `hevc.main10=2`, 10-bit streams are offered with `P010` as the only CAPTURE format. The pictures are right, but FFmpeg's `hevc_v4l2m2m` crashes on `P010` with any driver, which is why `=1` leaves this node at 8 bits.

### Timeouts

After a decoder timeout the hardware may still write to memory, and nothing can end a job from outside: the block has no reset line and no power domain. So the decoder stays off until a reboot, and the buffers of that job are never reused or freed.

With `hevc.reset=1` the driver waits up to 2 s more and goes on if the job has ended by itself: its status bit is clear, its completion was signalled, none of its buffers changes during the next 100 ms, and the guards are intact. A job that never ends, or a fourth timeout without a decoded picture in between, switches the decoder off. `hevc.reset=3` and `=4` with `hevc.test=stress` give up a running job in phase 1 or 2, to test this.

A kexec after a job was given up is refused with `EBUSY` (`[kexec] refused: hevc-job may still write to memory`). Restart through the firmware, which resets the block.

## Userland

- **FFmpeg on aarch64** is the `rpi-ffmpeg9` package from the LeandrOS APK repository (`forain/leandros-apk`): FFmpeg 9.1 with the Raspberry Pi patches (`hevc_v4l2m2m` with DRM PRIME, the V4L2 request hwaccel, the SAND formats, the `unsand` filter) and `leandros-v4l2-pts-reorder.patch`, which keeps every frame of a stream with B-frames. `ports/alpine/world.aarch64` lists `rpi-ffmpeg9-libs` (`libavcodec.so.63`) and `rpi-ffmpeg9-tools`. x86_64 has Alpine's FFmpeg.
- **Firefox** loads `libavcodec.so.62` or older from the system, so Alpine's `ffmpeg8-libavcodec` is installed beside it on both architectures. On the Pi, Firefox loads the fork's `.63` and plays HEVC through `/dev/video20`, with its RDD process at about 2 % CPU against 63 % in software. `about:support` (Media) lists the codecs. A headless Firefox decodes in software.
- mpv and VLC from Alpine do not use the Pi's decoder.

To try it:

```
ffmpeg -hwaccel drm -i clip.hevc -f null -          # stateless
ffmpeg -c:v hevc_v4l2m2m -i clip.mp4 -f framecrc -  # stateful; compare with ffmpeg -i clip.mp4 -f framecrc -
```

## Tests

| Test | Covers |
|---|---|
| [`userland/vdectest`](../../userland/vdectest), suite `vdec` | Every path of the framework on the test codec; Linux's structure sizes, offsets and ioctl numbers |
| `v4l2-compliance -d /dev/video13`, suite `v4l2comp` | The framework against `v4l-utils`; all but a few items pass |
| [`userland/camtest`](../../userland/camtest) | The camera path |
| Suite `ffreq` | The FFmpeg build has the V4L2 hwaccels |
| [`userland/hevcstatelesstest`](../../userland/hevcstatelesstest/src/main.rs) (Pi only) | Decodes intra, P and B clips on `/dev/video19` in `NV12` and `NC12`, compares with FFmpeg's output, and lets the V3D read each frame |
| [`drivers/hevc-tests`](../../drivers/hevc-tests) (host) | Parser, controls, job builder |

On a Pi 5 the stateful node's output is bit-identical to software decoding for clips up to 2160p. The decoder itself can only be tested on the hardware; the QEMU suites skip those cases.

## Checks on a Pi 5

The farm has no Pi with a screen and QEMU has no HEVC block, so a person runs these. [`scripts/pi-video/check.sh`](../../scripts/pi-video/check.sh) makes HEVC clips on the build computer (`clips DIR`) and on the Pi checks that the GPU reads the same frames as the CPU (`stripes`), that the stateless and stateful nodes give the software decoder's pictures for every clip (`files DIR`), and how much processor time Firefox takes while it plays and whether it holds a decoder node (`firefox SECONDS`, with [`play.html`](../../scripts/pi-video/play.html), which counts dropped frames). Booting with `hevc.v4l2=0` gives the software side of the Firefox comparison.

## See also

- [pi-kms.md](pi-kms.md): YUV overlay planes for decoded frames.
- [PRIME](drm-kms.md#prime-and-dmabuf), [Raspberry Pi 5](../hardware/raspberry-pi-5.md).
