# Known limits and decisions

Things that are not work items: limits by design, items blocked upstream, things out of scope or deferred by the user, observations that are only watched, and questions that were answered. Open work lives on the [project board](workflow.md#work-items-and-the-board). Limits of the desktop are in [desktop limitations](../desktop/limitations.md).

## Out of scope or by design

| Topic | State |
|---|---|
| XWayland, accountsservice, multi-seat | Out of scope |
| cgroup v1 | Deferred by the user |
| Sleeping in atomic context | A checked bug, as with Linux's `CONFIG_DEBUG_ATOMIC_SLEEP`: a `[KSYNC] sleep in atomic context` warning once per site, and a panic with `ksync.atomic_sleep=strict` (set by test boots). The spinning fallback stays |
| W^X | `PROT_WRITE\|PROT_EXEC` is refused for every process. Programs that need both (QEMU's TCG) use two mappings ([farmvm](farmvm.md#running-runtests-inside-the-guest)) |
| virtio-blk completion | Hybrid by design: spin for `virtio_blk.spin_us` (50 µs), then park on the interrupt. Statistics are the `virtio-blk wait:` line of `/proc/interrupts` |
| virtio-snd TX | Reaped by the 100 Hz tick, not by an interrupt: the pump must run anyway to top the queue up with silence |
| Serial diagnostics from interrupt context | Can be dropped under back-pressure |
| A virgl client that hits `EMFILE` in a submit | Its context is killed, as on Linux; descriptor headroom is the defence |
| Laptop keyboard backlight (HP EliteBook 840 G5) | The firmware changes the brightness on the Fn keys itself and does not forward them. The OS path (`/sys/class/leds/*::kbd_backlight`, UPower) works only on the fake `hp::kbd_backlight` (`acpi_power.fake=1`); a real backend would need an EC or WMI register |
| xdg-desktop-portal Screenshot | Needs a "screenshot" grant in the permission store. Without one the portal shows a dialog, which nobody answers on a headless machine |
| podman `--network=pasta` as root | Refused by podman itself (pasta is for rootless containers) |
| podman `--internal` networks | netavark adds no masquerade or DNAT; LeandrOS forwards when FORWARD accepts, like Linux |
| Locally generated ICMP errors | Leave through the OUTPUT hook as `ct state related`, as Linux `icmp_send` does |
| Packets for a next hop without an ARP or NDP entry | Parked (3 per next hop, 2 s) and replayed on the reply |
| Temperatures in `btm` on a VM | "No data": a QEMU guest has no hwmon or thermal zone, as on Linux |
| sshd | Not implemented: KRL signature checks and a real `RDomain` |

## Upstream and hardware limits

| Topic | State |
|---|---|
| Panel applets render with tiny-skia | cosmic-panel creates its dmabuf global only if its GLES renderer exists when the display is bound, and ours comes about 0.3 s later. Needs a cosmic-panel change; not a kernel bug |
| `ports/cosmic-comp/0001-toplevel-info-weak-window.patch` | A leak fix we keep until upstream has an equivalent |
| `gpuqtest` `DEAD_CTX_FAST` on QEMU Venus | Unreachable: QEMU discards the renderer's verdict, so a dead render worker is invisible to the guest. The case skips; the unanswered-fence watchdog covers dead hosts ([virtio-gpu](../graphics/virtio-gpu.md)) |
| A `RING_IDX` submit the host refuses | QEMU never completes it. Do not rewrite `RING_IDX` in the kernel |
| Venus on a Mac | The host QEMU has no render server, so `--venus` runs only on the Linux desktop |
| V3D 7.1 compression | None exists: UIF is a tiling that Mesa computes; the kernel only sizes the buffer and exposes `UIFCFG` |
| Console glyphs | Double-width and narrow Unicode glyphs draw from GNU Unifont and Noto Emoji; combining marks overlay the previous cell. CJK Extension B to F and Tangut show the placeholder box, and emoji are 1-bit |
| `WIFI_SIM` | Stays built in (it claims the virtio-net device at boot). ENA and R8169 are modules without QEMU hardware to test on |

## Deferred by the user

- **Verification on the real PC (RTX 3070)**, which includes the NVIDIA module (builds and loads in QEMU; not tried on hardware) and the r8169 receive stalls (the interrupt-mask fix needs confirmation on the PC).
- **File systems** not listed in [filesystems](../servers/filesystems.md), such as NTFS and iso9660.

## Watched, not reproduced

- **smoltcp "handle does not refer to a valid socket" panic.** Hardened at the source: a stale handle resolves to an inert stand-in (`brtest stale_race`). If the text shows again, a caller kept a handle across a stack reap.
- **Laptop SSH came up late** on two boots in October 2026; not seen in ten later boots.
- **Batocera on the Pi gets no wired DHCP after a LeandrOS warm reboot.** Seen once; two later round trips were fine.
- **Stick write commands of 0.5 to 1.3 s** are hidden from foreground work, not removed.

## Answered questions

- **f2fs `fsync` against `statfs` free blocks.** Nothing lags: allocation updates the counts at write time, before `fsync`.
- **f2fs small atomic writes** cost what they cost on Linux: one checkpoint for temp file, fsync, rename and fsync of the directory; two for cosmic-config's sequence. Suite `f2fsckpt` holds these limits.
- **First portal activation of 9 to 19 s** on a cold host is the host's page cache: every session activation is stretched alike when the image files are not cached. Warm, it takes about 1 s.
- **virtio-blk "hybrid is twice as slow"** did not reproduce (hybrid 24 MB/s, park 22, spin 27 on a `dd` with fsync under KVM); the hybrid default stays.

## Build and packages

- **Alpine edge** is the release LeandrOS tracks ([conventions](conventions.md#alpine)). gst-pipewire's vendored sources follow Alpine's pipewire; the build fails loudly when that moves.
- **e2fsprogs** is the package `e2fsprogs-leandros` from the LeandrOS package repository (Alpine's e2fsprogs with the undo and guard patches); suite `e2fs` checks it.
- **`pi-deploy` updates only kernel and initrd.** Userland fixes reach the card through `pi-sync` ([remote](remote.md#the-raspberry-pi-5-flow)).
