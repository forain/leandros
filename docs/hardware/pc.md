# Real PCs (x86_64 UEFI)

A real x86_64 PC boots LeandrOS from a USB stick: UEFI firmware loads Limine from the stick, the
kernel finds its F2FS root on the same stick through its own xHCI, bulk-only-transport and SCSI
drivers, and a USB keyboard logs in. On an NVIDIA RTX 3070, OpenRM — NVIDIA's open resource manager,
linked into the kernel — boots the GPU's GSP firmware, a nouveau-compatible DRM interface lets
upstream Mesa NVK and Zink render on it, KMS scans out by copy-engine blits, and the COSMIC desktop
runs with Firefox playing YouTube with sound over a Realtek Ethernet NIC and Intel HD Audio. The
remaining work on the PC is performance and robustness, not bring-up (see [Limitations](#limitations-and-open-work)).
A second machine, an all-Intel HP EliteBook 840 G5 laptop, boots from the same kind of stick (or from its NVMe next to Linux) and has its own
section, [HP EliteBook 840 G5](#hp-elitebook-840-g5-laptop): i915 graphics, ACPI power,
suspend, an I2C touchpad, a webcam and a microphone; the display stack, Wi-Fi and dual boot are on [laptop.md](laptop.md).

## Status (desktop PC 2026-10-11; laptop rows 2026-10-30)

| Capability | State | Since |
|---|---|---|
| UEFI boot from a USB stick, root F2FS on the stick | **Works on real hardware** | QEMU `8177771` (2026-10-05); PC 2026-10-07 |
| USB HID boot keyboard and mouse | **Works on real hardware** (low-speed Logitech keyboard and mouse) | `0fff571`; PC 2026-10-08 |
| Kernel log persisted on the stick | Works, with journal pages and a cadence that backs off on a slow stick | `d4d2e9f`; `7108096` |
| All CPUs online on sparse APIC IDs | Works (4 CPUs, APIC IDs 0,2,4,6) | `963c681` |
| `poweroff` through ACPI S5 | Works | — |
| NVIDIA RTX 3070: GSP-RM `INIT_DONE` | **First try**, 3.5 s | `95bd575`; PC 2026-10-08 |
| NVIDIA: in-kernel copy-engine self-test (G3) | Passed on the 3070 | 2026-10-08 |
| NVIDIA: Vulkan through Mesa NVK (`nvktest`: info, fill, timeline, compute, triangle, depth, timestamps) | **8/8 and a triangle on the 3070** | `c41deda`; boots 3 and 4 |
| NVIDIA: KMS on card0 (`nvkmstest`) | **6/6 on the PC** | `698857a`; boot 5 |
| NVIDIA: OpenGL ES through Zink on NVK (`nvgltest`) and the COSMIC session | **8/8; the session ran on the 3070** | `64fbee3`, `a15c6d7`; boot 6 |
| Realtek RTL8111/8168 Ethernet | **Works** (DHCP, DNS, TCP; 77 and 166 Mbit/s in the first measurements) | `1c119a9`, `fb37c94`; boot 8-9 |
| Intel HD Audio playback | **Works** | `71f0d9a`; boot 8 |
| Desktop, Firefox playing YouTube with sound on the GPU | **Works** | boot 11-12 |
| USB hubs and hot-plug | **Work** (USB 2 and SuperSpeed hubs, mass-storage and HID unplug/re-plug) | lanes `usbhot2`, `usbstick`, `usbunplug` |
| Wi-Fi | Intel 8265 `iwlwifi` on the laptop; none on the desktop PC (see [drivers.md](drivers.md#wi-fi)) | — |
| HP EliteBook 840 G5 | Boots, COSMIC on i915 with X/Y-tiled scanout; ACPI battery/AC/backlight, webcam, microphone, Wi-Fi with WPA3 work; external HDMI works (opt-in), DP is unverified and S3 unresolved | [below](#hp-elitebook-840-g5-laptop), [laptop.md](laptop.md) |

The test machine is an Intel Kaby Lake desktop (4 cores, 4 threads, APIC IDs 0,2,4,6, no integrated
GPU in use), a Sunrise Point PCH, a Realtek RTL8111 NIC, an ASMedia PCIe bridge, and an ASUS RTX 3070
(GA104, device `10de:2484`) with Resizable BAR **off**, so the UEFI GOP framebuffer (1024×768, pitch
4096) sits at the base of the GPU's 256 MiB BAR1 at `0xE0000000`.

## Booting from a USB stick

### Writing the stick

```sh
./scripts/build-all.sh                                  # release, both arches
./scripts/write-usb.sh x86_64 /dev/diskN               # macOS: see `diskutil list external`
./scripts/write-usb.sh x86_64 /dev/sdX --gpt            # Linux; GPT instead of MBR
./scripts/write-usb.sh aarch64 --image stick.img        # a raw image instead of a device
```

`scripts/write-usb.sh <arch> (<device> | --image <out.img>) [--yes] [--gpt] [--no-cmdline] [--reset-home]` writes
Limine (UEFI `BOOTX64.EFI` plus the BIOS stage on x86_64, `BOOTAA64.EFI` on aarch64), the kernel,
the initrd, the populated F2FS root and a persistent F2FS `/home`:

| | MBR (default) | GPT (`--gpt`) |
|---|---|---|
| p1 | 512 MiB FAT32 ESP, type `0xEF`, active | 512 MiB EFI System partition |
| p2 | F2FS root, type `0x83` | F2FS root, Linux filesystem data type |
| home | F2FS `/home` (label `leandros-home`), type `0x83`, entry 4 | F2FS `/home`, type `933AC7E1-…` (Linux /home) named `LEANDROS home` |
| log | 64 MiB raw, type `0xDA` | 64 MiB raw, type `042B7470-…` named `LEANDROS-LOG` |
| x86_64 only | — | a ~992 KiB BIOS boot partition (`EF02`) at LBA 64..2047, listed last |

Limine's BIOS installer refuses a GPT disk without a BIOS boot partition, hence the extra entry; it is
listed last so the ESP and root stay partitions 1 and 2. The MBR scheme is the same as the Pi 5 SD
card's, so the root is found the same way on both media.

**`/home` partition.** Everything between the root partition and the log partition, i.e. the rest of
the device (sized here, at write time, from the device's real size: the script partitions the
device itself, so nothing has to grow on first boot; `--image` makes it `LEANDROS_USB_HOME_GIB`,
default 8 GiB, sparse). The root partition is reserved at `LEANDROS_USB_ROOT_GIB` (default 16 GiB,
capped at half the stick, never below the root image) so that the home partition stays at the same
place while the root image grows from build to build. `/etc/fstab` mounts it by label
(`LABEL=leandros-home`), as it does QEMU's `vdc`, and `/dev/root` detection skips it. **Rewriting a
stick keeps its `/home`**: the script reads the target's partition table first, and when a
`leandros-home` volume sits exactly where the new layout puts the home partition, the new table
reuses it and nothing inside is written (the ~7.7 GB laptop stick has no room for the 16 GiB
reservation, so there the root partition is just the root image, and a root image that outgrows it
means a fresh `/home`). A home partition elsewhere makes the script stop rather than wipe it;
`--reset-home` writes a fresh one. With too little room left (under 256 MiB) there is no home
partition and `/home` is the root's own.

The script generates fresh disk identifiers and writes **`cmdline: root=PARTUUID=…`** into the
stick's own copy of `limine.conf` (the repository file is untouched); `--no-cmdline` leaves the
choice to the kernel. `LEANDROS_USB_EXTRA_CMDLINE` appends further kernel arguments. The f2fs root
image is about 3.4 GiB, so a stick image is a ~4 GiB sparse file. Two host traps the script handles:
macOS BSD `dd conv=sparse` truncates the output at the last block written (which cut the backup GPT
off the image), and the MBR disk signature is forced non-zero and re-checked after
`limine bios-install`.

**Sparse flash.** Writing to a device is sparse by default (`scripts/sparse-write.py`; lane sparseflash). Cheap flash treats every block it was ever written as live, so `dd`-ing the zeros of a mostly empty image (the 512 MiB ESP, the f2fs free tail, the 64 MiB log partition) leaves the controller no erased blocks and later random writes crawl. The script writes only the non-zero 4 KiB blocks (runs, with gaps under 1 MiB bridged) plus the ranges that must be written even when zero because they are read back: the first MiB (MBR/GPT; zeros erase a stale GPT) and the last 34 sectors, the ESP's reserved area, both FATs and every allocated cluster, f2fs everything below `main_blkaddr` (superblock, checkpoints, SIT, NAT, SSA) and each main block the image's SIT marks valid, and the 4 KiB header page of each log slot. Skipped: the ESP's free clusters, the f2fs free main area (the server zeroes every data block it allocates and writes node blocks whole) and the rest of the root partition. `--full` restores the plain `dd`; for `--image`, `--sparse` writes onto an existing image file instead of replacing it.

`scripts/write-usb-x86_64.sh` is a thin wrapper kept for compatibility. `scripts/deploy-x86_64.sh` is
an older script that refers to a runner which no longer exists; use `write-usb.sh`.

### Choosing the root: `/dev/root`

The kernel resolves `/dev/root` in this order (`cab4ee0`, `d39f97c`):

1. `root=/dev/<name>` or `root=PARTUUID=…` on the kernel command line (matching is case-insensitive).
   An explicit `root=` that matches nothing, or is of an unknown form, gives `ENODEV`; a duplicated `PARTUUID=` gives `ENOTUNIQ`; the kernel does not guess. `root.fail=reboot` (restart instead of parking on a failed root) is opt-in, for trial boot entries only.
2. Index 1, if it is a whole `vd` disk with F2FS magic — the QEMU default layout.
3. The unique removable or `sd*` disk or partition with F2FS magic that is not the home volume
   (f2fs label `leandros-home`). Ties are broken first by the
   **boot disk** (Limine's GPT disk GUID or MBR signature), then by partition type `0x83` / Linux
   filesystem GUID.

Nothing found is `ENODEV`; more than one candidate is `ENOTUNIQ` (errno 76) plus a `[BLK]` line
listing them. Init retries `ENODEV` every 100 ms for up to 30 s (for disks that appear late), falls
back to `/dev/vdb` on `EINVAL` (an old kernel) or timeout, and on `ENOTUNIQ` prints what to do
("remove the extra USB disks, or put `root=PARTUUID=<id>` … in the boot entry's cmdline") and parks.

The boot-disk tie-break needed a workaround: the `limine` crate 0.6.3's `File` structure omits two
protocol words and its `Uuid` is not `repr(C)`, so `mbr_disk_id` read the always-zero `tftp_port`
and the GPT GUID came back scrambled. The kernel now reads `media_type` (offset 40), `mbr_disk_id`
(60) and `gpt_disk_uuid` (64) from the raw response. Any other use of those crate fields is wrong in
the same way.

The block registry, partition scanner and `/dev/root` code are shared with QEMU; see
[servers/filesystems.md](../servers/filesystems.md) for the VFS side and [drivers.md](drivers.md#block-devices)
for the driver side.

### Testing the stick path in QEMU

```sh
./scripts/run-qemu.sh aarch64 --usb-stick           # MBR stick
./scripts/run-qemu.sh x86_64  --usb-stick=gpt
LEANDROS_USB_IMAGE=s.img ./scripts/run-qemu.sh x86_64 --usb-stick
```

`--usb-stick` (UEFI boots only) builds `leandros-usb-<arch>-<mbr|gpt>.img` when its inputs are
newer and attaches **only** `qemu-xhci` + `usb-storage` — no virtio disks — so the firmware, Limine
and the kernel all have to find everything over USB, as on the PC. The test harness can attach
several sticks (`LEANDROS_USB_STICK=a.img,b.img`) and unplug one over QMP. On both architectures the
stick boots to the graphical login and a COSMIC session in QEMU; surprise removal of a non-root
stick returns `EIO` in 18 ms while the root keeps working; data written before `poweroff` survives
a reboot with a clean checkpoint. Boot to `login:` costs about 0.3 s more than virtio, almost all of
it the xHCI driver's fixed 100 ms debounce plus its 200 ms second enumeration pass. A cold read of a
390 MB binary takes 0.38 s from the stick versus 0.29 s from virtio, so 64 KiB SCSI commands were
judged adequate.

## The USB stack

The `usb` crate ([drivers/usb](../../drivers/usb/src/lib.rs)) holds the host-controller and class
drivers; [drivers/src/usb_hcd.rs](../../drivers/src/usb_hcd.rs),
[usb_storage.rs](../../drivers/src/usb_storage.rs) and [usb_hid.rs](../../drivers/src/usb_hid.rs) glue
them into the kernel. `init()` finds every PCI function of class `0C/03/30` on both architectures and
returns after one cached lookup when there is none — every default QEMU configuration.

### xHCI host controller

The July 2026 driver corrupted kernel memory "some time after bring-up", and for months that was
filed as a timing-sensitive hardware interaction. The cause was mundane: `usb::xhci::Xhci` was a
**573,568-byte** value (256 inline slots) returned by value onto a 128 KiB kernel stack with no
guard page. Rust has no placement-new, so even `Box::new(Xhci::new())` materialised it on the stack
first, writing ~445 KiB below the stack into whatever buddy blocks sat there. The stack-frame check
in `scripts/check-stack-frames.py` (48 KiB budget) did not exist then; it would have refused that
kernel. The driver was rewritten (`2c2d152`) and now pins its size with compile-time assertions
(`size_of::<Xhci>() < 1024`, `size_of::<Slot>() < 512`). The rewrite also fixed DMA into freed pages
after a timed-out command, an unwritten `DCBAA[slot]` (the controller wrote device contexts to
physical address 0), stack buffers used as DMA targets, an event ring whose consumer wrapped at 255
of 256, and a dozen protocol errors.

Design of the current driver (`drivers/usb/src/xhci/`):

- **Bring-up**: USBLEGSUP BIOS-to-OS handoff (1 s, then forced) with SMI disable; Supported Protocol
  capabilities map each port to USB2 or USB3; a controller the firmware left running is stopped;
  HCRST; `MaxSlotsEn = min(HCSPARAMS1, 64)`; DCBAA, scratchpad buffers, command ring, one interrupter.
  Intel 7/8/9-series PCH port routing (`XUSB2PR`/`USB3_PSSEN`) as Linux does.
- **Polled.** Interrupter 0 is set up with interrupts disabled. Command completions are matched by
  command-TRB pointer; transfer events are filed per (slot, endpoint) and matched by TRB pointer, so
  stale events from cancelled transfers are ignored.
- **Every wait is a deadline** on the monotonic clock (with a 1 µs-per-read fallback clock before the
  scheduler is up), never a spin count.
- **DMA safety.** Only `DmaBuf` memory — naturally aligned buddy blocks, never crossing a 64 KiB
  boundary, below 4 GiB when the controller lacks 64-bit addressing (`mm::buddy::alloc_below`) — is
  ever handed to the controller. Callers' buffers are copied through a per-endpoint bounce buffer. A
  timed-out transfer gets Stop Endpoint + Set TR Dequeue before returning; if recovery fails the
  controller is halted, so no buffer is ever freed while the controller can still reach it. Slots are
  freed only after a successful Disable Slot.
- **Bulk transfers** of up to 64 KiB per TRB and 16 chained TRBs (1 MiB) per TD; a short IN packet
  ends the transfer. Completion codes map to `Stall`, `Babble`, `Disconnected` or `Other(cc)`.
- **MMIO** is one 32-bit `ldr`/`str` per access from inline assembly on aarch64 — no writeback
  addressing forms, which HVF cannot emulate (it aborts with `Assertion isv failed`) — and 64-bit
  registers are written low half then high half.
- **Root ports only**: 100 ms debounce, then a second pass at +200 ms; USB3 ports wait for link
  training, with a warm reset if it fails. Hubs (USB 2 and SuperSpeed) are enumerated and their downstream ports scanned; a hub and everything behind it is re-enumerated from the connect-change latch after an unplug.

### Mass storage: bulk-only transport and SCSI

`drivers/usb/src/msc/` is hardware-independent and allocation-free. `Bot` frames CBW/CSW with an
incrementing tag and implements BOT 1.0 recovery (data-stage stall clears that endpoint and reads the
CSW; CSW stall retries once; anything malformed does a reset recovery). `ScsiDisk` probes LUNs with
`TEST UNIT READY` (every 250 ms, up to 10 s, tolerating UNIT ATTENTION), reads capacity with
`READ CAPACITY(10)` then `(16)` when needed, honours the write-protect bit from `MODE SENSE(6)`,
uses `READ/WRITE(10)` or `(16)` past 2^32 sectors in chunks of at most 120 KiB, and accepts 512- and
4096-byte sectors. Each command gets three attempts (with `REQUEST SENSE`), a reset recovery, and
three more; `ILLEGAL REQUEST`, `DATA PROTECT` and `Disconnected` are not retried.

[usb_storage.rs](../../drivers/src/usb_storage.rs) wraps each LUN as a `BlockDevice` named `sdX`,
flagged removable when the device says so (INQUIRY RMB: sticks and card readers, not USB hard disks), and registers it with `blkdev`, which scans its partitions (`sda1`, `sda2`, …).
It runs in the kernel init task after `usb_hcd::init()`, so the stick is registered before init's
first `/dev/root` attempt.

[usb_storage.rs](../../drivers/src/usb_storage.rs) issues READ/WRITE commands of up to 120 KiB (the 64 KiB chunk above was raised so a write-back run is a few whole commands), and its disk lock is a sleeping lock: the poll loop spins 300 us, then parks. Every command has a 30 s budget, and every failed attempt and reset is logged.

**The poll-yield deadlock.** The first stick boot hung all four CPUs at 400 % host CPU with no
watchdog output. This kernel runs syscalls with interrupts masked and every `spin::Mutex` is an
IRQ-off spinlock; the xHCI poll hook called `yield_now()` in the middle of F2FS/VFS block I/O, while
those layers held their locks. The parked lock holder could never run again and every other CPU
spun on the lock at IF=0. The fix (`02219e2`) follows the contract virtio-gpu already had: the poll
hook yields only when interrupts are enabled (boot-time enumeration); otherwise it spins inside a
preempt-disabled I/O window that opens an interrupt window every 256 polls, so ticks and deadlines
keep running but no task switch happens. The trade-off is that a stalled stick holds its CPU for the
whole retry ladder (5 s per transfer, 30 s per cache flush, up to six attempts plus a reset), and the
stall watchdog does not fire because ticks still arrive. Surprise removal is fast because
`Disconnected` is not retried.

### Reads before writes, and the slow-stick emulation

The PC's stick is a cheap USB 2.0 drive: a small write command takes 0.5 to 1.3 s (and is bimodal — a write outside the few allocation units the controller keeps open costs an allocation-unit merge of about a second), a read about a millisecond. The writes are background work (f2fs checkpoints, the kernel log flusher); the reads are what someone waits on. The USB layer therefore schedules by class (lanes nostall and readfirst):

- A read queues **ahead of every queued write or flush** on the disk lock (`LockClass::Prio`), so it waits only for the one write command already on the wire. The old scheme helped only a read that was already waiting when a writer queued, and never for writers that may not sleep (boot 16: 2135 ms of lock wait behind two queued 1 s writes). A queued write is overtaken by at most 64 reads, then later reads queue behind it.
- A sleepable write longer than one SCSI command hands the disk to waiting reads between commands and re-queues ahead of the other writes. A write or flush that may sleep also parks (at most 50 ms per request) while reads are queued.
- Every write registers its LBA range before queueing; a read overlapping a registered write waits for it first, so a read never overtakes a write to the same blocks. `SYNCHRONIZE CACHE` stays write-class. Only a disk whose caching mode page has WCE set gets one (`ScsiDisk::write_cache`); a stick without that page counts as write through, as in Linux, and is not flushed. Split writes were considered and left out: the cost is per command, not per byte.
- `KRawMutex::lock_class` queues a waiter by class (`Fifo`, `Prio` with a bypass bound, `Resume`), and callers that may not sleep are queued too and spin on their own entry.
- A disk-lock wait of 300 ms or more prints `[IOWAIT]` (at most one per second); the `[usbms]` summary every 5 s splits lock waits into reads and writes (count, average, max) and names the three tasks blocked longest ([debugging.md](../development/debugging.md#storage-stalls-hung-lockhold-iowait-and-the-five-second-summaries)).

`usbms.wryield=0` turns all of it off (one FIFO queue). The model of the stick lives in the driver: `usbms.delay_us=N` and `usbms.wdelay_us=N` add latency to every read or write command, and `usbms.au_kib=K usbms.au_open=N usbms.merge_us=M usbms.au_hit_us=H` charge M us for a write outside the N most recently written K-KiB units and H (default 4000) inside them. `usbms.delay_us=1500 usbms.au_kib=4096 usbms.au_open=2 usbms.merge_us=1000000` reproduces the PC's pattern in QEMU (worst read lock wait with the stallprobe and dbwrite benchmarks: 2000 ms to 1005 ms, at most one write ahead of any read where it was two). All the `usbms.*` knobs are in the [reference table](../servers/filesystems.md#kernel-command-line-knobs); the file-system half of the story is [Performance on slow media](../servers/filesystems.md#performance-on-slow-media).

### Keyboards and mice

`drivers/usb/src/hid/` drives **boot-protocol** HID interfaces (class 3, subclass 1, protocol 1
keyboard / 2 mouse) over xHCI interrupt-IN pipes (`xhci/intr.rs`, `0fff571`):

- Each pipe keeps eight one-packet transfers queued and is **harvested from the BSP timer tick**
  (100 Hz, IRQ context). The tick only `try_lock`s the controller — if a task is mid-transfer the
  reports wait in the controller for the next tick — drains events without any halting wait,
  recovers a halted endpoint through a small state machine spread over several ticks, sends LED
  reports as asynchronous control requests, and never allocates (event vectors are pre-sized).
- Keyboard reports are diffed into Linux key edges using Linux's `usbkbd` usage table; typematic
  repeat is generated as repeated **presses** after the console's `KDKBDREP` delay (default 250/33 ms),
  which is how PS/2 and the virtio keyboard deliver repeats and which libinput tolerates.
- Keys go to **event0** and the mouse to **event1**, the same evdev nodes as virtio-input, so the
  console, VT switching with Ctrl+Alt+Fn, and COSMIC need no change. Because libinput rejects a node
  that is both absolute and relative and the libudev shim knows only event0/event1, relative motion
  is integrated into an absolute position (one count = one framebuffer pixel, no acceleration).
- Caps/Num/Scroll LEDs follow the VT on screen, or the compositor's `EV_LED` writes while it owns
  the keyboard. Num Lock starts on (the console default).
- Only the first boot-keyboard interface of a device is used; report-protocol-only interfaces
  (QEMU's `usb-tablet`, media keys, the PC's USB microphone's HID interface) are listed as
  unsupported.

`lsusb` shows role, port and speed; init prints `lsusb --summary` above the first login prompt (and
again after the "NO GPU RENDERER" banner repaints the console) whenever USB devices exist. In QEMU,
`run-qemu.sh <arch> --usb-input[=kbd,mouse,tablet] [--no-i8042]` replaces virtio input with USB HID,
and `--no-i8042` removes q35's PS/2 controller so USB is the only keyboard.

### The "phantom input" that was not input

The first PC boot showed a dead keyboard and a console filling with digits after `login:`. The
digits were never input: they were **kernel diagnostics with their labels stripped**. Labels went out
through a UART-only path while numbers always went to the framebuffer as well, so on a machine whose
only console is the screen, lines like `[WDOG] cpu1 took no timer tick for ~12 s … pid=0 … local_ticks=0`
arrived as `1120000`. Decoding the photographed digits against the two printers that fire on a
normal boot matched every token (the watchdog's ages 2, 12, 22 … 302 s, and greetd's repeated
`[FORK]` lines). Fix (`0535f46`): a number now follows the route of the most recent label on the same
CPU. The decoded watchdog lines in turn exposed the sparse-APIC-ID bug below.

Real hardware could inject phantom input in other ways, so those were hardened in the same change
(`cfc35d7`): the i8042 driver used to read port 0x60 on every IRQ 1 without checking status or
presence. It now trusts the ACPI FADT `IAPC_BOOT_ARCH` 8042 bit (clear on the test PC: "no PS/2
controller, not probing"), otherwise detects the controller with a self-test, rechecks after the xHCI
BIOS handoff (which ends the firmware's SMM PS/2 emulation), masks IRQ 1 when absent, and accepts
only bytes with OBF set and AUX/parity/timeout clear. COM1 reading `0xFF` from an absent UART is now
"no data" instead of an endless stream of `0xFF` bytes.

## The kernel log on the stick

Debugging a machine whose only console is a monitor used to mean photographing the screen. The
stick now carries the log (`d4d2e9f`, `121b3bd`): every console byte also goes into a lock-free
2 MiB RAM ring, and `kernel/src/klog.rs` writes it to the raw log partition **on the boot disk**,
found by partition type, never by number. The partition holds four slots, so the last four boots are
kept; each slot is a 4096-byte header (magic `LEANLOG1`, boot counter, flush sequence, length, CRCs,
flags FULL/PANIC/LOST) followed by plain text, and the data is written before the header. The log is
flushed on `sync`, on `poweroff`/`reboot`, on panic, on hung-task reports (within a second), and
periodically with an **adaptive cadence**: every 2 s on fast media, but each flush schedules the next
10 times its estimated cost later (at most 30 s), and a flush estimated at 250 ms or more (the PC's
stick: 1 to 3.3 s) schedules it 50 times later (at most 5 minutes) — about 2% of the device's time
instead of 10%. After a hard hang the tail of the log can therefore be minutes old.

Two details keep the flusher from hurting the system it is logging (lane readfirst). It snapshots
under the state lock, **writes with no lock held** (in a context that may sleep, queued behind reads
like any write), and only then commits; poweroff waits, bounded, for a running flush and then writes
synchronously, and a panic does not wait and writes over it. And it does **not rewrite the header
page** on a periodic flush — an in-place write far from the data being appended is exactly the write
that costs an allocation-unit merge. Instead the header copy (magic `LEANLOGJ`, same layout) rides in
the same write command as the data, in the page right after the data end ("journal pages"); the real
header page is still written when the slot is claimed, at the first dump, on poweroff and on panic, so
an older reader still finds a valid, if older, log. Measured with the allocation-unit model on aarch64:
27 flushes down to 11 in the same run, and flush cost 1.1-2.2 s down to 0.004-1.75 s.

```sh
diskutil unmountDisk /dev/diskN                              # macOS
sudo ./scripts/read-usb-log.sh /dev/rdiskN > boot.log        # latest boot
sudo ./scripts/read-usb-log.sh /dev/rdiskN --all             # every kept boot, oldest first
./scripts/read-usb-log.sh stick.img                          # a QEMU image
```

`read-usb-log.sh` takes the newest valid journal page of the slot's boot (highest flush sequence, at
the page its own length says) and reports on stderr which boot, slot and byte count it read, plus any
flags — so a redirected run that wrote an empty file says why. Header flags say whether the slot
filled up (FULL), the ring overran (LOST) or the kernel panicked.

The log is also the diagnostics channel for everything else on this page: init copies the tail of
`greetd.log` to the console when the graphical login dies young
([login.md](../desktop/login.md#when-the-greeter-dies-young)), every firmware load logs its CRC
([drivers.md](drivers.md#firmware-loading)), and the NVIDIA bring-up writes whole lines through the
console sink (UART, log and framebuffer together).

## CPUs on real topology

`arch_cpu_id()` on x86_64 used to be the raw LAPIC ID, indexing per-CPU arrays of eight. QEMU's IDs
are dense; the PC's are 0,2,4,6, so slots 1 and 3 belonged to no CPU and the watchdog reported them
dead from boot. `smp_init` also woke every AP with a broadcast SIPI while having stacks for only
seven. Since `963c681` CPUs get **dense indices** (`MAX_CPUS` = 64) assigned as each AP actually comes
up, APs are enumerated from the ACPI MADT (Local APIC and x2APIC entries) and started one at a time
with targeted INIT/SIPI, `IA32_TSC_AUX` holds the dense index, and x2APIC mode is used when the
firmware hands over in it or an APIC ID exceeds 254. The PC logs
`[SMP] 4 CPUs online (xAPIC) cpu:apic 0:0 1:2 2:4 3:6`. aarch64 gained the same treatment from the
MADT or the device tree. Details: [kernel/scheduler.md](../kernel/scheduler.md) and
[kernel/arch-x86_64.md](../kernel/arch-x86_64.md).

## Power

`poweroff` and `reboot` work on the PC through the ACPI tables parsed at boot: the FADT's PM1a
control block and `RESET_REG`, and `\_S5_` from the DSDT. The test PC reports
`PM1a_CNT=0x1804`, `\_S5_ SLP_TYP=7`, `RESET_REG=0xCF9 value 0x06`, and powers down cleanly. Reset
falls back from `RESET_REG` to the keyboard controller, port `0xCF9`, then a triple fault. See
[kernel/arch-x86_64.md](../kernel/arch-x86_64.md). The laptop adds an AML interpreter, an embedded controller, battery/AC and backlight, warm reboot and a suspend path; see [the laptop section](#acpi-power-battery-backlight-and-hotkeys).

## NVIDIA RTX 3070

### Why this matters, and the decision

COSMIC renders only on a hardware GPU (see [graphics/README.md](../graphics/README.md)); with no GPU
driver (or with `nvrm.start` off) the PC boots to the console and init prints `## NO GPU RENDERER: the graphical login (COSMIC)
was NOT started.` That is correct behaviour, not a bug. Getting the desktop and Firefox onto the PC
needs a driver for its GPU.

The plan, decided 2026-10-07 after comparing two independent designs:

| Layer | Choice | Why |
|---|---|---|
| Kernel | **NVIDIA's OpenRM** (`open-gpu-kernel-modules`, taken under its MIT licence) linked into the kernel behind an `os_*`/`nv_*` shim | The same approach Haiku's `nvidia-haiku` port proved on real cards; RM already knows how to boot GSP firmware on every recent GPU. |
| Userspace | **Upstream Mesa NVK** (with the NAK compiler) + **Zink**, unmodified | NVK is the maintained open Vulkan driver; Zink gives GL on top, as on the virtual GPUs. |
| Glue | A **nouveau-UAPI translation** in the DRM server | NVK speaks the nouveau kernel interface. The driver name must be exactly `nouveau`, version ≥ 1.3.1, and `VM_INIT` must succeed, or Mesa falls back silently. |
| Display | Reuse the GOP framebuffer, blit with a copy engine; no modesetting | The firmware already lit the display; modesetting is a large, separate project. (Implemented as stage M8, below.) |

Kill criterion: if the shim could not reach GSP `INIT_DONE` within about four weeks, fall back to
porting nouveau's MIT-licensed r535 GSP code to Rust. (`nova-core` is GPL-2-only and serves as a
reference only.) The overall estimate is four to six months.

### Stage G1: a read-only probe

`drivers/src/nvidia_probe.rs` (`b92798a`) runs before the block layer and is a silent no-op unless a
class-0x03 function from vendor `0x10de` exists. It logs `[NVPROBE]` lines for config space, BAR
sizing (decode off, everything restored), capabilities including Resizable BAR (via the ACPI MCFG
ECAM window on x86_64, because port `0xCF8` reaches only 256 bytes), `PMC_BOOT_0`/`PMC_BOOT_42`
decoded as nouveau does, a PTIMER liveness check, the VBIOS (PROM window with the ROM-shadow bit
handled as nouveau does, falling back to the expansion ROM BAR; PCIR images, BIT table, CRC), and
where the GOP framebuffer lies within the GPU's BARs. It is bounded by a 600 ms budget. Command-line
options: `nvprobe.off=1`, `nvprobe.dumpvbios=1` (base64 VBIOS in the log, 5 s budget), and two test
modes for QEMU.

On the PC it found `10de:2484` (subsystem `1043:87be`), BAR0 16 MiB at `0xF6000000`, BAR1 256 MiB at
`0xE0000000`, BAR3 32 MiB, a Gen4 x16 link idling at Gen3, chipset `0x174` GA104, and the GOP
framebuffer at `BAR1+0x0`. (Its best-effort VRAM decode printed 2 GiB for an 8 GiB card; that register
decode is not trusted.)

### Building OpenRM freestanding

`ports/openrm/` pins OpenRM **570.86.16** — the tag `nvidia-haiku` builds on, so a working reference
port uses the same code — and its GSP firmware, extracted from NVIDIA's `.run` package by `fetch.sh`
(`linux-firmware` cannot be used: RM refuses a GSP image whose version differs from its own). All four
artefacts are pinned by SHA-256; nothing NVIDIA ships is committed. `build.sh` runs NVIDIA's own
Makefile **unmodified**, swapping only the toolchain (clang with a `linux-gnu` triple, rust-lld); the
Makefile's flags already match the kernel target (code model kernel, no red zone, soft-float, no
SSE). The result, `libnvrm.a` (14.4 MB), has no compiler-runtime, TLS or floating-point imports; its
import list is exactly the 344-symbol OS interface. A licence audit of all 2,650 compiled files found
MIT plus permissive BSD-3, zlib and SciTech components and no GPL-only file.

```sh
ports/openrm/fetch.sh                      # source + firmware, sha256-verified
./scripts/build-all.sh --nvidia            # libnvrm.a + x86_64 kernel with --features nvidia
```

The kernel links it through the `nvidia-rm` crate ([drivers/nvidia](../../drivers/nvidia/src/lib.rs)),
an optional x86_64-only dependency enabled by the kernel feature `nvidia`. A generated table keeps all
208 RM entry points alive so any unresolved OS symbol fails the link. **The default kernel is
byte-for-byte identical with and without the crate in the tree** — the hook in `kernel/src/init.rs`
is deliberately one line, because inserting lines shifts the panic locations baked into the binary.

### Stage G2: the OS shim and GSP boot

Of the 344 OS callbacks, 158 are hand-written Rust, 22 live in a small C glue file, and 164 are
generated stubs that log their name and fail. Of the 146 symbols `nvidia-haiku` really implements,
141 are implemented here; everything Haiku leaves as a panic stub (libspdm, NVSwitch, power
management, NUMA, vGPU, …) stays a stub, on the reasoning that a port running NVK on real cards
evidently never reaches them. The shim stands on new generic kernel facilities (`a1a6d71`): sleeping
mutexes, rwlocks, semaphores, wait queues and completions with an in-IRQ/may-sleep context check,
kernel threads, work queues, hrtimers, a kernel virtual address allocator with `ioremap`/`vmap`, an
IDT vector allocator with MSI/MSI-X, and `request_firmware` reading files from the mounted root. See
[drivers.md](drivers.md) and [kernel/scheduler.md](../kernel/scheduler.md).

The shim's `os_is_administrator` answers from the **host** `CAP_SYS_ADMIN` capability (lane idroot0, 2026-11-21), not from `euid == 0`: a process that is root only inside a user namespace (a rootless container) is no longer RM's administrator, as on Linux. The same change moved the DRM debug ioctls to the same check.

The bring-up runs the Linux `nv_pci_probe` + `nv_start_device` sequence step by step in an `[nvrm]`
kernel thread started after userspace init (so init's PID is unchanged and the root filesystem,
which holds the 63 MB GSP image at `/lib/firmware/nvidia/570.86.16/gsp_ga10x.bin`, can appear):

| # | Step | Touches the GPU |
|---|---|---|
| 0 | `rm_init_rm` (+ registry overrides) | no |
| 1–2 | PCI handle and config dump; BAR sizing; GOP framebuffer vs BAR1 | config space |
| 3–5 | event locks; `rm_is_supported_device` (maps BAR0); RM private state | MMIO reads |
| 6–7 | wait for the real root; preload and CRC the GSP image | no |
| 8–9 | enable memory decode and bus mastering; MSI + ISR, bottom half on a work queue | yes |
| 10 | `rm_init_adapter`: VBIOS/FWSEC, firmware, radix3/WPR, booter, **GSP-RM `INIT_DONE`** (polled) | yes |

A `[nvrm-wd]` watchdog heartbeats every 10 s, dumps the last 32 callbacks every 30 s, and after
`nvrm.timeout` (90 s) aborts the step: the RM thread parks at its next sleepable callback, and if it
does not, bus mastering is cleared and MSI masked. The log is flushed to the stick before every risky
step. Options:

| Option | Meaning |
|---|---|
| `nvrm.start=1` | full bring-up (default: `rm_init_rm` and detection only) |
| `nvrm.stop_after=<step>` | stop after a named step, for bisection |
| `nvrm.timeout=<s>`, `nvrm.roottimeout=<s>` | watchdog budget per step (90), wait for the root (180) |
| `nvrm.loglevel=<n>`, `nvrm.reg=Name:val,…` | RM message floor; RM registry overrides |
| `nvrm.nomsi=1` | skip MSI (`INIT_DONE` is polled, so step 10 is still reachable) |
| `nvrm.testdev=`, `nvrm.fakegpu=`, `nvrm.fakehang=` | QEMU rehearsals against the `edu` device |
| `nvrm.conhold=0`, `nvrm.constress=<n>` | stop holding the console during the GSP boot window; print n console lines inside it ([below](#the-console-hold)) |
| `nvrm.selftest=ce\|abi`, `nvrm.selftest_stop/skip/hold/loops/fbphys` | the in-kernel RM client self-test (G3) |
| `nvrm.uapi=0`, `nvrm.uapi_log=<n>`, `nvrm.uapi_timeout=<s>` | the nouveau UAPI: do not register it; log level (0 errors, 1 every ioctl, default; 2 with arguments); kill a channel with no progress for this long (10) |
| `nvrm.kms=0`, `nvrm.kms_log=0..2` | the copy-engine KMS: opt out; log level |
| `nvrm.nomcfg=1` | do not give RM the ACPI RSDP |
| `nvrm.vktest=1`, `nvrm.desktop=0\|1` | run `/bin/nvk-autotest` at boot and keep the graphical login off (`vktest=1` without `desktop=1`); `desktop=0` keeps COSMIC off. Otherwise COSMIC starts on a nouveau card0 |

The rehearsals covered what QEMU can: 41/41 callback checks against QEMU's `edu` PCI device (config
space, MMIO, MSI, DMA in both directions through `nv_alloc_pages`, locks, delays, firmware), the full
start sequence on a stand-in device, both watchdog hang modes, and the firmware loaded from a USB
stick's root. `scripts/nvidia-test-stick.sh <device> [--quick] [--cmdline "…"]` builds everything and
writes a stick with `nvprobe.dumpvbios=1 nvrm.start=1`.

### Result on the RTX 3070 (2026-10-08)

The first hardware run passed G2 on the first try:

```
NVRM: GPU 0000:01:00.0: RmInitAdapter succeeded!
[nvrm] +11035ms ==== rm_init_adapter OK in 3528 ms: GSP-RM is up (INIT_DONE) ====
[nvrm]   device name: NVIDIA GeForce RTX 3070
[nvrm] callbacks reached: 78 distinct
[nvrm] stubs hit 0, RM log lines 17, isr 2, bh 1
```

The GOP console survived GSP initialisation (the framebuffer is at BAR1's base, so RM keeps a console
mapping when BAR1 goes virtual), and the machine powered off cleanly afterwards. Findings:
RM's `clPcieReadWord()` on the upstream bridge failed (an assertion in its LTR check, non-fatal; fixed since by handing RM the ACPI RSDP, see G3), and
the USB stick answers `SYNCHRONIZE CACHE` with a CHECK CONDITION whose sense data is all zeroes,
logged repeatedly as `flush failed`.

### G3: an RM client in the kernel

`drivers/nvidia/src/client.rs` is the kernel's own RM client (the `rm_kernel_rmapi_op` entry point Linux's in-kernel clients use), with C glue in `ports/openrm/glue/lnv_rmapi.c` and a typed Rust API; every parameter block and constant the Rust side uses is checked against NVIDIA's headers at run time (161 entries, 0 mismatches). RM also gets the ACPI RSDP now, which removed the two boot-1 warnings (`PCIE config space is inaccessible`, the `clPcieReadWord()` assertion). `nvrm.selftest=abi` proves the client path in QEMU with no GPU; `nvrm.selftest=ce` is the hardware test — device, subdevice, VA space, sysmem and vidmem, channel group + channel + copy engine, doorbell submission: CE fills and copies with semaphores polled by the CPU, colour bars drawn into the GOP console's VRAM, 1000 timed round trips, reverse teardown. It **passed on the RTX 3070 on 2026-10-08**.

### Stage M5/M6: the nouveau UAPI and NVK

`drivers/nvidia/src/uapi.rs` (lane nvuapi) registers a `gpu_uapi` backend with the DRM server after `rm_init_adapter`: card0 and renderD128 answer as `nouveau` 1.4.0 with the NVIDIA PCI identity, which is what makes Mesa choose NVK (with `HAS_VMA_TILEMODE=1` Mesa 25.3's loader also picks Zink for the nouveau device by itself and NVK advertises `VK_EXT_image_drm_format_modifier`). One RM client per DRM open. `VM_INIT` creates a `FERMI_VASPACE_A`; `VM_BIND` maps each range as a fixed-address `NV50_MEMORY_VIRTUAL` (PTE kind from the range) or into a sparse range (`uapi_vm.rs` holds the bookkeeping, host-tested); `GEM_NEW` allocates contiguous snooped sysmem (mmap by physical address) or VRAM; `CHANNEL_ALLOC` creates a graphics GPFIFO channel with an error notifier and the engine classes NVK asks for over NVIF; `EXEC` writes GPFIFO entries plus a semaphore-release fence segment and rings the doorbell. Fences are read lock-free by the DRM syncobj layer, which gained timeline syncobjs (a model of Linux's fence chain), `TIMELINE_WAIT/QUERY/SIGNAL/TRANSFER` and sync files: `SYNCOBJ_HANDLE_TO_FD`/`FD_TO_HANDLE` with the sync-file flags, `DMA_BUF_IOCTL_EXPORT/IMPORT_SYNC_FILE` (per-object reservation fences), `DMA_BUF_IOCTL_SYNC` and `SYNC_IOC_MERGE/FILE_INFO` (a sync file is an eventfd signalled from the DRM tick when its fence retires), gated on a GPU UAPI backend or `drm.syncfile=1` so the virtio paths answer exactly as before. A watchdog kills channels that hang or report an RM error.

The first NVK run on the PC killed every channel that lived through one poll (`nvktest fill` got `VK_ERROR_DEVICE_LOST`, lane nvwd): `GET_WORK_SUBMIT_TOKEN` also writes the token into the channel's error context as a timestamped notification, and the watchdog treated any nonzero entry in slot 0 as an RC error. The token is now moved to slot 3 with `SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX`, as `nvidia-push` does, and RC errors are detected by slot-0 status only, as UVM does. The channel-kill, hang and Xid lines now reach the PC's monitor whole through the console sink.

`nvktest` `dlopen`s the NVK ICD and runs `info`, `fill`, `timeline`, `compute` (buffer add), `triangle` and `triangle_depth` (a PPM and a base64 32×32 copy in the log) and `timestamps`, with bounded waits. **M5** (NVK enumerates the 3070) and **M6** (the triangle: 8/8) passed on the PC. `init` runs `/bin/nvk-autotest` when the command line has `nvrm.vktest=1` (off by default; `--cmdline "nvrm.vktest=1"` on the test stick); it recaps every subtest before the `done` line, because on the PC the console is the monitor and `[INFO]` lines scroll the results away.

### Stage M8: KMS by copy-engine blits

A second backend seam, `gpu_kms`, sits next to `gpu_uapi`: it wraps a backend GEM handle in a framebuffer (`ADDFB`/`ADDFB2`), presents it and destroys it, while the synthetic connector, CRTC and plane, the atomic properties, flip events, DRM master and the console hand-off are reused unchanged. `drivers/nvidia/src/uapi_kms.rs` is an RM client of its own with a `c7b5` channel on the first async copy engine and RM's console memory (the GOP surface) mapped into its VA space, **verified at boot by a CE read-back against BAR1** before the seam is registered. `ADDFB2` dups the GEM memory and maps it once; a present waits for the producers' fences, issues one 2D copy per damage rectangle (pitch-linear, or block-linear de-tiled by the CE) and waits for the semaphore. While a KMS backend is registered the connector lists only its fixed mode and refuses others (`SETCRTC`, atomic `MODE_ID` including `TEST_ONLY`), the primary plane advertises `IN_FORMATS` = XR24/AR24 × LINEAR, `ADDFB2_MODIFIERS` is 1 and the cursor plane is hidden; flip events come from an hrtimer at a synthetic 60 Hz vblank instead of the BSP tick. Dumb buffers keep the CPU copy into the GOP surface. `nvrm.kms=0` opts out. `nvkmstest` (dumb, nouveau GEM and NVK-rendered dma-buf buffers each flipped N times with events while a bar moves, scanout pixels checked through `/dev/fb0`, an atomic modeset and flip commits, a refused non-listed mode, then `DROP_MASTER` and a check that the text console is back) passed 6/6 on the PC. If the boot-time probe fails the line now says what each side read (word 0 and the all-ones/zero counts of the BAR1 view, the copy engine's read-back, the surface address and its phys attributes) and names the two clear cases: BAR1 reading all-ones (the console cannot update either: power-cycle) and a copy engine that wrote nothing.

### OpenGL and the desktop: Zink on NVK

`gpu-env` starts COSMIC on a nouveau card0 (Zink on NVK) unless the command line has `nvrm.desktop=0`, or `nvrm.vktest=1` without `nvrm.desktop=1` (the autotest boot, whose `nvkmstest` needs DRM master). `nvgltest` runs GLES through GBM/EGL: info (`GL_RENDERER` is `zink Vulkan 1.4 … NVK GA104`, OpenGL ES 3.2), an FBO triangle, linear and tiled `gbm_bo`s rendered through EGLImages and read with `gbm_bo_map`, a **scanout** subtest allocating exactly what cosmic-comp does (`XRGB8888`, modifier `LINEAR`, `SCANOUT|RENDERING`) because the KMS advertises only linear XR24/AR24, PRIME re-import, EGL fences and native-fence sync files, a dma-buf sync file, and throughput; 8/8 on the PC, run after `nvktest` and again on card0. Boot 6 ran a COSMIC session on the 3070.

### Waiting for the card

The OpenRM bring-up takes seconds after init, and greetd used to start about 0.8 s after init, so `gpu-env` found no renderer and the graphical login was refused for good once the root got fast enough to expose the race (boot 9). The kernel now publishes `/proc/nvrm_state` (`absent`, `probing`, `ready`, `failed`; `probing` is set when `nvrm.start=1` and a GPU exists, `ready` at the end of the UAPI registration after the KMS seam, `failed` if the bring-up fails or the watchdog finds the RM thread unresponsive); `gpu-env` polls it every 250 ms (cap 90 s) while `probing`, and init restarts the graphical login once if greetd exited 78 meanwhile. `nvrm.fakestate=<secs>:<ready|failed>` rehearses it in QEMU.

### The console hold

Boots 14 and 15 lost KMS: the surface probe read `0 of 8192 words equal`, BAR1 read `0xbad0ac9d` (the RC watchdog's GPPut garbage). RM brackets the GSP boot (FWSEC/booter, WPR2, GSP-RM's FB/MMU init, BAR1 going virtual) with `os_disable_console_access`/`os_enable_console_access`; Linux takes `console_lock()` there so fbcon stops touching the framebuffer, but ours only logged. On the PC the console surface is the GOP framebuffer in VRAM behind BAR1, and every scroll re-blits all 3 MiB of it. Boots 14 and 15 printed 29 and 24 console lines (the NIC dump of the network autotest) inside the window; every boot that reached `NVIDIA KMS ready` printed at most 6 there. Nothing had been corrupted: the faster root filesystem had merely moved that dump into the window. `drivers::framebuffer::hw_hold` now holds the console while RM has it disabled: `fb_flush` keeps the dirty box and returns, `fb_dev_written` does not read the surface back, a console without a shadow drops output, and the release repaints once. `nvrm.conhold=0` turns the hold off and `nvrm.constress=<n>` prints n lines inside the window (40 ms apart) to make the hazard deterministic, for an A/B on the PC. The investigation excluded the firmware itself: every load logs its CRC (the on-stick copy and the read path matched the host's `crc32=0x28191e52` for `gsp_ga10x.bin`), and the image is re-checked when RM has consumed it ([drivers.md](drivers.md#firmware-loading)).

### What stalled, and what was done about it

The month's slowest lessons were not about the GPU. With root on a USB 2.0 stick the system froze in ways QEMU never shows, each traced to a lock held across device I/O. In order: boot 6, 61 `[WDOG]` stalls from CPUs spinning IRQs-off on the F2FS lock behind USB-stick reads (`nvstall`: a fair ticket lock whose IRQ-masked waiters open interrupt windows and service TLB shootdowns, plus read-only shared mmaps demand-paged instead of copied whole per process); boot 7, the same lock held across synchronous small writes with its waiters spinning with preemption off, so up to 3 of 4 CPUs burned while one task waited on the stick (`fsio`: a sleeping lock, bulk reads with the lock dropped, write-back batching); boot 10, a thread parked in filesystem I/O reaped by `exit_group` while it held the (now sleeping) lock, which froze every later login (`loginhang`); boot 11, an exit-time stall of tens of seconds on a machine with more than 16 GiB of RAM (`buddyhigh`, [memory.md](../kernel/memory.md#buddy-allocator)); boot 12, the filesystem lock held 93-99% of wall time once Firefox started (`f2fsperf`, `quietio`); boot 13, metadata reads under the lock queued behind 0.5 s write commands (`nostall`, `readfirst`); boots 14 to 17, the console hold above, the stick's allocation-unit write latencies (`readfirst`), then fsync cost (`fsyncbatch`: per-file and grouped fsync), a page cache for file data (`pagecache`) and Firefox's certificate churn (`ffchurn`). Each is described, with its numbers, in [Performance on slow media](../servers/filesystems.md#performance-on-slow-media), [the page cache](../kernel/memory.md#the-unified-page-cache), [Reads before writes](#reads-before-writes-and-the-slow-stick-emulation) and [Firefox's prefs](../userland/ports.md#firefox). By boot 12 YouTube played with sound on the GPU; by boot 13 the filesystem lock was held 9.9% of the time and the long stalls were gone.

### NVIDIA as a module

`NVIDIA` is a `tristate` in Kconfig (x86_64 only, `n` in every defconfig; the laptop and Pi configs stay `n`). `=y`, or `build-all.sh --nvidia`, links OpenRM into the kernel as above. `=m`
builds `nvidia.kmod` (about 10 MiB, module slots 384-447) from `modules/nvidia` and `libnvrm.a` ([kernel/modules.md](../kernel/modules.md#nvidia-openrm-as-nvidiakmod) has the build and test
details). The pieces that made it possible are worth knowing because they are also the rules for any module with a long-lived thread: OpenRM reaches the scheduler, memory manager and driver
internals only through one `crate::kenv` seam (`scripts/nvidia/seamcheck.sh` enforces it), the late-start and kexec-unload hooks are registries in `drivers::gpu_hooks`, the module gets 37
owner-checked `kapi_*` exports, and `init` returns `ENODEV` with nothing registered when no `10de` display function exists. `rmmod nvidia` works while no GPU has registered DRM/KMS, and
answers `EBUSY` once DRM/KMS is up or while the GPU bring-up is running; after that the module is permanent until reboot, as for i915. The loadable build passes `nvmodtest` in QEMU (load and unload
three times against QEMU's `edu` device) but has **not been run on the RTX 3070** (GSP `INIT_DONE` from a module, the copy-engine self-test and NVK are still to be re-verified on the PC). Separately,
the kernel virtual-address window now reuses a freed range once its unmap flush is acknowledged (first fit, neighbours merged; un-acknowledged ranges still wait for the cursor to wrap), so repeated module loads no longer consume fresh address space and page-table pages.

## Ethernet (Realtek r8169)

`drivers/src/r8169.rs` (lane r8169) drives the RTL8111/8168 family (PCI ids `10ec:8168/8161/8136/8169/8167`, and `10ec:8125` for the RTL8125B since lane r8125, see the section at the end; other 8125 revisions and the 8126 are refused). Probe: D3 to D0, ASPM off, memory and bus master, the first memory BAR mapped uncached, `TxConfig` XID read into a MAC version (Linux's `RTL_GIGA_MAC_VER_xx` numbering so reports compare with the reference tables), the 8168g+ MAC hand-over from the OOB firmware, chip reset, the MAC address from ERI/IDR, 256 + 256 descriptor rings with 2 KiB buffers all below 4 GiB, and MSI on x86_64. A `[r8169]` thread loads the optional PHY patch `/lib/firmware/rtl_nic/<chip>.fw` (Alpine's `linux-firmware-rtl_nic` (`ports/alpine/firmware.list`) stages it; the firmware parser and interpreter are host-tested in `drivers/r8169-tests`), applies per-chip MAC tables (8168b through 8168h/ep) and PHY tables (8168g/gu/h; other revisions use the generic path and the log says so), turns EEE off, autonegotiates, and then polls the PHY status every 250 ms: link lines, register dumps at 10, 30 and 120 s without link, and a TX watchdog (frames in flight with no completion for 5 s reset the chip). `drivers/src/netdev.rs` dispatches: `eth0` is virtio-net if present, else r8169; the net server restarts DHCP on link up and serves `/proc/net/nic`.

The first data path was polled at 100 Hz, which together with a 64 KiB TCP window made the PC's downloads 2 Mbit/s; lane netperf made RX interrupt-driven in the NAPI style and the net daemon kick-driven ([networking.md](../servers/networking.md#design-decisions-and-refuted-premises)).

**Interrupt protocol (lane r8169irq, needs PC confirmation).** Boot 16 had two RX stalls (watchdog chip resets at about 235 s and 245 s) with `IntrStatus=00d4` (RxDescUnavail 0x10, RxFIFOOver 0x40, TxOK, TxDescUnavail) while `IntrMask=807b` enabled 0x10 and 0x40, and zero overflow interrupts counted. The chip's MSI fires on the rising edge of `IntrStatus & IntrMask`; the old ISR masked only RxOK and acked only the bits it had read, so an enabled bit latched between the read and the ack (RxFIFOOver right after RxDescUnavail is the natural order) kept the condition asserted: no further MSI, and nothing acked those bits again (the daemon's re-arm acked RxOK only). Now, as in Linux's `rtl8169_interrupt`/`rtl8169_poll`: the ISR writes `IntrMask=0`, acks exactly the status it read and kicks the daemon; the daemon's `rx_rearm` (after draining) writes the mask, re-reads `IntrStatus` and, if an enabled event is pending, masks, acks and polls again instead of trusting the unmask edge, and acks latched bits outside the mask so none stays set. The enabled set is Linux's for 8168 parts minus TxOK (`RxOK|RxErr|TxErr|LinkChg`); RxDescUnavail/RxFIFOOver are handled by acking and draining, never by a reset (SYSErr and the overflow bits stay enabled on MAC versions <= 6). `r8169_hw::irq_service`/`irq_rearm` hold the protocol and `drivers/r8169-tests` runs it against a model of the edge-triggered interrupt logic (the old sequence wedges there, the new one survives random interleavings).

The **RX watchdog** is the last resort: no frame consumed for 2 s while RxDescUnavail/RxFIFOOver were seen or the `rx_missed` tally rises. Frames waiting in the ring mean the net daemon is not draining: `RX backlog:` is logged once and the daemon kicked, no reset. Otherwise `RX stall: ... soft recovery #N` acks the status and re-arms the mask; a stall still there a second later resets the chip (`RX stall persists ... rx reset #N`). Each line carries the ring fill, how long ago the daemon polled and re-armed, interrupts since frames stopped and a register dump; `RX resumed ...` closes an episode. A `[r8169] stats 30 s:` line (only when counters moved) reports frames, interrupts, `rx_desc_unavail`/`rx_fifo_over` seen, **`irq recheck rescued +N (total M)`** (enabled work found pending right after unmasking: the case the re-check exists for; it can also count a frame that arrived after the ring check, which the unmask edge would have caught) and the stall-recovery totals. `/proc/net/nic` has the same counters (`irq_recheck_rescued`, `rx_desc_unavail_seen`, `rx_stall_recoveries`, `resets: N (rx stall M)`). Boot 17 (no CPU/storage stalls) had no RX stall.

| Option | Meaning |
|---|---|
| `r8169.disable=1` | do not touch the NIC |
| `r8169.fw=auto\|1\|0` | PHY firmware: auto (default, load when present), 1 (wait up to 120 s for the root), 0 (skip) |
| `r8169.msi=0` | no interrupts at all (pure polling) |
| `r8169.rxirq=0` | MSI for link and errors only; RX polled (1 kHz when busy) |
| `r8169.eee=1` | keep Energy-Efficient Ethernet (default off) |
| `r8169.speed=100` | advertise 10/100 only (bad cable or switch diagnosis) |
| `r8169.debug=1` | register dumps at link events |
| `net.test=1` | init runs `/bin/net-autotest` (`netcheck`); off by default, `--cmdline "net.test=1"` on the test stick |

Not done: checksum offload, TSO, jumbo frames, INTx on x86_64 (no `_PRT`: falls back to polling), aarch64 MSI.

## Audio (Intel HD Audio)

The PC's onboard codec is driven by `drivers/src/hda.rs` behind the same kernel audio server as virtio-sound; see [audio.md](../audio.md#the-intel-hd-audio-driver). HDA is also available as a loadable module (`kmodnetsnd`, see [kernel/modules.md](../kernel/modules.md)). `snd.backend=auto|virtio|hda` selects the backend and `snd.test=1` runs `/bin/snd-autotest` (off by default; `--cmdline "snd.test=1"` on the test stick).

## The NVIDIA test stick

`scripts/nvidia-test-stick.sh <device> [--yes] [--gpt] [--quick] [--cmdline "args"]` (or `--image <out.img>`) builds libnvrm, the x86_64 kernel with `--features nvidia` and the root image (staging the GSP firmware, the `rtl_nic` PHY patches and the NVK tests) and writes a stick with `write-usb.sh`. Its default command line is `nvrm.start=1`, which boots straight to the graphical login; the boot self-tests (`nvrm.vktest=1`, `net.test=1`, `snd.test=1`) are opt-in through `--cmdline`; `--cmdline` words are composed with it, a later `key=value` replacing an earlier one (the kernel also takes the last value of a repeated key), and the result is printed. `--quick` reuses the existing userland, initrd and Limine from a previous `build-all.sh`. Before writing it prints the host crc32 of every staged firmware file, to compare with the `[FW]` lines.

Lazy fsync was on by default here until lane f2fsync (boot 17: Firefox fsyncs took 4 to 12 s, each forcing a multi-second checkpoint). An fsync of a regular file now writes only that file (a roll-forward record, [filesystems.md](../servers/filesystems.md#performance-on-slow-media)), so the stick is strict again; `--cmdline f2fs.fsync=lazy` still turns it on for the cases that must checkpoint.

Bisect knobs that need no rebuild (edit the stick's `limine.conf` cmdline between boots): `nvrm.conhold=0`, `nvrm.constress=<n>`, `f2fs.nostall=0`, `usbms.wryield=0`, `f2fs.fsyncbatch=0`, `pcache=0`; the full list of storage knobs is in [filesystems.md](../servers/filesystems.md#kernel-command-line-knobs). The kernel log of the last four boots is read back with `read-usb-log.sh`.

## HP EliteBook 840 G5 (laptop)

The second real machine is an HP EliteBook 840 G5: Core i5-8350U (Kaby Lake-R, Gen9.5 GT2 "UHD 620", `8086:5917`),
Sunrise Point-LP PCH, eDP panel, NVMe, Intel e1000e Ethernet, Intel 8265 Wi-Fi and Bluetooth, an Alpine Ridge
Thunderbolt 3 controller, a Synaptics I2C touchpad with a PS/2 trackstick, an integrated UVC webcam and an HDA
codec with an internal microphone. It boots from the same Limine USB stick as the desktop PC. The whole
machine is Intel, so none of the NVIDIA work applies; the graphics driver is `drivers/src/i915/` (Mesa iris and
ANV on an i915 UAPI, KMS on the eDP, COSMIC on the GPU; see [graphics/drm-kms.md](../graphics/drm-kms.md#the-i915-backend)).
Remote deployment and logs: [development/remote.md](../development/remote.md). `lapinv` (`lapinv=0` disables,
`lapinv.smbus=0`, `lapinv.acpi=1`) prints a read-only device inventory at boot: the ACPI `_HID`/`_CID` walk
(84 `_HID` and 17 `_CID` on this machine), every PCI function with BARs, the TPM 2.0 (Infineon, TIS), the
Thunderbolt NHI state (firmware connection manager) and the Intel SMBus; the inventory and its gap table are in
`artifacts/notes/laptop-device-inventory-2026-10-27.md`.

Several drivers here are loadable modules (e1000e, HDA, iwlwifi, i915, UVC, USB HID, USB storage, NVMe, virtio-blk, virtio-keyboard, USB Bluetooth);
see [kernel/modules.md](../kernel/modules.md) for how they are built, aliased and autoloaded.

### Updating the laptop kernel

`scripts/device-update.sh laptop <expected-tag> --via-linux USER@HOST [--trial-only] [--append ARGS] [--persist ARGS]` ([scripts/device-update.sh](../../scripts/device-update.sh), lanes devdeploy1 and devupdfix, 2026-11-27) does the whole trial cycle inside **one** device lock, so the check that the booted kernel is the one just deployed and the promote cannot be separated. It needs a build newer than HEAD's commit and `LEANDROS_REMOTE` set to the laptop. Steps: `remote.py deploy-kernel --reboot` (the laptop's firmware default is Linux, so the trial reboot must hop through Linux with `--via-linux`; see [development/remote.md](../development/remote.md#trial-kernels)); ssh works; `booted_slot` is `trial` and `booted_kid` equals the deployed id; `uname -v` contains the tag; the `espctl klog` has no panic, WDOG or oops line; then a **netwatch window** (default 180 s, `DEVUPDATE_NETWATCH_WAIT` overrides) in which the trial must stay up, proven by a marker file the script writes on *this* boot (the marker `remote.py` writes is created before the reboot, so it cannot serve; the first version used it and could never promote); finally `remote.py promote`, and the new `good` id must equal the deployed one. Any failure exits 1, prints the recovery (a power cycle boots the old good, or pick it in the Limine menu) and leaves the previous good in place. `--trial-only` runs every step except the promote (the trial boots once, the previous good stays); `--append` puts arguments on the trial entry only, `--persist` is `--append` whose arguments the promote keeps on the good entry (otherwise a promote leaves the good entry's arguments as they were, so trial knobs never become defaults). It never changes the default boot entry and never prints a command line or secret. The Pi form is in [raspberry-pi-5.md](raspberry-pi-5.md#scriptsdevice-updatesh).

### ACPI power, battery, backlight and hotkeys

Lane `lappower` added `drivers/src/acpi_power/`: an AML interpreter in pure `core`+`alloc` behind a `Host` trait
(the DSDT and SSDTs are loaded into a namespace; Field/IndexField/BankField over SystemMemory, SystemIO, PCI_Config,
EmbeddedControl and SystemCMOS; `_OSI` answers as Windows; a `While` is capped at 100k iterations or 2 s), a polled
embedded-controller driver (`ec.rs`, found from the ECDT or `_CRS`) and `power.rs`, which runs `\_SB._INI`, the EC's
`_REG(3,1)` and `\_SB.PCI0._INI`, then polls in the `kacpid` thread every 200 ms for PM1 buttons, EC `_Qxx` queries
and EC GPE clearing (other GPE methods only with `acpi_power.gpe=1`). It exposes:

- `/sys/class/power_supply/{BAT0,AC}` and `/sys/class/backlight/intel_backlight` (the overlay is `servers/vfs/src/sysclass.rs`
  plus `drivers/src/power_sysfs.rs`; backlight drives the PCH BLC PWM in `i915/backlight.rs`). upower reads the supply
  from sysfs, which is what the COSMIC battery applet shows. A battery reporting `now==0 && full==0` (a failed EC
  read) is treated as absent.
- `/sys/class/leds/<vendor>::kbd_backlight` (lane kbdlight, 2026-11-26): a hardware driver registers get/set callbacks with `kbd_register`; `acpi_power.fake=1` serves a fake `hp::kbd_backlight` (max 2) for tests, and `brightness_hw_changed` reports a change the hardware made (the Fn key). UPower's `KbdBacklight` serves the first `kbd_backlight` LED and is not exported when there is none, as upowerd does, so the COSMIC applet hides the slider instead of showing NaN %. This unit has no keyboard-backlight driver yet; only the plumbing exists.
- a power-off at critical battery: init does it; when the level has held for 60 s and init has not, the kernel asks init
  once more and powers off itself 20 s later. 50 s after that request the power is cut whatever the shutdown is doing.
  **The cut does not look at whether the sync still makes progress**, so a very slow disk with much to write can lose the
  last writes, as in a power failure (f2fs recovers to its last checkpoint and fsyncs). That is on purpose: the battery
  would do the same a little later. The critical-temperature power-off uses the same path (`hw_protection_poweroff`, first
  step `thermal.emergency_ms`, 20 s)
- an "ACPI Power Buttons" evdev switch device (lid as `SW_LID`, power button), and PS/2 E0 20/2E/30 as mute and volume
  keys. The HP brightness keys arrive as PS/2 set-1 `E0 12`/`E0 17` and map to `KEY_BRIGHTNESSDOWN`/`UP` (lane `bkeys`);
  other unmapped scancodes log `kbd: unmapped sc e0 xx dn|up` (rate-limited). `brightness` is writable by root and, since
  lane `bkperm`, by group `video` (gid 44) for that one attribute only, so login1's `SetBrightness` works for the session user.

Why it is shaped this way: Linux's `acpi_battery`/`ec` stack is huge; the laptop's `_BST`, `_BIX` and `_PSR` are plain AML over
EC fields, so a small interpreter plus a serialised EC driver covers it. The EC hardening (`lapdsdt`) came from hardware:
one lock around every transaction, stale OBF drained before each command, 50 ms waits, and a 1 s back-off after four
consecutive timeouts instead of permanently disabling the EC. The first sample after boot (AC 0, 0 A) is an EC settling
transient and reads correctly from about 40 s. Knobs: `acpi_power=0` (all off), `acpi_power.fake=1` (fake QEMU data),
`acpi_power.trace=1` (every EC read/write/query), `acpi_power.ecdump=1` (256-byte EC dump at init). The AML interpreter
is host-tested with `drivers/acpi-aml-tests`.

### Warm reboot

The default x86_64 reboot used to end in a cold `0xCF9 = 0x0E` power cycle, which on the laptop sometimes turned into
S5 (power off). Lane `lapreboot` made the chain Linux's: ACPI `RESET_REG`, 8042, ACPI, 8042, `CF9 = 0x06`, then
`CF9 = 0x0E`, then a triple fault, after first clearing `PM1_EN`/`GPE0_EN` and write-1-clearing `PM1_STS`/`GPE0_STS`
(`SCI_EN` untouched). `reboot.method=auto|acpi|kbd|cf9|cf9full|triple` selects one step (`reboot.type=cold` is an alias for
`cf9full`). The chain is logged as `[REBOOT] chain: ...` before the final klog flush and the next boot prints
`[PMC] reset cause`; the decode offsets there are unverified and the raw register values are printed beside it. The
original power-off was intermittent and not reproduced; 15 of 15 reboot cycles on the laptop returned.

### Suspend

Suspend is layered, from safe to risky, and everything past the first layer is behind `pm.s3=1`:

1. **Freeze-only device cycle** (`kernel/src/pm.rs`, lane `lapsusp`): hooks in suspend order i8042, i915 plane 1A, e1000e,
   the block layer (new requests wait, bounded 10 s, in-flight drained, write caches flushed), xHCI, then a generic
   "pci" hook (`drivers/src/pci_pm.rs`, lane `s3pci`) that saves and restores config space (BARs, MSI, MSI-X table,
   PCIe capabilities, LTR/L1SS) in Linux's order. Resume runs in reverse and a failed suspend resumes whatever already ran.
   Triggered by a root-only private `reboot(2)` command or `echo freeze > /sys/power/state` with `pm_test=devices`;
   `suspendtest` (`--sysfs`, `--pci`, `--pci-deep`, `--xhci-halt`) exercises it. This is Linux's `pm_test=devices` level.
2. **Sysfs surface** (`s3sysfs`): `/sys/power/{state,mem_sleep,pm_test,wakeup_count}` and `/sys/class/rtc/rtc0/{wakealarm,since_epoch}`;
   `mem` is `EINVAL` without `pm.s3=1`, and with it needs an armed RTC alarm of at most 300 s unless `pm.s3_require_rtc=0`.
   `pm.test=<level>` sets the test level.
3. **AML sleep methods** (`s3aml`, `s3aml2`): `_TTS`, `_PTS`, `\_Sx_`, `_SST` and `_WAK` evaluation with per-operation-region
   counters in `[S3] aml:` log lines; field access takes the FACS global lock with ownership tracking and a ~10 ms timeout, and
   one irq-safe lock covers CMOS accesses. `pm.s3_dryrun=1` runs `_TTS/_PTS/_SST` eight seconds after boot without ever
   setting `SLP_EN`; `=2` also runs `_WAK`. Finding: running `_WAK(3)` without a real sleep writes `0xEA91` to `SMI_CMD` (`0xB2`)
   and resets the laptop; `pm.aml_smi_drop=<value>` drops that write and `_WAK(3)` then completes (66 ms), so `_WAK` runs only after
   an actual wake. `pm.amltrace=1` logs a marker before every `0xB2` write.
4. **The real S3 path** (`s3core`, `arch/x86_64/src/s3.rs`, `kernel/src/pm_s3.rs`): a real-mode wake stub at physical `0x7400`
   climbing through protected mode to long mode on a temporary page table, a `setjmp`-style `pm_s3_lowlevel`, CPU/IOAPIC/TSC
   save and restore, the ACPICA legacy `SLP_EN` sequence, and a canary check after wake. It refuses unless `pm.s3=1`, `\_S3_` is
   valid, the FACS signature is right, exactly one CPU is online (`nosmp`) and the caller is the BSP. `pm_test=core` stops after a
   CPU-only restore in place. Knobs: `pm.s3_beep=1` (PC speaker), `pm.s3_reset_after=<s>` (watchdog-style reset helper).
5. **xHCI across S3** (`s3xhci`, `drivers/usb/src/xhci/pm.rs`): ports to U3, `R/S=0`, register save and `CSS`; on resume try a
   state restore, else `HCRST` with a re-init of the same controller object, then USB persist done in place under the old slot ids
   (port reset, Address Device, serial-string compare, Configure Endpoint), so the root stick's block device and mount survive.
   `usb_storage::pm_resume_check()` re-reads the capacity and marks the disk gone, with no writes, on a mismatch.
   `pm.s3_xhci=auto|restore|reinit`.

State: S3 works end to end in QEMU x86_64 (`echo +6 > wakealarm; echo mem > state`, resumed with `PM1_STS` RTC and WAK set).
`suspendtest --s3` checks clocks, timers, steal time and disks across two such sleeps of one boot; `runtests.py x86_64 <tag> --suite s3guesthost` boots a
guest for it. The wake resets the virtio devices. Each driver saves its device's setup before the sleep and programs it again after
(`lib/src/virtio_state.rs`, hooks `virtio-*`); a freeze without a sleep leaves a running device alone. The GPU driver also makes the
resources with guest memory again, so the console and a software-rendered desktop come back; 3D contexts are lost to their programs
(`ECANCELED`). The NVMe driver shuts its controllers down
(`CC.SHN`) before the sleep and resets them after it (`runtests.py x86_64 <tag> --suite s3guestnvme`); not tried on a real drive.
On the laptop the first attempt did not come back and needed the power button; the AP-park step (to drop `nosmp`) and a
supervised retry with the xHCI layer in place have not been done. Treat laptop S3 as unresolved; the freeze cycle is the
part proven on hardware paths.

### Graphics outputs

See [graphics/drm-kms.md](../graphics/drm-kms.md#the-i915-backend) for the DRM side. In short: the eDP panel is the only lit output by default (its EDID is read over AUX and its preferred timing is the mode).
HDMI and the two DP++ ports (DDI-B and DDI-C, both routed to USB-C/dock) are opt-in: `i915.extout=1` reports them as connectors with EDID, and `i915.extout=1 i915.extpipe=1` lights them on real second
and third pipes. External **HDMI works** on the laptop (3840x2160@30 beside the eDP panel); DP is written but unverified. Scanout may be linear, X-tiled or Y-tiled (render-compressed `Y_TILED_CCS` is
`i915.ccs=1`, opt-in). All of it, with the knobs, is on [laptop.md](laptop.md#display). A connector that probed a valid EDID (checksum and header checked) carries it in `KmsConnInfo`, so the extra connectors serve it through sysfs `edid` and the `EDID` blob property, as the virtio-gpu connector does (lane i915edid).

**KMS features beyond the basics (lane i915feat, extended by vblcore, i915infence and i915nbfence).** Cursor planes take 64, 128 and 256 pixel ARGB images (`CAP_CURSOR_W/H` 256, `/proc/i915` `cursor_size`), with watermarks computed for the wide cursor. Async page flips (`PLANE_CTL` bit 9, the atomic and legacy flip flags) are accepted when the framebuffer matches the plane's pitch and size and refused with `EINVAL` together with `ALLOW_MODESET`. `WAIT_VBLANK` is interrupt-driven on a refcounted vblank core (`DRM_VBLANK_EVENT` is delivered; `SIGNAL` stays `EINVAL`, as in Linux), `CRTC_GET_SEQUENCE` and `CRTC_QUEUE_SEQUENCE` read and arm the pipe frame counter, and `IN_FENCE_FD` is waited by the flip worker: a `NONBLOCK` commit returns at once and the next one is `EBUSY` while the fence is pending. Verified on the laptop (the `kms_*` cases pass, no FIFO underruns).

**CPU vector state and graphics speed (lane lapfps).** Until 2026-11-14 CPUID's OSXSAVE bit was never set, so all userland ran SSE-only. The kernel now sets `CR4.OSXSAVE` and `XCR0 = 7` (x87, SSE, AVX), saves the upper YMM halves on every context switch and in signal frames, and `sigtest` guards both. On the UHD 620 Firefox is proven on the iris driver: a canvas animation runs at 60 FPS and WebGL2 at 60 FPS at 720p; a 1080p heavy shader reaches 35 FPS with the render engine 100% busy, so GPU-bound work has no software bottleneck. Canvas-2D (CPU Skia) is slow (about 5 FPS on a gradient-heavy page) and AVX did not change it; it matches Linux arm64 running the same Alpine Firefox, so it is not an OS gap.

### USB-C and Thunderbolt

The USB-C ports sit behind the Alpine Ridge xHCI (`3a:00.0`). Lane `lapusbc` prints a root-hub line per controller
(`[XHCI] bus N root hub: USB3 ports a-b, USB2 ports c-d ...`), lists one synthetic root hub per controller in `lsusb`
(`1d6b:0003`/`0002`), and adds a `controller gone` guard to the hot-plug scan: a controller whose `USBSTS` reads all-ones
(a Thunderbolt controller powered down) detaches its root-port devices once and pauses the scan, instead of looping on
garbage. `usb.tbxhci=0` disables the guard. Separately, a failed xHCI endpoint recovery now disables only that device's slot
(`quarantine_slot()`, lane `xhcisafe`); the controller is halted only if Disable Slot itself fails.

### Touchpad: I2C-HID Precision Touchpad

The pad (Synaptics `SYNA3071`, `06CB:82F1`, `CPD0`, `PNP0C50`, I2C address `0x2c`) is a PS/2 device that firmware may also
latch into I2C-HID mode, and a pad latched that way answers PS/2 identification but sends no motion. The pieces:

- `drivers/src/dw_i2c.rs`: polled DesignWare I2C master behind the LPSS controllers (`8086:9d60..9d63`), write-then-read with
  repeated start and `TX_ABRT_SOURCE` as the error. `i2c_acpi.rs` enumerates the devices below them (`_INI`, `_STA`, `_HID`,
  `_CID`, `_CRS`, the HID-I2C `_DSM` register). `i2c=0` disables; `i2c.debug=1` traces.
- `drivers/src/hid_desc.rs` parses report descriptors; `hid_ptp.rs` decodes Windows Precision Touchpad reports (tip, confidence,
  contact id, X/Y, count, button), assembles hybrid frames and emits evdev **protocol B** multitouch events (palm = confidence 0
  is dropped). Both are host-tested in `drivers/hid-desc-tests`.
- `i2c_hid.rs`: SET_POWER ON, RESET, Input Mode feature, then polling at 8 ms while fingers are down and 100 ms when idle
  (`i2chidpoll`). Any setup failure, 20 consecutive transfer errors for more than 2 s, or 64 reports that are neither PTP nor
  mouse unregister the node and re-run PS/2 `psmouse` setup (`touchpad: i2c failed (...), back to ps2`). While the I2C pad is
  active the PS/2 side drops the pad's own packets but still passes the trackstick.
- **Defaults** (`lapptp5`): with no `touchpad=` the driver does a passive ACPI pre-scan (no `_PS0`, no pad reads); if a live
  `SYNA*`/`PNP0C50` slave with a HID descriptor register exists it logs `touchpad: CPD0 SYNA3071 present -> i2c (default)`.
  `touchpad=ps2` (or `ps2!`) forces PS/2, `touchpad=i2c` forces I2C. Debug: `touchpad.debug=1`, `touchpad.fail=1` (forced
  fallback), `touchpad.verify=0`. `i2c_hid=probe` only reads descriptors; `i2c_hid.listen=1` or `probe+reset` is the old
  120 s input listen. That listen was once the default and it latched the pad into I2C mode and killed PS/2 motion
  (`lapptpfix`), which is why the default now touches nothing until it decides.

The evdev side (`lapmt`): `DEVKIND_TOUCHPAD` (BUS_I2C, `ABS_MT_SLOT` 0..4, tracking ids, `BTN_TOOL_*TAP`, `INPUT_PROP_POINTER|BUTTONPAD`),
`EVIOCGMTSLOTS`, `UI_SET_PROPBIT`/`EVIOCGPROP`, and uinput touchpads. Bug found there: `EVIOCGABS` was dispatched only for axes
below `0x60`, so every `ABS_MT_*` axis returned `ENOTTY`; the range is now `0x40..0x80`. See [input.md](../input.md#touchpads-and-multitouch).

### Webcam

The camera is a UVC device on the xHCI. `drivers/usb/src/xhci/isoch.rs` gained framed isochronous IN pipes (up to 240 TDs, each
payload keeps its UVC header); `drivers/usb/src/uvc.rs` parses the VC/VS descriptors (MJPEG, YUY2, NV12, frame sizes, isoch
alternate settings), runs `VS_PROBE`/`VS_COMMIT`, picks the smallest alternate setting whose bandwidth holds the payload, and
reassembles frames (FID toggle, EOF, ERR). `kernel/src/v4l2.rs` exposes it as `/dev/video0` (`crw-rw---- root video 81,0`) with
QUERYCAP, formats, REQBUFS/QBUF/DQBUF, `STREAMON`, `S_PARM`, and the exposure controls; buffers are mmap'd (`lapcam2`: the
device-mmap RAM policy requires pinned frames, so `v4l2::mmap_frames` takes a reference per frame). Knobs: `uvc.selftest=<N>`
(stream N frames at enumeration and log size and FNV-1a), `uvc.fake=1` (a 640x480 fake camera with an embedded JPEG, ~33 fps, for
QEMU), `uvc.ae_mode=<bitmap value>` (explicit auto-exposure mode; default picks one), `uvc.ae_prio=0|1|dev` (auto-exposure priority; default 0 keeps the frame rate constant) and
`uvc.exposure=auto|manual:<100us>`. `userland/camtest` (`camtest 30`, `yuyv`, `--mmap`, `--fps`, `--ae-prio N`, `--exposure N`) captures
frames and writes `/tmp/cam.jpg`. Measured on the laptop: about 10 fps (100 ms frame spacing) before the exposure controls were set, 30.4 fps (90/90
frames) with `uvc.ae_prio=0` applied at stream start, YUYV 640x480 correct. The driver is also a loadable module (`kmodL7`, [kernel/modules.md](../kernel/modules.md)).

### Audio

Microphone capture, jack sense and the display codec are in [audio.md](../audio.md#capture-jack-sense-and-the-display-codec).

### Open items on the laptop

- External displays: HDMI lights and runs the desktop (`i915.extout=1 i915.extpipe=1`, still opt-in); DP and USB-C DP-in are unverified on the hardware ([laptop.md](laptop.md#external-outputs-and-multi-monitor)).
- S3: see above. Thunderbolt is only inventoried (read-only), not driven.
- This unit has no ambient-light sensor and no ST accelerometer; the Synaptics/Validity fingerprint reader (`138a:00ab`) has no kernel driver, as on Linux: `libfprint-validity` drives it through usbfs, for Alpine's `fprintd`. Not tried on this machine yet. Setup, as root: `apk add libfprint-validity-setup`, `fprint-validity-setup` (asks, then fetches the reader's data, which we do not ship), `fprint-login enable`; then each user, in the active local session: `env -u DBUS_SYSTEM_BUS_ADDRESS fprintd-enroll` (the desktop points that variable at its session bus, where fprintd is not). The password always keeps working. The inventory note has the full gap table.
- Brightness keys and the touchpad finger test need a person at the keyboard; automated checks only prove the plumbing.

## AMD Zen 4 desktop (December 2026)

A Ryzen 7000 desktop (Raphael iGPU) is a bring-up target. The kernel handles what it needed: multiple IOAPICs from the MADT, AMD-Vi detection (`amdvi.off=1` skips it), `sysret` and GS handling on AMD, x2APIC with 32 CPUs, and the FCH watchdog (`wdt.fch=SECS`, or on for a `trial.deadline=MIN` trial). The 32-CPU `-cpu host` KVM boot test (`zen4boot`) exercises the topology, NVMe, xHCI and HDA probes. The iGPU has no native driver; see [drivers.md](drivers.md#amd-gpu-userspace-december-2026) for the fake UAPI backend and [../kernel/kvm.md](../kernel/kvm.md) for running KVM guests on SVM.

## Limitations and open work

- USB hubs and hot-plug exist now (lanes `usbhot2`, `usbstick`, `usbunplug`), but have been exercised mainly
  with the laptop's stick and a few HID devices; a hub behind a hub is untested on hardware.
- Implemented but not confirmed on any machine: 64-byte xHCI contexts, AC64=0 controllers (only
  simulated in QEMU by forcing DMA below 4 GiB), Stop Endpoint after a real NAK timeout, command-ring
  abort. The AMD, ASMedia and VIA xHCI quirks are not ported. The BIOS handoff, scratchpad buffers
  and a firmware-initialised controller — none of which QEMU models — are proven by the PC boot.
- **Firmware DMA window**: lane `usbladder` added an early xHCI quiesce so a controller left running by
  firmware stops before the kernel reclaims memory; a soft-lockup detector and a 5 s ladder for atomic
  callers bound any remaining stall.
- `usb_storage::init()` blocks the kernel init task for up to ~10 s per not-ready LUN. Unplug and re-plug
  of a mass-storage device is handled (background LUN readiness, `usbunplugtest` guard); the block
  registry still keeps the `sdX` entry of a pulled disk.
- UAS-only devices are skipped (BOT only). Report-protocol HID (tablets, media keys, game pads) is
  unsupported; the mouse has no acceleration.
- DMA sync is barrier-only, correct on x86 and QEMU virt but not on non-coherent ARM boards.
- **r8169 RX stalls: fix needs PC confirmation.** Boot 16's two watchdog resets match a dead MSI (an enabled status bit left latched); lane r8169irq made the interrupt protocol Linux's (above). Confirm with `grep -E 'r8169\] (stats|RX )'` on the next PC log: no `RX stall`/`RX backlog` lines under load. An `RX backlog` line instead points at a starved net daemon, not the NIC.
- The PipeWire sink is named "Virtio Sound Output" whatever the audio backend.
- No Wi-Fi driver on the desktop PC; r8169 has no offloads and no 2.5G parts; HDA has no hardware volume (jack sense exists on the laptop codec, [audio.md](../audio.md#capture-jack-sense-and-the-display-codec)).
- The stick is the bottleneck: writes of 0.5 to 1.3 s per command remain, and the fixes above hide them rather than remove them. Since lane f2fsync fsync uses roll-forward records and checkpoints are journaled ([filesystems.md](../servers/filesystems.md#performance-on-slow-media)), so lazy fsync is off by default.

## Code and tests

- USB: [drivers/usb/src/xhci/mod.rs](../../drivers/usb/src/xhci/mod.rs),
  [xhci/intr.rs](../../drivers/usb/src/xhci/intr.rs),
  [msc/scsi.rs](../../drivers/usb/src/msc/scsi.rs), [msc/bot.rs](../../drivers/usb/src/msc/bot.rs),
  [hid/mod.rs](../../drivers/usb/src/hid/mod.rs), [dma.rs](../../drivers/usb/src/dma.rs),
  [drivers/src/usb_hcd.rs](../../drivers/src/usb_hcd.rs),
  [usb_storage.rs](../../drivers/src/usb_storage.rs), [usb_hid.rs](../../drivers/src/usb_hid.rs)
- Block and root: [drivers/src/blkdev.rs](../../drivers/src/blkdev.rs),
  [partscan.rs](../../drivers/src/partscan.rs), [kernel/src/klog.rs](../../kernel/src/klog.rs)
- Input hardening: [arch/x86_64/src/keyboard.rs](../../arch/x86_64/src/keyboard.rs),
  [boot/src/acpi.rs](../../boot/src/acpi.rs)
- NVIDIA: [drivers/src/nvidia_probe.rs](../../drivers/src/nvidia_probe.rs),
  [drivers/nvidia/src/device.rs](../../drivers/nvidia/src/device.rs),
  [ports/openrm/build.sh](../../ports/openrm/build.sh),
  [drivers/src/firmware.rs](../../drivers/src/firmware.rs)
- r8169, HDA and the UAPI: [drivers/src/r8169.rs](../../drivers/src/r8169.rs), [netdev.rs](../../drivers/src/netdev.rs), [hda.rs](../../drivers/src/hda.rs), [drivers/nvidia/src/uapi.rs](../../drivers/nvidia/src/uapi.rs), [uapi_kms.rs](../../drivers/nvidia/src/uapi_kms.rs), [client.rs](../../drivers/nvidia/src/client.rs), [selftest.rs](../../drivers/nvidia/src/selftest.rs), [kernel/src/hungtask.rs](../../kernel/src/hungtask.rs)
- Scripts: [scripts/write-usb.sh](../../scripts/write-usb.sh), [scripts/sparse-write.py](../../scripts/sparse-write.py),
  [scripts/read-usb-log.sh](../../scripts/read-usb-log.sh),
  [scripts/nvidia-test-stick.sh](../../scripts/nvidia-test-stick.sh)
- Host tests: `cargo test --manifest-path drivers/usb/msc-tests/Cargo.toml --target <host-triple>`
  (24 BOT/SCSI cases against a fault-injecting mock device) and `drivers/partscan-tests` (14 MBR/GPT
  cases, including corrupt primary GPTs and 4Kn disks). The host triple must be given because the
  repository's cargo config forces the kernel target.
- QEMU: `run-qemu.sh <arch> --usb-stick[=gpt]` and `--usb-input`; the `regress` suite passes on a USB
  root. Investigation records: [lane-xhci](../../artifacts/notes/lane-xhci-2026-10-05.md),
  [lane-usbinteg](../../artifacts/notes/lane-usbinteg-2026-10-05.md),
  [lane-usbhid](../../artifacts/notes/lane-usbhid-2026-10-07.md),
  [lane-openrm](../../artifacts/notes/lane-openrm-2026-10-07.md),
  [lane-nvshim](../../artifacts/notes/lane-nvshim-2026-10-07.md),
  [lane-nvclient](../../artifacts/notes/lane-nvclient-2026-10-08.md),
  [lane-nvuapi](../../artifacts/notes/lane-nvuapi-2026-10-08.md),
  [lane-nvwd](../../artifacts/notes/lane-nvwd-2026-10-08.md),
  [lane-nvkms](../../artifacts/notes/lane-nvkms-2026-10-08.md),
  [lane-nvzink](../../artifacts/notes/lane-nvzink-2026-10-08.md),
  [lane-nvstall](../../artifacts/notes/lane-nvstall-2026-10-09.md),
  [lane-nvwait](../../artifacts/notes/lane-nvwait-2026-10-09.md),
  [lane-r8169](../../artifacts/notes/lane-r8169-2026-10-09.md),
  [lane-hda](../../artifacts/notes/lane-hda-2026-10-09.md),
  [lane-netperf](../../artifacts/notes/lane-netperf-2026-10-09.md),
  [lane-fsio](../../artifacts/notes/lane-fsio-2026-10-09.md),
  [lane-loginhang](../../artifacts/notes/lane-loginhang-2026-10-10.md).

## See also

- [README.md](README.md) — targets and hosts
- [drivers.md](drivers.md) — the drivers crate and its rules
- [servers/filesystems.md](../servers/filesystems.md) — block device ABI, partitions in `/dev` and `/sys`
- [input.md](../input.md) — evdev and how keys reach the console and COSMIC
- [graphics/README.md](../graphics/README.md) — why no desktop starts without a GPU renderer

### RTL8125B (10ec:8125, MAC version 63; lane r8125, 2026-12-06)

Ported from Linux `drivers/net/ethernet/realtek/r8169_main.c` (`rtl_chip_infos[]` 0x7cf/0x641, `rtl_hw_init_8125`, `rtl_hw_start_8125`, `rtl_hw_start_8125b` + `rtl_hw_start_8125_common`, `rtl_init_rxcfg`, `rtl_wait_txrx_fifo_empty`, `rtl_get_events`/`rtl_ack_events`/`rtl_irq_enable` with `IntrMask_8125`/`IntrStatus_8125` (32-bit, 0x38/0x3c), `rtl8169_doorbell` with `TxPoll_8125` (0x90), `rtl_set_eee_txidle_timer`, `rtl_read_mac_address` MAC0_BKP), `r8169_phy_config.c` (`rtl8125b_hw_phy_config`, `rtl8125_phy_param`, `rtl8125_config_eee_phy`) and `drivers/net/phy/realtek/realtek_main.c` (`rtl822x_config_aneg`/`get_features` for the 2.5GBASE-T advertisement, `rtlgen_decode_physr` for the resolved speed). The tables live in `drivers/src/r8169_hw.rs` (host-tested in `drivers/r8169-tests`); the register sequences in `drivers/src/r8169.rs`. Link and speed come from the PHY (BMSR link bit and RTL_PHYSR), not the MAC's PHYstatus register. The PHY patch `rtl_nic/rtl8125b-2.fw` is staged from Alpine's `linux-firmware-rtl_nic` (`ports/alpine/firmware.list`; no blob is committed, the Realtek licence travels with the package) and runs through the same interpreter as the 8168 patches. ASPM/LTR (`rtl_enable_ltr`), RSS, multi-vector MSI-X, WoL and checksum/TSO offload are not ported. Short UDP datagrams to the PTP ports 319/320 are padded as in `rtl8125_quirk_udp_padto`. `modules/r8169` carries the 10ec:8125 alias too. QEMU has no RTL8125 model, so it is only provable on the desktop.

Trial steps (desktop, cable in the 8125 port, `r8169.debug=1` for the first boot):

1. `dmesg | grep '\[r8169\]'` shows, in order: `found 10ec:8125 ... (rev 05`, `chip RTL8125B XID 641 MAC version 63`, a MAC address `from IDR` (or `MAC0_BKP`), `interrupt: MSI`, `firmware: ... rtl8125b-2.fw loaded`, `PHY configured`, `autonegotiation started (10/100/1000/2500)`, `eth0: link up 2500 Mbps full-duplex` (1000 on a gigabit port). An unknown revision or another XID: note `TxConfig` and stop.
2. Pull and plug the cable: `link down`, then `link up`, and a new DHCP lease. Renegotiate on the switch side (2.5G to 1G): the speed in `/proc/net/nic` follows.
3. 100 pings to the gateway without loss, also with `-s 1400`; ssh in and out; `nettest`.
4. `iperf3` 30 s in each direction: no `RX stall`, `RX backlog`, `TX timeout` or `timeout waiting for` lines; `rx_missed` in `/proc/net/nic` stays near 0.
5. 10 minutes idle, then ping again. Then kexec or reboot, and the NIC comes up again (a chip reset with DMA still running shows up here).
6. With `CONFIG_R8169=m`: the module loads by its alias, and `rmmod r8169; modprobe r8169` brings the link back.

If something is off: `r8169.fw=0`, `r8169.speed=100`, `r8169.msi=0`, `r8169.eee=1`, one at a time.
