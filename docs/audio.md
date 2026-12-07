# Audio

Sound leaves a LeandrOS machine through one playback stream, driven by a kernel driver — virtio-sound in a VM, Intel HD Audio on a real PC — and fed by a small in-kernel audio server that owns a spool and paces producers to the audio clock. Desktop sessions run real PipeWire, WirePlumber and pipewire-pulse on top of that device, so COSMIC's volume controls, Firefox and `pw-play` work unmodified; console programs (`aplay`, MAME, DOOM outside a session) talk to the kernel server directly.

## Overview

```
 Firefox (libpulse) ─► pipewire-pulse ─┐
 cosmic-settings-daemon (libpipewire) ─┼─► PipeWire 1.2.7 graph ─► leandros-snd-sink ─┐
 pw-play / pw-cat / DOOM ──────────────┘   (WirePlumber policy)     (graph driver)     │ write(/dev/pipewire)
                                                                                        ▼
 aplay / MAME / DOOM on the console ── legacy IPC (auxv port) ──► kernel audio server (servers/pipewire)
                                                                   64 KiB spool, tick pump, stall recovery
                                                                                        ▼
                                                                  virtio-snd driver (drivers/src/snd.rs)  or
                                                                  Intel HD Audio driver (drivers/src/hda.rs)
                                                                                        ▼
                                                                  QEMU virtio-sound-pci ─► host audio backend
                                                                  (or the PC's codec: line-out / headphones)
```

| Layer | Code |
|---|---|
| virtio-snd driver | [`drivers/src/snd.rs`](../drivers/src/snd.rs) |
| Intel HD Audio driver | [`drivers/src/hda.rs`](../drivers/src/hda.rs) |
| Kernel audio server | [`servers/pipewire/src/lib.rs`](../servers/pipewire/src/lib.rs) — named for the socket path it binds; it is not PipeWire |
| PipeWire port and sink | [`ports/pipewire/`](../ports/pipewire) — [`leandros-snd-sink.c`](../ports/pipewire/leandros-snd-sink.c), configuration in [`data/`](../ports/pipewire/data) |
| Console player | [`userland/aplay`](../userland/aplay/src/main.rs) |

## The virtio-snd driver

The driver implements the `virtio-snd` specification over modern virtio-PCI:

- Control, event, TX and RX virtqueues are set up (sized by negotiation, at most 256); playback uses TX. There is no capture (the HDA driver has one; see below).
- PCM stream lifecycle `SET_PARAMS → PREPARE → START → STOP → RELEASE`, with status words checked against `VIRTIO_SND_S_OK`. Reconfiguration tears down unconditionally — `STOP`/`RELEASE` on a never-started stream is a harmless `BAD_MSG`.
- S16LE at 44.1 kHz and 48 kHz, stereo (mono accepted from producers).
- Robust negotiation: control commands time out instead of hanging on a host that does not answer every command.
- `send_pcm_data` is non-blocking: it enqueues 512-byte TX buffers (~2.9 ms at 44.1 kHz) and returns the number of bytes accepted, so callers can apply back-pressure without blocking in the driver.
- Ring publication uses real memory barriers and volatile `avail.idx` stores; a compiler-only fence was wrong under HVF SMP.
- The device's INTx is disabled; the driver is polled from the audio server's tick pump.

**Queue size is negotiated, not assumed.** QEMU 11.1 (a fix for CVE-2026-50626) marks the device broken when a driver sets a queue larger than its default of 64; the original driver wrote 256 and, on the upgraded host, got no audio at all — every control command timed out. With 64 descriptors and three per TX buffer, 21 buffers (~61 ms) can be in flight.

**Only whole frames are sent** (`d846d66`). QEMU's audio core returns 0 for a write shorter than one frame, and virtio-snd treats 0 as "backend full" and never returns the buffer, so a TX buffer ending in a 1–3 byte remainder sat at the head of the queue forever: 21 buffers held, ring full, no kicks, and 250 ms later the stall detector restarted the stream. It showed up as "MAME is a bit slow and audio clips" — 27–30 recoveries per minute mid-music. `send_pcm_data` now rounds each chunk down to whole frames and returns 0 for a sub-frame remainder, which the spool merges with the next push. Larger TX buffers made it *worse* (more unaligned tails), not better. The device-side behaviour — neither completing nor erroring the message — is a QEMU bug worth reporting upstream.

## The Intel HD Audio driver

[`drivers/src/hda.rs`](../drivers/src/hda.rs) (lane hda, 2026-10-09) is the playback backend for a real PC's onboard audio. The audio server holds a `Backend` enum (virtio-sound or HDA) behind the same calls, so nothing above it changed.

- **Probe.** PCI class 0403 functions, Intel first; GPU HDMI audio functions are skipped (a GPU's HDMI codec is not the speaker jack); Intel 0401 DSP-class parts are tried in legacy mode with a log line. The PCH `TCSEL` and snoop setup is applied, then `GCTL.CRST` resets the controller.
- **Codec.** CORB/RIRB command rings with an immediate-command fallback; the codec walk reads the audio function group, widgets, pin configuration defaults, connection lists and amp capabilities; a breadth-first search finds a pin-to-DAC path for every BIOS line-out, speaker and headphone pin. All DACs share one stream tag, so the rear line-out and the front headphone jack play the same signal. EAPD is set, pin controls enabled and amps left at 0 dB (volume is PipeWire's software volume).
- **Stream.** A 64 KiB cyclic buffer-descriptor list at 48 or 44.1 kHz (other rates are resampled, mono is duplicated). The position is read by polling `LPIB` from the 100 Hz tick pump (no interrupt or MSI); consumed regions are zeroed and a 16 KiB resync cushion keeps underruns silent. `GET_DELAY` uses the exact queued bytes.
- **Selection.** `snd.backend=auto` (default: virtio-sound when present, else HDA), `virtio` or `hda`. ioctl `0x103` (`SND_GET_INFO`) returns the driver's state as text.
- **Self-test.** With `snd.test=1` init runs `/bin/snd-autotest` (`userland/sndtest`) a few seconds after the login prompt: it prints the controller and codec ids and the chosen output pins, then plays through `/dev/pipewire` a 2 s 440 Hz tone, 1 s on the left only (440 Hz), 1 s on the right only (660 Hz) and 1 s at 44.1 kHz, twice, and prints `sndtest: SUMMARY PASS|FAIL`. In QEMU: `run-qemu.sh <arch> --hda[=output|duplex|micro]` swaps virtio-sound for an ICH9 HDA controller with QEMU's `hda-*` codec; `LEANDROS_AUDIO_WAV` records the output and `driver.py` with `LEANDROS_SND=hda` plus `sndwav.py` check the capture. Off by default; enable it on the NVIDIA test stick with `--cmdline "snd.test=1"`.

HDA works on the PC (headphones and speakers; Firefox plays YouTube with sound) and on the laptop. On the desktop PC all outputs still play at once; jack sense, auto-mute and capture exist on the laptop's codec (next section). Not done: Realtek COEF quirks and GPIO amp enables (a generic parser needs none for basic playback apart from EAPD), hardware volume, PCI power management, and `LPIB` versus the DMA position buffer (Linux uses `LPIB` for playback on Skylake and newer).

### Capture, jack sense and the display codec

Lane `lapaudio2` (with review fixes in `lapaudio3`) added `drivers/src/hda_capture.rs`, a child module of `hda.rs`, proven on the HP EliteBook 840 G5 (see [hardware/pc.md](hardware/pc.md#hp-elitebook-840-g5-laptop)).

- **Capture path.** A depth-first search over the codec's connection lists finds ADC, mixer/selector and mic-pin paths. The internal (fixed) microphone is the default; the headset mic is used while its pin senses presence. One input stream descriptor records 48 kHz s16le stereo into a 64 KiB ring (BDL in the playback BDL page at +2 KiB, stream tag 2). The mic pin gets `IN_EN` (plus `VREF80` for a jack mic) and a boost amp one step above 0 dB; the ADC input amp is 0 dB and unmuted. As for playback, interrupts stay off and the tick pump drains the ring.
- **ABI.** Capture is a `read()` on `/dev/pipewire` opened `O_RDONLY`: one reading open at a time (a second gets `EBUSY`), no effect on the single writer. A read blocks until at least 10 ms of audio exists, never returns 0 (`-EAGAIN` for non-blocking opens, `-EIO` after a 2 s stall and one restart, `-EINVAL` for a count below 4), and the stream starts only on the first read or poll. `poll` on the node reports `POLLIN` at 1920 bytes for the holder and `POLLOUT` for everyone else. `ports/pipewire/leandros-snd-source.c` is an `Audio/Source` PipeWire node that opens the device only while streaming and exits on `ENODEV`; it is started from `50-leandros.conf`, so Firefox and `pw-record` see a microphone.
- **Jack sense.** Presence is polled (every 100 ms in the `[audio]` kthread, not the tick). A plugged headphone clears `OUT_EN` on the speaker pins and unplugging restores their saved `PIN_CTL`; a headset-mic change restarts an active capture on the other pin. The first "nothing plugged" reading only records state. `SND_GET_INFO` (ioctl `0x103`) gains `capture:`, `jack:` and per-pin `pin ... sense ...` lines.
- **Display codec.** Every other codec in `STATESTS` (the Intel HDMI/DP audio codec) is walked read-only after setting the Intel vendor bit that enables all pins and converters; pin sense, ELD validity, ELD size, monitor name and SAD count are logged. There is no HDMI/DP playback yet. Probing uses `no_fallback`, so a CORB timeout fails the verb rather than switching the link to immediate commands, and the display AFG is put in D3 at shutdown.

QEMU gives silence for capture (`--hda=micro`, `sndtest record 3` passes the plumbing with rms 0); the real-microphone proof is the laptop's internal mic. The Raspberry Pi 5 has HDMI audio on `hdmi0` as another PipeWire backend: IEC958 subframes through the MAI FIFO, fed by a dma40 cyclic ring paced by a DREQ line that differs per chip stepping (10/17 on C0, 12/13 on D0; lane hdmidreq, 2026-11-25, switched D0 to its own numbers after a stall-and-restart loop on that silicon, not yet tried on the Pi). The N/CTS values follow the display mode once the Pi's KMS modeset path (`pi.kms=2`) changes it, and the audio InfoFrame retry runs on the wall clock. A wall-clock stall detector (300 ms) restarts the stream up to five times and then declares it dead, draining the writer through a null sink at the stream's own rate so PipeWire never blocks; the next `SET_PARAMS` gives it one more try. Audible output is still unconfirmed because the monitor used has no speakers. See [hardware/raspberry-pi-5.md](hardware/raspberry-pi-5.md#dma-gpio-and-hdmi-audio). The HDA driver builds as a loadable module (`kmodnetsnd`, see [kernel/modules.md](kernel/modules.md)).

## The kernel audio server

The server owns the device on behalf of everyone:

- **`/dev/pipewire`** (character device 116:16, `root:audio 0660`) — `write()` is raw interleaved S16 PCM with back-pressure; ioctl `0x101` is `SET_PARAMS {u32 rate, u8 channels}` and `0x102` is `GET_DELAY`, the bytes queued ahead of the DAC (spool plus device ring). Every ioctl on the server's device port is routed to it; they once fell through to the TTY server and answered `ENOTTY` (`1feffbc`).
- **A legacy IPC protocol** (message tags `0x100` PCM, `0x200` set-params) for `no_std` console programs. The server's port is stamped into every task's auxiliary vector as `AT_LEANDROS_AUDIO_PORT` (tag 258), so `get_audio_port()` finds it in O(1) with no name service — the [auxv service-discovery](kernel/ipc.md) design. The server also force-binds the Unix path `/run/pipewire/pipewire-0`. IPC clients must pass the same permission check as the node: root or the `audio` group.
- **Single writer.** One spool feeds one stream, so two producers would interleave samples into garbage. Whoever holds the device — an open of `/dev/pipewire` for writing, or an IPC client — keeps it until its last fd closes or it exits; everyone else gets `EBUSY`. Mixing is PipeWire's job, exactly as `aplay -D hw:0` is refused on Linux while PipeWire holds the card.

### Asynchronous pipeline with back-pressure

A 64 KiB **spool** sits between producers and the hardware ring. Clients never block on a full device ring; the server drains the spool into it in non-blocking chunks, decoupling client timing from the device's cadence. Three mechanisms keep it alive on QEMU:

1. **Back-pressure** (`push_spool_blocking`). When the spool is full the push drains to the ring and waits for QEMU to consume, bounded so a dead stream cannot wedge the caller. Before this, everything beyond ring plus spool was silently dropped: MAME ran 15 emulated seconds in under 8 wall seconds, and the long-standing "aplay proof point" had only ever played 0.9 s of a 5.89 s test file. Back-pressure also paces producers exactly to the audio clock — MAME runs at 100.0% speed.
2. **A 100 Hz tick pump** (`sched::register_tick_hook`, `try_lock` only) drains the spool and **pads silence** whenever fewer than 16 KiB (~93 ms) are queued. QEMU 11.x's split audio backend permanently loses its refill wakeup the first time it polls an empty stream queue — every control command still returns OK while buffers are accepted and never completed — so the queue must never run dry, including between songs and after a program exits (which also stopped the tail of every playback being lost).
3. **A wall-clock stall detector**: if the TX used index has not moved for 250 ms while data waits, `recover_stream()` performs an unconditional `STOP/RELEASE/SET_PARAMS/PREPARE/START`. Spin-count thresholds false-triggered on QEMU's bursty ~12.5 ms tick gaps, so the detector uses the monotonic clock. One `[SND] TX stalled — recovering stream` line per program start is normal; each recovery discards ~0.25 s.

**Latency.** Spool plus in-flight bytes is the steady-state latency on the console path: about 610 ms after the spool was cut from 128 KiB to 64 KiB (from ~971 ms). It cannot go lower on QEMU 11.0–11.1: after any restart QEMU's first poll gulps a whole buffer's worth and timer slips multiply per-tick demand, so the spool must refill instantly; at 32 KiB the stream collapses. Small configurations are bimodal — one passed two runs and then failed three — so a single clean run proves nothing. Lazy `START`, resubmitting unplayed buffers on recovery, smaller in-flight caps and backend rate mismatches were all tried and failed.

## PipeWire sessions

A graphical session runs Alpine's **PipeWire, WirePlumber 0.5 and pipewire-pulse** (PipeWire 1.2.7 until the tree moved to Alpine edge on 2026-11-27, 1.6 since) (plus `pw-cli`, `pw-cat`, `pw-play`, `wpctl`), staged by [`ports/pipewire/build.sh`](../ports/pipewire/build.sh) and started once per runtime directory by the session launcher; PipeWire's `context.exec` then starts WirePlumber, the sink and pipewire-pulse. There is **no ALSA ABI** (no `/dev/snd`, no `hw_params`, no mmap status page), so the only output is a PipeWire client:

**`leandros-snd-sink`** is an `Audio/Sink` node that drives the graph, timed like spa-alsa's timer-scheduled mode: a timer per quantum, `GET_DELAY` to read the device's queue depth, and a DLL steering the rate to keep 4096 frames queued. Two simpler designs were rejected: blocking writes would keep the 64 KiB spool full (adding a second of latency) and spin a CPU in the back-pressure loop, and a writer paced by PipeWire's dummy driver would let the tick pump's silence interleave with real samples. The graph runs at 48 kHz with a 1024-frame quantum. WirePlumber's profile disables the ALSA, Bluetooth, video, logind and reserve-device monitors that cannot work here; the standard policy (default node, linking, volume restore) treats the sink like any virtual sink.

**What COSMIC needs.** COSMIC's audio applet, OSD and Settings → Sound page are varlink clients of `cosmic-settings-daemon`; only the daemon speaks PipeWire (via `libpipewire-0.3`), reading the default sink from WirePlumber's metadata and setting volume through node properties. Before real PipeWire shipped, the daemon was linked against an inert stub `libpipewire` exporting the 63 `pw_*` functions it imports, every constructor returning NULL — safe because the daemon's PipeWire thread treats creation failure as "retry later" and never dereferences anything. The real 1.2.7 library has the same ABI, so the stub was swapped out with no rebuild of the daemon or the portal.

**Firefox** reaches sound through **pipewire-pulse**. Its cubeb backend tries PulseAudio first, by `dlopen`ing `libpulse.so.0` — which the dependency walk never saw, so it was staged explicitly. Two kernel bugs then hid behind each other: musl's `PTHREAD_PRIO_INHERIT` mutex probe needed **PI futexes** (`FUTEX_LOCK_PI` was `ENOSYS`, and libpulse asserts), and libpulse's mainloop wake-up `send()`s on a pipe and falls back to `write()` only on **`ENOTSOCK`**, which the kernel answered as `EBADF`. Both are implemented now; see [Threads and futex](kernel/threads-and-futex.md) and [Networking](servers/networking.md).

**Start-up ordering.** The launcher starts PipeWire as a background job and then `exec`s the session. brush ran `&` lists as an in-process task, so an `exec` before the task spawned anything lost PipeWire entirely (empty log, no pidfile) — on aarch64 images built from an unpatched brush only. The brush patch that waits at `&` until the first process is spawned (bash's ordering) fixes it, and `build-all.sh` now refuses to build against a brush checkout that is not the pinned, patched one (`e5e17d3`).

**DOOM** in a session plays through PipeWire by piping to `pw-cat`, since the device is held by the sink and a direct write gets `EBUSY`.

## `aplay`

`aplay` ([`userland/aplay`](../userland/aplay/src/main.rs)) is a `no_std` console player that streams to the kernel server's IPC port, found through the auxiliary vector:

- `.wav` files (16-bit PCM),
- `.mid` files through a built-in software synthesiser,
- `test` to generate a 5-second reference tone.

While a PipeWire session holds the device, `aplay` gets `EBUSY` (by design; use `pw-play` there).

## Measured results

| Check | Result |
|---|---|
| Console path, MAME attract music, aarch64/HVF | 0 recoveries in 4 runs after the whole-frame fix; 100.0% emulation speed |
| `aplay` test file, x86_64 | full 5.900 s (was 5.437 s before the whole-frame fix) |
| PipeWire tone at volume 1.00, both arches | 10.0–10.1 s, RMS 5771–5788 against an ideal 5792, no holes |
| `wpctl set-volume 0.30` | RMS 155.9 = 0.027 × full = 0.30³ (PipeWire's cubic volume) |
| COSMIC Settings slider to 80 | `wpctl` 0.80; RMS ratio 0.512 = 0.8³ |
| Sink rate correction | 1.0011–1.0013, delay 2304–4480 frames around the 4096 target, 0 underruns |
| Firefox, Opus and VP9+Opus test tones, aarch64/HVF | 12.1 s, RMS 1022–1024 (unity gain), correct frequency |

## Design decisions

- **Keep the device single-writer and put mixing in PipeWire**, as Linux does with an ALSA hw device, rather than mixing in the kernel.
- **Pace producers by back-pressure** rather than trusting each program's own throttle.
- **Never let QEMU see an empty queue**, because its failure mode is permanent and silent.
- **Drive the PipeWire graph from the device's measured delay** rather than blocking writes or a free-running timer.

## How it is tested

Audio is verified at the destination: QEMU's `wav` backend captures the guest's output on the host (`LEANDROS_AUDIO_WAV=<file>`), and analysis looks at per-second RMS, frequency and zero-runs inside the audible region — not file size. Lessons that shaped this:

- An early "MAME audio" capture was leftover test-tone data from the spool; per-second RMS, not presence, is the check.
- A single-buffer liveness probe passes on a dead stream: QEMU consumes exactly one buffer per `START` before the voice dies.
- A zero-run metric over the wav file is blind to stalls, because QEMU writes nothing while a stream is stalled and the file simply time-compresses; recoveries are counted from the serial log instead.
- `min_level = 0` on a stall line is trivial (the ring starts empty after each recovery) and is not evidence of an underrun.
- The DOOM session test (`doomsession.py`) has an audio gate in the regress harness: the wav capture must show signal and no clipping, which is how the old x86_64 clipping report was re-checked and found already fixed by the soft-float export change.
- QEMU's `-trace enable=a,enable=b` keeps only the last pattern; use `-trace events=<file>`.

## Limitations and open work

- One playback stream and one capture stream (HDA only, read-only open of `/dev/pipewire`); no ALSA ABI. No HDMI/DP playback on x86_64, and jack switching was verified for the sense read only (nothing was plugged during the lane).
- **The PipeWire sink is named from the backend** ([`ports/pipewire/snd-name.h`](../ports/pipewire/snd-name.h)): `leandros-snd-sink` reads the text of the audio ioctl `SND_GET_INFO` (0x103), whose first line is `backend: virtio-sound`, `backend: hda` or module text, and derives `node.description`/`node.nick` from it (the HDA summary names the codec, e.g. "Realtek ALC887"; the fallback is "Virtio Sound Output"). `leandros-snd-sink --describe` prints `description|nick`. Verified in a guest on aarch64 (virtio-snd); the HDA branch is covered by a host test of the header only and has not run on x86_64 hardware. The virtio-snd and HDA drivers are loadable modules (`kmodnetsnd`; [kernel/modules.md](kernel/modules.md)).
- **The x86_64 "50 ms hole" was the test's, not the sound's** (lane x86audio, 2026-11-24). The audio-session analyzer counted the partial tail window of the capture as a hole. It now skips partial edge windows and detects 10 ms dips, and the gate is `holes_50ms == 0` and `dips_10ms == 0`; the earlier suspicion of a client xrun (no real-time scheduling class, no RTKit) was not needed to explain it, and a later run could not reproduce a hole.
- PI futexes have no priority boosting or ownership hand-off; robust lists are not implemented.
- DOOM's x86_64 clipping is fixed (lane `kvmaudio`): `userland/libc` is built for Rust's soft-float target, so its exported `pow/exp/log/log10/tan/sqrt` took doubles in integer registers while clang-built C callers pass `xmm0/xmm1`; asm trampolines now convert, and `scripts/check-c-float-abi.py` guards the DOOM binary in `build-all.sh`. The capture shows 0 clipped samples.
- Firefox media and a PipeWire tone were verified on x86_64 under KVM (lane `kvmaudio2`: 880 Hz at the expected RMS, 0 clipped samples), not only TCG. `runtests.py --suite ffaudio` (lane x86audio) now checks it end to end: a Firefox tone reaches virtio-snd and is verified from a host wav capture of QEMU's audio backend.

## See also

- [Input](input.md) and [Graphics](graphics/README.md) — the other device stacks.
- [Desktop session](desktop/session.md) — where PipeWire is started, and the ScreenCast portal that also uses it.
- [Ports](userland/ports.md) — PipeWire, Firefox, MAME and DOOM ports.
- [Running](getting-started/running.md) — host audio backend selection (`coreaudio` on macOS; on Linux `pa` only when a live PulseAudio socket exists, else QEMU's `pipewire`, else `alsa`, else `none` — QEMU aborts at start-up if its backend cannot open, so a headless host must never get a guess).

