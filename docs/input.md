# Input

Every keyboard and pointer source in LeandrOS — virtio-input, USB HID, the x86 PS/2 controller and even serial-console bytes — funnels into one evdev server that exposes the Linux `input_event` interface on `/dev/input/event*`. Real libinput, libevdev and libxkbcommon run unmodified on top of it, with small shims standing in for the seatd and udevd daemons LeandrOS does not have. Delivery is lossless and per-open, and the one recorded "input loss under load" turned out to be the measuring apparatus.

## Overview

```
 virtio-keyboard ─┐                                   ┌─► /dev/input/event0  (keyboard, 13:64)
 virtio-tablet ───┤  virtio-input driver (polled)     │
 USB HID kbd/mouse┤  xHCI interrupt pipes (polled)    ├─► /dev/input/event1  (absolute pointer, 13:65)
 PS/2 keyboard ───┤  i8042 IRQ 1 (x86_64)  ──► evdev_server::push_event ──┤
 serial UART ─────┘  console tap (synthetic EV_KEY)   └─► in-kernel console line discipline
                                                          (VT chords, escape hatch, grabs)
 libinput + libevdev + mtdev ── libudev shim (device model) ── libseat shim (seat0, VT-aware) ── leandros-seat (seat=1)
 libxkbcommon + xkeyboard-config (/usr/share/X11/xkb, rules "evdev")
 cosmic-comp (smithay) ─► Wayland clients
```

| Piece | Code |
|---|---|
| evdev server | [`servers/evdev/src/lib.rs`](../servers/evdev/src/lib.rs) |
| virtio-input driver (keyboard and tablet) | [`drivers/src/virtio_keyboard.rs`](../drivers/src/virtio_keyboard.rs) |
| USB HID boot keyboard/mouse | [`drivers/usb/src/hid/mod.rs`](../drivers/usb/src/hid/mod.rs), glue in [`drivers/src/usb_hid.rs`](../drivers/src/usb_hid.rs) |
| PS/2 keyboard (x86_64) | [`arch/x86_64/src/keyboard.rs`](../arch/x86_64/src/keyboard.rs) |
| libseat / libudev shims, build recipes | [`ports/input-stack/`](../ports/input-stack) |
| the process that opens the devices for a login's compositor | [`leandros-seat`](../ports/sysbus/src/bin/leandros-seat.rs), see [tty-and-vt.md](servers/tty-and-vt.md) |

## The evdev server

### Devices and events

The server implements the `struct input_event { timeval, type, code, value }` layout from `linux/input.h` (24 bytes on both 64-bit architectures) and supports `EV_SYN`, `EV_KEY`, `EV_REL`, `EV_ABS` and `EV_LED`. Two nodes always exist; USB devices, touchpads, buttons and uinput devices add more, up to 16. They are VFS character devices with real `st_rdev` numbers:

- **`event0` — keyboard.** Full Linux scan-code mapping (`KEY_*`), so existing input libraries work without modification. Key down and up are delivered as separate events with no synthetic repeat; repeat is the application's job, and the tty layer repeats keys for the text consoles (250 ms delay, 33 ms period, `KDKBDREP` changes both). USB typematic is the exception (below). Advertises `EV_LED` (Num/Caps/Scroll).
- **`event1` — absolute pointer.** QEMU's virtio-tablet, reporting `ABS_X`/`ABS_Y`, buttons, and `INPUT_PROP_POINTER` without `INPUT_PROP_DIRECT`, so libinput classifies it as a pointer rather than a touchscreen.

**virtio-keyboard** (`event0`) and **virtio-tablet** (`event1`) are attached by default on both architectures. Every virtio-input function on the bus is bound and routed to evdev, rather than only the first.

The ioctl surface is what libinput queries during device probe: `EVIOCGVERSION` (written through its pointer, as Linux does — it was once returned as the ioctl's value), `EVIOCGID`, `EVIOCGNAME`, `EVIOCGPHYS`/`UNIQ` (empty), `EVIOCGPROP`, `EVIOCGBIT` for every event type, `EVIOCGABS`, `EVIOCGKEY`/`LED`/`SW`, `EVIOCSCLOCKID`, `EVIOCGRAB` and `EVIOCREVOKE`, plus `FIONREAD`. Reads go through the standard `read` path and readiness through `poll`/`epoll`.

### Capabilities mirror the device

Capabilities are read from the device rather than hardcoded. The virtio-input driver reads the device's own `EV_BITS` bitmaps for `EV_REL` and `EV_KEY` from config space at probe and passes them to `set_device_caps()`; evdev mirrors the wheel axes (`REL_WHEEL`, `REL_HWHEEL` and their hi-res variants, never `REL_X/Y`) and the side/extra buttons.

That is how **mouse-wheel scrolling** was fixed (`249c185`). Wheel events always reached `event1`, but `EVIOCGBIT` advertised no `EV_REL`, and libevdev inside libinput drops every event whose type/code the node did not advertise — so libinput never built an axis event and nothing scrolled. Hardcoding the bits was rejected because libinput ≥ 1.19 switches to hi-res-only handling when `REL_WHEEL_HI_RES` is advertised; claiming it on a device that never sends it would break scrolling again. QEMU 11.1's tablet reports `REL_WHEEL` only, and libinput synthesises v120 from it (verified: 15 detents move cosmic-term 90 lines, its 6 lines per detent; Firefox scrolls both ways).

### Per-open queues

Linux gives every `open()` of an event node its own queue and broadcasts each event to all of them. LeandrOS once had a single ring per *device*, so two readers robbed each other: a census measured 128 keystrokes pushed, 112 taken by the in-kernel console drain and 16 delivered to the userspace client. That is cosmetic while one consumer matters and fatal once two do — which is exactly a greeter handing over to a session compositor. Now:

- Each open file description has a queue 256 events deep — enough for a whole fast drag (a tablet emits X, Y and SYN per motion frame) even for a reader waking at 60 Hz. Queues come from a pool of 80 shared across nodes. A user (by login uid) gets at most 16 and all users together 32; on top of that the compositor of a graphical session (the first process of the login to open a keyboard, mouse or touchpad) has 16 of its own, one for each node, so other programs cannot keep it from opening its devices again after a switch. That leaves 16 for the console and privileged processes. A full share answers `open` with `EMFILE`; a revoked open gives its place back at once.
- **Overflow is Linux's**: the whole queue is discarded and `SYN_DROPPED` queued, meaning "your state is stale, resync" — never half a motion frame.
- **Who may open a node** is stricter than Linux's file modes. On top of `root:input 0660`, a keyboard, mouse or touchpad opens only for a privileged process (`CAP_SYS_ADMIN`) or for a process of the login session whose VT is on screen; everyone else gets `EACCES`, whatever the mode or the group says. Linux leaves that to logind, which keeps users out of group `input` and hands out descriptors. With `seat=1` on the kernel command line a login's `leandros-seat` hands them out here, too: from the moment it has opened one, no other unprivileged process of that session opens a keyboard, mouse or touchpad, and what one had open is revoked. The login session is Linux's audit session id, `/proc/<pid>/sessionid`: login, sshd and greetd's session worker start one by writing `/proc/self/loginuid`, every process started from there inherits it, and changing it takes `CAP_AUDIT_CONTROL`. So an ssh login or a service gets no input devices, and tools like `evtest` need root there. A gamepad (joystick or gamepad buttons, no letter keys, no mouse button) opens for the login session of any VT, shown or not. `/dev/input/hotplug` carries no events and stays open to all. A process that has no login id at all opens by the file mode alone until the first graphical session with a login id begins, with one `[EVDEV] no graphical session has a login id yet` line in the kernel log: the kernel may run on a root whose greetd is older, and then the desktop's compositor has none. What was opened that way outside of a graphical session is revoked at that moment. Logins with an id, as over ssh, are gated from the start. `pi-sync` and `dev-sync` replace login and sshd only together with greetd. `remote.py deploy-kernel` and `pi-deploy` refuse such a root.
- Each queue is tagged with the VT of the session that opened it (for a privileged process outside of a graphical session, the VT on screen at that time), and is skipped while another VT is on screen. A device opened while backgrounded therefore goes silent until its VT returns; registration logs the tag because the symptom is otherwise just "input stopped working".
- `EVIOCGRAB` gives exclusive delivery to the holder (`f3e133f`); verified with two readers and 30 injected moves: grabber 30, other 0. `EVIOCREVOKE` kills an open for good (`ENODEV` on read/ioctl/write, `POLLERR|POLLHUP`, grab released) as seatd expects; `leandros-seat` uses it on seat disable and when its client is gone.

### Timestamps

Events are stamped from `arch_monotonic_ns()` — the clock `clock_gettime(CLOCK_MONOTONIC)` reads, at full resolution — before interrupts are masked or any lock is taken (`05bb0fe`). They used to come from the 100 Hz tick, so every event drained in one tick carried the same time. The first fix attempt was reverted because it "broke input entirely", and the cause was recorded as libinput rejecting the timestamps. **That was wrong**: libinput's absolute-pointer path never uses the timestamp, and its sanity checks are compiled out of the shipped library. The real cause was the aarch64 kernel's FP/SIMD clobber: that attempt inlined 128-bit division into IRQ context on a kernel built with NEON while the trap frame saved no vector state (see [aarch64](kernel/arch-aarch64.md)).

### Wake-ups

`push_event` used to wake the global poll channel — every polling task in the system — once per event, so a Shift press and release meant four whole-system wake storms. Wakes are now coalesced per burst and flushed once from the tick (`WAKE_MODE_BURST`, `7b62397`), about 8.75× fewer. This was built to fix a desktop input stall and did not — the stall had another cause entirely ([zink-and-virgl.md](graphics/zink-and-virgl.md#the-refuted-065-fps)) — but it is a real reduction and stayed.

### Routing to the console and VTs

`push_event` is the one choke point every keyboard source passes through, so VT policy lives there and covers new sources without being listed:

- **Ctrl+Alt+Fn** switches VTs; the chord is consumed for every queue at once, so no client sees the F-key that moved the display out from under it. The switch itself runs later in task context.
- **Ctrl+Alt+Del** (also with the keypad's Del) works on a text console, as on Linux; a graphical session gets the keys itself. Once init runs, it gets a SIGINT and restarts the machine in order; before that, or with `1` in `/proc/sys/kernel/ctrl-alt-del` (also `reboot(2)` `CAD_ON`), the kernel syncs and restarts at once.
- **Ctrl+Alt+Esc** is the escape hatch back to VT 1 from a client that has both grabbed the keyboard and taken it out of `K_XLATE`. It sits upstream of the broadcast, which is the whole safety argument for enforcing `EVIOCGRAB` at all: this key is not routed, so it cannot be grabbed.
- A keystroke is copied to the kernel's line discipline only while the console owns the keyboard — not while a compositor holds the active VT in `KD_GRAPHICS` or the VT's owner reads raw scancodes. Otherwise a shell replays everything typed into a full-screen client once it exits (measured: ten injected keys came back as `aaaaaaaaaa` at the prompt).
- **Serial is exempt.** The serial line is the machine's primary console and is not a VT; the UART drain manufactures a synthetic `EV_KEY` with `value == 2` per byte on the keyboard node. Without the exemption the first compositor to take the display would cut off the only way to drive a headless boot.

Shift state tracking and printable-character mapping (including symbols) for the console are done in the tty layer; keys typed on text VTs are translated through the loaded console keymap (US by default, `loadkmap` changes it). See [TTY and VT](servers/tty-and-vt.md).

## Input sources

### virtio-input

One generic driver serves every virtio-input function. It is **polled from the 100 Hz timer tick** on CPU 0 with `try_lock` only — it runs in IRQ context, and blocking on a lock held by the interrupted task would wedge the CPU — which caps sampling at 100 Hz and adds up to 10 ms latency. Device-config bytes are read with plain `ldrb`/`strb` assembly accessors: once inlining changed, LLVM compiled a `read_volatile` as a write-back `ldrb w8, [x19, #2]!`, which traps with `ISV=0` and aborts QEMU under HVF (`Assertion isv failed`). Other drivers' `read_volatile` MMIO has the same latent exposure. The ring publication has the volatile accesses and barriers it once lacked — not a bug on x86_64's TSO, but nothing ordered those stores on aarch64.

### USB HID

Boot-protocol USB keyboards and mice work over xHCI interrupt pipes (`0fff571`), for real PCs and for `run-qemu.sh --usb-input` (which swaps virtio input for `usb-kbd`/`usb-mouse`):

- Each interrupt-IN pipe keeps eight one-packet transfers queued and is **harvested from the bootstrap CPU's tick**, next to the virtio-input poll. The controller lock is only `try_lock`ed, nothing in the tick path waits or allocates, and a halted endpoint is recovered by a small state machine spread across ticks (Reset Endpoint, Set TR Dequeue, `CLEAR_FEATURE(HALT)`), giving up after 16 recoveries.
- Keyboards: the 8-byte boot report is diffed against the previous one into Linux key edges using Linux's usbkbd usage table. **Typematic** re-sends the newest held key as another *press* after the console's `KDKBDREP` delay at its period (default 250/33 ms) — how PS/2 and QEMU's virtio keyboard deliver repeats; libinput ignores a press for a key already down, so COSMIC does not double-repeat. Value 2 is never used (it is the serial marker). LEDs follow the VT on screen, or the `EV_LED` events a compositor writes to `event0`.
- Mice feed `event1`. libinput rejects a node that is both absolute and relative, so relative motion is integrated into an absolute position (one count = one framebuffer pixel, clamped, no acceleration) and the buttons and wheel are OR-ed into `event1`'s capabilities (`add_device_caps`).
- Only boot-protocol interfaces are used; report-protocol-only devices (QEMU's `usb-tablet`, media keys, game pads) are logged as unsupported. Devices behind a hub are enumerated (lane `usbhot2`). USB HID is a loadable module (`kmodusbin2`, see [kernel/modules.md](kernel/modules.md)), and each device gets its own evdev node, removed with `ENODEV`/`POLLHUP` on unplug (`evdyn`), so the original two-node limit no longer applies to USB. See [PC hardware](hardware/pc.md).

### PS/2 keyboard (x86_64)

The i8042 driver decides a controller exists the way Linux does — the ACPI FADT `IAPC_BOOT_ARCH` 8042 bit, a status port that is not `0xFF`, a bounded flush, and a self-test with timeouts — and re-checks after the xHCI BIOS hand-off, because firmware often only *emulates* a PS/2 controller for USB keyboards until the OS takes the controller over. Before this, a real PC with no controller read floating ports as phantom keystrokes. The PS/2 devices carry Linux's names and ids on `BUS_I8042` (`AT Translated Set 2 keyboard`, `PS/2 Generic Mouse`, and a trackstick as `DualPoint Stick` with the `POINTING_STICK` property), so libudev tags the stick `ID_INPUT_POINTINGSTICK` as it does on Linux. The AUX port (PS/2 mouse, Synaptics touchpad, pass-through pointing stick) is driven by `arch/x86_64/src/psmouse.rs` + `drivers/src/psmouse.rs` and feeds `event1` through the shared `drivers/src/rel_pointer.rs` path, like USB mice; see `artifacts/notes/lane-pointer-2026-10-12.md`.

### Touchpads and multitouch

The EliteBook's pad is an I2C-HID Windows Precision Touchpad, driven by `drivers/src/i2c_hid.rs` and decoded in `hid_ptp.rs` (design and defaults in [hardware/pc.md](hardware/pc.md#touchpad-i2c-hid-precision-touchpad)). It registers as a separate evdev node (`DEVKIND_TOUCHPAD`, `BUS_I2C`, "CPD0 06CB:82F1 Touchpad"), which libinput treats as a touchpad because it has `BTN_TOOL_FINGER` and no `INPUT_PROP_DIRECT`.

- **Protocol B.** Each contact is a slot: `ABS_MT_SLOT` 0..4, `ABS_MT_TRACKING_ID` 0..65535, `ABS_MT_POSITION_X/Y` (0..1273 by 0..672), `ABS_MT_TOOL_TYPE`, plus `BTN_TOUCH`, `BTN_TOOL_FINGER` through `BTN_TOOL_QUINTTAP` and `BTN_LEFT`; `INPUT_PROP_POINTER|BUTTONPAD`. A frame with a contact whose confidence bit is clear (a palm) drops that contact.
- **State queries.** `servers/evdev` keeps a per-device slot table updated by every `ABS_MT_*` event so `EVIOCGMTSLOTS` answers `{code; values[n]}` for tracking id, X, Y and tool type (other codes `EINVAL`); `EVIOCGPROP` reports property bits, and uinput accepts `UI_SET_PROPBIT` and `UI_ABS_SETUP(ABS_MT_SLOT)`, so a uinput device can be a multitouch touchpad too (`uinputtest` creates a five-slot pad shaped like the real one). `EVIOCGABS` used to be dispatched only below `0x60`, which made every `ABS_MT_*` axis fail with `ENOTTY`; libevdev would have rejected any multitouch device before the fix.
- **Defaults and fallback.** The kernel prefers the I2C pad when ACPI lists it and falls back to the PS/2 Synaptics path on failure; the PS/2 trackstick stays a relative pointer either way. Knobs: `touchpad=ps2|ps2!|i2c|auto`, `touchpad.debug=1`.
- **Polling.** The pad's interrupt GPIO is not wired; the driver polls the I2C device every 8 ms while fingers are down and every 100 ms when idle (`i2chidpoll`), which keeps the idle wake count low.

Limits: libinput classification and gestures were verified by reading the capability probe and with `uinputtest`, not with a physical finger in a compositor; that test is still owed.

### uinput force feedback and input properties

`servers/evdev/src/uinput.rs` implements force feedback the way Linux's uinput does (lane uinputff, 2026-11-21). A creator sets `UI_SET_FFBIT` and `ff_effects_max` (required whenever `EV_FF` is set; the table holds 32 effect slots, so a larger request is clamped, where Linux allows 96). `EVIOCSFF`, `EVIOCRMFF` and `EVIOCGEFFECTS` from a client are forwarded to the owner as `UI_BEGIN_FF_UPLOAD`/`UI_END_FF_UPLOAD` and `UI_BEGIN_FF_ERASE`/`UI_END_FF_ERASE` requests, and an `EV_FF` play event written by the client arrives in the owner's `read`. `uinputtest` has 27 force-feedback checks. Separately (lane inprops), the sysfs `device/properties` and `device/capabilities/ff` files share the evdev bitmaps with `EVIOCGPROP` and `EVIOCGBIT(EV_FF)`, so what libinput and udev read from sysfs always agrees with what the ioctls say; virtio-input now reports its property bits.

A creator can also give its device LEDs (`UI_SET_EVBIT(EV_LED)`, `UI_SET_LEDBIT`): a change that a client writes to the node arrives in the owner's `read`, a repeat of the same state does not, and `EVIOCGLED` answers the state. `bthid` lights the LEDs of Bluetooth keyboards this way.

### Laptop keys and lid

The laptop's PS/2 keyboard sends the brightness keys as set-1 `E0 12` and `E0 17`, mapped to `KEY_BRIGHTNESSDOWN`/`KEY_BRIGHTNESSUP`; `E0 20/2E/30` are mute and volume. Lid and power button come from an "ACPI Power Buttons" switch device (`SW_LID`) fed by the `kacpid` thread ([hardware/pc.md](hardware/pc.md#acpi-power-battery-backlight-and-hotkeys)). Unmapped extended scancodes are logged on the serial line (`kbd: unmapped sc e0 xx dn|up`, at most 10 per second). The compositor's brightness request goes through login1 `SetBrightness`, which writes `/sys/class/backlight/*/brightness`; group `video` may write that attribute.

### Serial

UART input drains into the console tap's evdev queue. A full evdev queue is discarded Linux-style, which for a byte stream silently lost any burst over ~128 bytes arriving while the reader was busy. `serial_rx_drain` now keeps the tap below eight free slots, parks the excess in an ordered 4 KiB backlog, and stops reading the UART only when that is full — QEMU then back-pressures, since the 16550/PL011 accept only FIFO space; aarch64 masks the PL011 receive interrupts while throttled (`22c8e14`). Interrupt characters and Ctrl-T still act on arrival.

### Serial receive on x86_64

The 16550's receive FIFO trigger level matters more than it looks. The kernel never wrote the FCR, so COM1 kept the firmware's setting: FIFOs on with a 1-byte trigger. QEMU's 16550 advertises receive room only up to that trigger, so it handed the guest one byte per host main-loop pass, and x86 drains the UART only from the 100 Hz tick, stopping at the first empty line-status read. Serial input therefore arrived at a few hundred bytes per second, below the test harness's paced typing rate, and a 3-4 KB typed line queued in the host socket for tens of seconds with no echo. `uart_fifo_init` now programs FCR `0xC7` (FIFOs on and cleared, 14-byte trigger) at boot and logs IIR before and after, so QEMU offers up to 14 bytes per pass.

## Seat and device discovery

Real **libinput**, **libevdev**, **mtdev** and **libxkbcommon** with xkeyboard-config run unmodified. They are Alpine's packages (`ports/alpine/world`, with the `-dev` parts unpacked into the sysroot by `scripts/alpine-dev.py`); only the two shims below are built here. The two pieces of Linux plumbing beneath them that assume a daemon LeandrOS does not have are replaced by **shims**, built from tracked sources rather than shipped as blobs:

- **libudev** ([`shims/libudev`](../ports/input-stack/shims/libudev/libudev.c)) — a small device model: `card0` and `renderD128` (subsystem `drm`) from a static table, and every evdev node, read from the kernel's `/dev/input/hotplug` records with its `ID_INPUT_*` properties derived from the `EVIOCGBIT` capabilities, with syspaths under `/sys/class/{drm,input}` matching the kernel's synthetic sysfs. Enumeration honours subsystem, sysname and property filters; an input monitor delivers `add` and `remove` as devices come and go, a DRM monitor `change` on a display hot-plug. It covers all 82 imports of `libudev-sys` and libinput's calls. libdrm does not use libudev — it reads sysfs directly — which is why the kernel also provides [synthetic sysfs](servers/vfs.md).
- **libseat** ([`shims/libseat`](../ports/input-stack/shims/libseat/libseat.c)) — one seat, `seat0`, with `open_device` a plain `open()` (the compositor runs with permission to open DRM and evdev nodes, and calls `SET_MASTER` itself). It is **VT-aware**: it opens `/dev/tty0` (or, in a user's session, waits on `/sys/class/tty/tty0/active`), returns an fd from `get_fd()` that becomes readable when the active VT changes, and fires `enable_seat`/`disable_seat` exactly on transitions of *its* VT — latched once at open — to and from the foreground. `switch_session` is `VT_ACTIVATE`, and the seat's VT is in `KD_GRAPHICS` for the seat's lifetime (set by greetd's session worker, or by the shim when it runs as root). On a kernel without VTs it degrades to an always-active seat.

**The kernel's `/sys/class/input` is generated, not staged.** [`servers/vfs/src/sysinput.rs`](../servers/vfs/src/sysinput.rs) builds `/sys/class/input/event<N>` (and `/sys/dev/char/13:<64+N>`) from the evdev server's live registry, so a hot-plugged node appears the moment it registers and vanishes on unplug, and `capabilities/{ev,key,rel,abs,msc,led,sw,ff,snd}` are exactly what `EVIOCGBIT` answers. `input<N>` carries `name`, `phys`, `uniq`, `id/*` and `uevent`. [`servers/sysfs`](servers/vfs.md#synthetic-sys) places them in the mounted `/sys` tree. See [VFS](servers/vfs.md).

There is no seatd, and input does not use udevd (that one serves USB sticks, [`ports/udev`](../ports/udev/README.md)). Measured across VT round trips, cosmic-comp drops and retakes DRM master itself through this shim, so no kernel-forced drop or `VT_PROCESS` handshake is needed.

## Delivery is lossless, and the instrument said otherwise

Input reaching Wayland clients was recorded for a long time as lossy under load — the evdev path starving at high pointer rates, with a rate ladder of measurements behind the claim (2.00, 1.12, 0.91, 0.85 events per injected move at 2, 10, 30, 60 moves/s). The ladder reproduced byte-for-byte, and **the cause was the measuring apparatus**.

`putc` polled the UART transmitter with no bound on either architecture, and QEMU's 16550 withholds `LSR.THRE` for exactly as long as its chardev back end refuses the byte. `putc` is reached from IRQ context — the periodic event census runs off the timer tick — so a serial consumer that stopped reading parked CPU 0 inside the timer handler: the tick froze and `poll_events()` never drained the event queue. Every lost event was a host-side `virtio_input_queue_full` (1572 of them, exactly the injected-minus-delivered count); nothing was lost inside the guest. The census that should have caught it could not: its poll counter and tick counter stopped together, so their ratio stayed 1:1.

Three 60 moves/s sweeps in one boot, differing only in who drained QEMU's serial chardev, settle it: **9.5% delivered with the consumer parked, 100% with it reading, 100% with nothing attached at all.** The harness caused what it measured, because it slept while holding the socket open. `putc` now waits against a cycle-counter deadline and latches a wedged flag so a back-pressured console costs one probe per byte (`af9f076`) — an iteration bound was not enough, because each emulated `in` is a host exit and 10,000 of them took ~100 ms, which moved the parked case only to 27%. Console output may be lost; an interrupt handler may not be stalled. After the fix the ladder reads 4.00 events per move at every rate (one move is `ABS_X, SYN, ABS_Y, SYN`), and a regression guard covers the console-stall shape. See [Methodology](development/methodology.md).

## Testing pointer input in QEMU

Inject with **QMP `input-send-event`** and absolute coordinates, never HMP `mouse_move`. `mouse_move` emits relative events, the only pointer is the absolute virtio-tablet, and QEMU's input core drops them with no diagnostic — 280 accepted `mouse_move` commands produced zero guest events, indistinguishable from a broken driver. HMP also cannot hold a chord (`sendkey` presses and releases in one shot), so Ctrl+Alt+Fn needs QMP too. The runner opens a permanent per-run QMP socket for this. Inside the guest, `evtest2` is the destination probe: `motion_abs_frame: PASS` proves motion arrived, and a button-only injection shows `motion_abs_frame: FAIL` with `motion_events > 0`, which is proof `EV_KEY` arrived.

A historical trap: `run-qemu.sh` has four QEMU command lines (UEFI and direct boot, per architecture), and a commit that said it added the tablet to "both architecture branches" put both hunks in the aarch64 half. x86_64 guests got q35's PS/2 mouse, for which there is no driver, while the automated harness — which built its own device list — stayed green for weeks.

## Limitations and open work

- On aarch64, clicks in COSMIC have been reported as ignored while the pointer moves; delivery to evdev is proven on both architectures, and the leading hypothesis is aim (host cursor versus guest mapping under host display scaling), which only a physical mouse can test.
- Horizontal wheel is mirrored but QEMU's tablet advertises none, so it is untested.
- USB mice have no acceleration.
- The libudev shim is not udev: no rules, no persistent database.
- virtio-input is polled at 100 Hz rather than interrupt-driven.

## Code and tests

- [`servers/evdev/src/lib.rs`](../servers/evdev/src/lib.rs), [`drivers/src/virtio_keyboard.rs`](../drivers/src/virtio_keyboard.rs), [`drivers/usb/src/hid/mod.rs`](../drivers/usb/src/hid/mod.rs), [`drivers/src/usb_hid.rs`](../drivers/src/usb_hid.rs), [`arch/x86_64/src/keyboard.rs`](../arch/x86_64/src/keyboard.rs).
- [`userland/evtest2`](../userland/evtest2) — tablet capabilities (including the wheel), absolute motion frames, monotonic and sub-tick timestamps, wheel events, idle poll without false wakes.
- [`userland/evsplit`](../userland/evsplit) — two readers of one node: broadcast (60/60) and exclusive grab.
- [`userland/vttest`](../userland/vttest) — revoke, grab release, VT keyboard routing.

## See also

- [TTY and VT](servers/tty-and-vt.md) — line discipline, VT switching, keymaps.
- [Graphics](graphics/README.md) — the cursor plane and DRM master that pair with input.
- [Desktop](desktop/README.md) — how cosmic-comp consumes all of this.
- [Debugging](development/debugging.md) — serial capture pitfalls and QMP.
