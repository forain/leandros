# Audio

A LeandrOS machine has one playback stream. A kernel driver plays it (virtio-sound in a virtual machine, Intel HD Audio on a PC, HDMI audio on the Raspberry Pi 5), and a small audio server in the kernel feeds it from a spool and paces the producers by the audio clock. A desktop session runs PipeWire, WirePlumber and pipewire-pulse on top, so COSMIC's volume controls, Firefox and `pw-play` work unmodified. Console programs (`aplay`, MAME, DOOM outside a session) talk to the kernel server directly.

```
 Firefox (libpulse) ─► pipewire-pulse ─┐
 cosmic-settings-daemon ───────────────┼─► PipeWire graph ─► leandros-snd-sink ──┐
 pw-play, pw-cat ──────────────────────┘   (WirePlumber)                         │ write(/dev/pipewire)
                                                                                 ▼
 aplay, MAME, DOOM on the console ─── IPC ───────────────► kernel audio server (servers/pipewire)
                                                                                 ▼
                                             virtio-snd (drivers/src/snd.rs) · HDA (drivers/src/hda.rs) · Pi HDMI
```

| Part | Code |
|---|---|
| virtio-snd driver | [`drivers/src/snd.rs`](../drivers/src/snd.rs) |
| Intel HD Audio driver | [`drivers/src/hda.rs`](../drivers/src/hda.rs), [`hda_capture.rs`](../drivers/src/hda_capture.rs) |
| Kernel audio server | [`servers/pipewire/src/lib.rs`](../servers/pipewire/src/lib.rs). It is named after the socket path it binds; it is not PipeWire. |
| PipeWire sink, source and configuration | [`ports/pipewire/`](../ports/pipewire): [`leandros-snd-sink.c`](../ports/pipewire/leandros-snd-sink.c), [`leandros-snd-source.c`](../ports/pipewire/leandros-snd-source.c), [`data/`](../ports/pipewire/data) |
| Console player | [`userland/aplay`](../userland/aplay/src/main.rs) |

The virtio-snd and HDA drivers can be built as loadable modules ([Modules](kernel/modules.md)).

## Using it

| Task | How |
|---|---|
| Play in a session | `pw-play file.wav`, or any PulseAudio or PipeWire client |
| Volume | COSMIC's applet and Settings, or `wpctl set-volume` |
| Play on the console | `aplay file.wav`, `aplay file.mid` (built-in synthesiser), `aplay test` (5 s tone). Fails with `EBUSY` while a session holds the device. |
| Choose the backend | `snd.backend=auto` (default: virtio-sound if present, else HDA), `virtio` or `hda` on the kernel command line |
| Self-test at boot | `snd.test=1`: init runs `/bin/snd-autotest`, which prints the controller, codec and output pins, plays tones on both channels and at both rates, and prints `sndtest: SUMMARY PASS|FAIL` |
| HDA under QEMU | `run-qemu.sh <arch> --hda[=output|duplex|micro]` replaces virtio-sound by an ICH9 HDA controller |
| Record what the guest plays | `LEANDROS_AUDIO_WAV=<file>` makes QEMU write a wav file |

## The kernel audio server

### Interfaces

| Interface | Detail |
|---|---|
| `/dev/pipewire` | Character device 116:16, `root:audio 0660`. `write()` takes interleaved S16 PCM and blocks when the spool is full. |
| ioctl `0x101` `SET_PARAMS` | `{u32 rate, u8 channels}`; the holder only |
| ioctl `0x102` `GET_DELAY` | Bytes queued ahead of the DAC (spool and device ring) |
| ioctl `0x103` `SND_GET_INFO` | The driver's state as text. The first line is `backend: …`; HDA adds `capture:`, `jack:` and a line per pin. |
| `read()` on an `O_RDONLY` open | Capture (HDA only), see [below](#capture-jack-sense-and-the-display-codec) |
| IPC | Message tags `0x100` (set parameters) and `0x200` (PCM), for `no_std` console programs. The server's port is in every task's auxiliary vector as `AT_LEANDROS_AUDIO_PORT` (tag 258), so no name service is needed ([IPC](kernel/ipc.md)). The caller must be root or in the group `audio`, as for the device. |
| `/run/pipewire/pipewire-0` | The Unix path the server binds |

**One writer.** One spool feeds one stream. Whoever holds the device (an open of `/dev/pipewire` for writing, or an IPC client) keeps it until the last descriptor closes or the process exits; everyone else gets `EBUSY`. Mixing is PipeWire's work, as with an ALSA `hw` device on Linux.

### Spool and pacing

A 64 KiB spool stands between the producers and the device ring.

- **Back-pressure.** A write into a full spool drains to the ring and waits for the device, with a bound so that a dead stream cannot hold the caller for ever. This paces a producer to the audio clock: MAME runs at 100.0 % speed.
- **Tick pump.** A 100 Hz hook drains the spool and pads the ring with silence when fewer than 16 KiB are queued and no whole frame waits in the spool. QEMU's audio backend stops for good once its queue runs empty, so the queue must never be empty.
- **Stall detector.** If the device has consumed nothing for 250 ms (on the monotonic clock) while data waits, the stream is stopped and started again (`[SND] TX stalled — recovering stream`). One such line per program start is normal.

The latency of the console path is the spool and the buffers in flight, about 0.6 s. A smaller spool makes the stream collapse on QEMU 11.

## The virtio-snd driver

- Control, event, TX and RX queues; playback uses TX. No capture.
- The stream goes through `SET_PARAMS`, `PREPARE`, `START`, `STOP`, `RELEASE`. Control commands time out; they do not hang on a host that does not answer.
- S16LE at 44.1 or 48 kHz, stereo; mono is accepted from producers.
- The queue size is negotiated, at most 256. QEMU since 11.1 marks the device broken if the driver sets more than its default of 64. With 64 descriptors, 21 buffers of 512 bytes (about 61 ms) can be in flight.
- `send_pcm_data` does not block and returns the bytes it accepted. It sends whole frames only: QEMU never returns a buffer that ends in part of a frame.
- The device's interrupt is off; the tick pump polls.
- After a suspend to RAM the device is set up again.

## The Intel HD Audio driver

[`drivers/src/hda.rs`](../drivers/src/hda.rs) plays on a PC's onboard codec. It works on the desktop PC (headphones and speakers) and on the laptop.

- **Probe.** PCI class 0403, Intel first. The HDMI audio function of a graphics card is skipped. Intel's DSP-class parts (0401) are tried in legacy mode.
- **Codec.** Commands go through the CORB and RIRB rings, with immediate commands as fallback. The driver walks the widgets and finds a path from a DAC to every line-out, speaker and headphone pin. All DACs share one stream tag, so every output plays the same signal. Amplifiers stay at 0 dB; volume is PipeWire's software volume.
- **Stream.** A cyclic 64 KiB buffer at 48 or 44.1 kHz; other rates are resampled and mono is doubled. The position is read from `LPIB` by the tick pump, without an interrupt.

Not done: Realtek COEF quirks and GPIO amplifier enables, hardware volume, PCI power management.

### Capture, jack sense and the display codec

These work on the laptop's codec ([HP EliteBook 840 G5](hardware/pc.md#hp-elitebook-840-g5-laptop)).

- **Capture.** The driver finds a path from a microphone pin to an ADC. The internal microphone is the default; the headset microphone is used while its jack senses a plug. One stream records 48 kHz S16LE stereo into a 64 KiB ring.
- **Reading.** Open `/dev/pipewire` with `O_RDONLY` and `read()`. One reader at a time; a second gets `EBUSY`. A read blocks until at least 10 ms of sound exist and never returns 0: `EAGAIN` for a non-blocking open, `EIO` after a stall of 2 s and one restart, `EINVAL` for a count below 4. The stream starts at the first read or poll. `poll` reports `POLLIN` at 1920 bytes.
- **In a session**, [`leandros-snd-source`](../ports/pipewire/leandros-snd-source.c) is an `Audio/Source` node that opens the device only while it streams, so Firefox and `pw-record` see a microphone.
- **Jack sense.** Presence is polled every 100 ms. A plugged headphone turns the speaker pins off; a change of the headset microphone restarts a running capture on the other pin.
- **Display codec.** The Intel HDMI/DP audio codec is read (pin sense, ELD, monitor name) and logged. Nothing is played through it.

Under QEMU, capture gives silence (`--hda=micro`, `sndtest record 3`).

## HDMI audio on the Raspberry Pi 5

The Pi's `hdmi0` is a third backend: IEC958 subframes through the HDMI encoder's FIFO, fed by a cyclic DMA ring. The clock values follow the display mode when `pi.kms=2` changes it. A stall detector (300 ms) restarts the stream up to five times and then declares it dead; the writer is then drained at the stream's rate so that PipeWire never blocks. Audible output is not confirmed: the monitor that was used has no speakers. See [Raspberry Pi 5](hardware/raspberry-pi-5.md#dma-gpio-and-hdmi-audio).

## PipeWire sessions

A graphical session runs Alpine's PipeWire, WirePlumber and pipewire-pulse with `pw-cli`, `pw-cat`, `pw-play` and `wpctl`, staged by [`ports/pipewire/build.sh`](../ports/pipewire/build.sh). The session launcher starts PipeWire once per runtime directory; PipeWire's `context.exec` starts WirePlumber, the sink, the source and pipewire-pulse.

There is no ALSA interface (no `/dev/snd`), so the output is a PipeWire client:

- **`leandros-snd-sink`** is an `Audio/Sink` node that drives the graph at 48 kHz with a quantum of 1024 frames. A timer fires per quantum, `GET_DELAY` reads the depth of the device's queue, and a control loop steers the rate to keep 4096 frames queued. Blocking writes would keep the spool full and add its latency; a free-running timer would let the tick pump's silence mix into the sound.
- The sink's name comes from the backend ([`snd-name.h`](../ports/pipewire/snd-name.h)): it reads `SND_GET_INFO` and makes `node.description` from it, for example the codec's name on HDA. `leandros-snd-sink --describe` prints it.
- WirePlumber's profile turns off the monitors that cannot work here (ALSA, Bluetooth, video, logind, device reservation).

COSMIC's audio applet, on-screen display and Settings page are clients of `cosmic-settings-daemon`, which alone talks to PipeWire. Firefox plays through pipewire-pulse: it loads `libpulse.so.0`, which needs PI futexes ([Threads and futex](kernel/threads-and-futex.md)). DOOM in a session pipes its sound to `pw-cat`, because the sink holds the device.

## Tests

Sound is checked where it arrives: QEMU's `wav` backend records the guest's output on the host, and the analysis looks at the RMS per second, the frequency and gaps, not at the file's size. Stream restarts are counted from the serial log, because QEMU writes nothing while a stream stalls.

| Test | Covers |
|---|---|
| Suite `audio-session` | A PipeWire tone in a session: no gap of 50 ms, no dip of 10 ms. The test names the side that made a gap (driver, sink, or behind the driver). |
| Suite `ffaudio` | A tone from Firefox reaches virtio-snd |
| `doomsession.py` (in the test runner's directory) | Signal and no clipping from DOOM in a session |
| `servers/spool-tests` (host, suite `hostunit`) | The spool against a device that completes in bursts |
| `sndtest`, `sndwav.py` with `LEANDROS_SND=hda` | The HDA driver under QEMU |
| `scripts/check-c-float-abi.py` | C programs call the libc's floating-point functions with the right ABI (wrong arguments once clipped DOOM's sound on x86_64) |

Reference values: a tone at volume 1.00 has RMS 5771 to 5788 of an ideal 5792; `wpctl set-volume 0.30` gives 0.30³ of that (PipeWire's cubic volume); the sink's rate correction stays within 1.0011 to 1.0013 without underruns.

## Limits

- One playback stream and one capture stream; capture on HDA only.
- No ALSA interface.
- No HDMI or DisplayPort sound on x86_64.
- On the desktop PC all outputs play at once.

## See also

- [Desktop session](desktop/session.md): where PipeWire is started, and the ScreenCast portal.
- [Running](getting-started/running.md): the host's audio backend.
- [Input](input.md), [Graphics](graphics/README.md), [Ports](userland/ports.md).
