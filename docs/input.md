# Input

Every keyboard and pointer (virtio-input, USB HID, the PS/2 controller of a PC, I2C touchpads, Bluetooth devices through uinput) feeds one evdev server in the kernel, which offers Linux's `input_event` interface on `/dev/input/event*`. Unmodified libinput, libevdev and libxkbcommon run on it; small shims stand in for seatd and for udev's device database. Every open has its own queue, and only the login session on screen can read keyboards and pointers.

```
 virtio keyboard, tablet ─┐                           ┌─► /dev/input/event0 (keyboard, 13:64)
 USB HID keyboard, mouse ─┤                           ├─► /dev/input/event1 (absolute pointer, 13:65)
 PS/2 keyboard, mouse ────┼─► evdev server ───────────┼─► /dev/input/event2… (USB, touchpad, switches, uinput)
 I2C touchpad ────────────┤   (push_event)            └─► the kernel's console (line discipline, VT keys)
 uinput (Bluetooth) ──────┘
 serial UART ───────────────► console only

 libinput + libevdev + mtdev ─ libudev shim ─ libseat shim ─ leandros-seat (with seat=1)
 libxkbcommon + xkeyboard-config
 cosmic-comp (smithay) ─► Wayland clients
```

| Part | Code |
|---|---|
| evdev server, uinput | [`servers/evdev/src/lib.rs`](../servers/evdev/src/lib.rs), [`uinput.rs`](../servers/evdev/src/uinput.rs) |
| virtio-input driver (keyboard, tablet, mouse) | [`drivers/src/virtio_keyboard.rs`](../drivers/src/virtio_keyboard.rs) |
| USB HID | [`drivers/usb/src/hid/mod.rs`](../drivers/usb/src/hid/mod.rs), [`drivers/src/usb_hid.rs`](../drivers/src/usb_hid.rs) |
| PS/2 keyboard and mouse (x86_64) | [`arch/x86_64/src/keyboard.rs`](../arch/x86_64/src/keyboard.rs), `arch/x86_64/src/psmouse.rs`, [`drivers/src/psmouse.rs`](../drivers/src/psmouse.rs) |
| I2C touchpad | [`drivers/src/i2c_hid.rs`](../drivers/src/i2c_hid.rs), [`hid_ptp.rs`](../drivers/src/hid_ptp.rs) |
| Relative pointers into `event1` | [`drivers/src/rel_pointer.rs`](../drivers/src/rel_pointer.rs) |
| `/sys/class/input` | [`servers/vfs/src/sysinput.rs`](../servers/vfs/src/sysinput.rs) |
| libseat and libudev shims | [`ports/input-stack/`](../ports/input-stack) |
| The process that opens the devices for a login's compositor | [`leandros-seat`](../ports/sysbus/src/bin/leandros-seat.rs); see [TTY and VT](servers/tty-and-vt.md) |

## Kernel command-line options

| Option | Effect |
|---|---|
| `seat=1` | A login's `leandros-seat` opens the input devices for its compositor (see [Who may open a node](#who-may-open-a-node)) |
| `touchpad=auto\|i2c\|ps2\|ps2!` | Which touchpad driver to use; `auto` prefers I2C |
| `touchpad.debug=1` | Log touchpad reports |
| `evdev.serialkbd=1` | Add a `serial-kbd` node that turns serial bytes into key presses |

## The evdev server

### Devices and events

`struct input_event` is Linux's (24 bytes). The event types are `EV_SYN`, `EV_KEY`, `EV_REL`, `EV_ABS`, `EV_LED`, `EV_SW` and `EV_FF`. Up to 16 nodes exist. Two are always there:

- **`event0`, the keyboard.** Linux key codes. Key down and up are separate events and there is no repeat event; clients repeat by themselves, and the tty layer repeats for the text consoles (250 ms delay, 33 ms period, changed by `KDKBDREP`). It has the Num, Caps and Scroll Lock LEDs.
- **`event1`, the absolute pointer.** QEMU's virtio-tablet: `ABS_X`, `ABS_Y`, buttons, `INPUT_PROP_POINTER` without `INPUT_PROP_DIRECT`, so libinput takes it for a pointer, not a touchscreen.

USB devices, touchpads, the lid and power-button switch device and uinput devices get nodes of their own, which go away with `ENODEV` and `POLLHUP` when the device does.

The virtio-input driver tells its devices apart by the event types they report: absolute axes make a tablet, `REL_X` with `REL_Y` a mouse, anything else a keyboard. A mouse (`virtio-mouse-pci`, not attached by default) gets a relative node of its own, with the device's name and ids.

Ioctls: `EVIOCGVERSION`, `EVIOCGID`, `EVIOCGNAME`, `EVIOCGPHYS`, `EVIOCGUNIQ`, `EVIOCGPROP`, `EVIOCGBIT`, `EVIOCGABS`, `EVIOCGKEY`, `EVIOCGLED`, `EVIOCGSW`, `EVIOCGMTSLOTS`, `EVIOCSCLOCKID` (per open; unknown clocks are refused), `EVIOCGRAB`, `EVIOCREVOKE`, the force-feedback ioctls, and `FIONREAD`.

Capabilities come from the device, not from a table: the virtio-input driver reads the device's own bitmaps and evdev reports them. This matters because libevdev drops every event that the node did not advertise, and libinput handles a wheel differently when `REL_WHEEL_HI_RES` is advertised.

Events are stamped with the monotonic clock at full resolution when they are pushed.

`/proc/bus/input/devices` lists the devices as Linux does.

### Queues per open

Every open of a node has its own queue, and each event goes to all of them, as on Linux.

| Property | Value |
|---|---|
| Depth of a queue | 256 events |
| Queues in all | 80 |
| Per user (login uid) | 16; all users together 32 |
| For the compositor of a graphical session | 16 more, one per node, so that other programs cannot keep it from opening its devices again |
| For the console and privileged processes | 16 |
| No queue free | `open` fails with `EMFILE` |
| Overflow | The queue is emptied and `SYN_DROPPED` is queued, as on Linux |

- A queue is tagged with the VT of the session that opened it and gets nothing while another VT is on screen.
- `EVIOCGRAB` gives its open exclusive delivery.
- `EVIOCREVOKE` ends an open for good (`ENODEV` on read, write and ioctl; `POLLERR|POLLHUP`; its grab is released), as seatd expects.
- Wake-ups of polling tasks are collected per burst and sent once from the tick.

### Who may open a node

The rule is stricter than the file mode (`root:input 0660`):

| Node | May open |
|---|---|
| Keyboard, mouse, touchpad | A privileged process (`CAP_SYS_ADMIN`), or a process of the login session whose VT is on screen. Everyone else gets `EACCES`, whatever the mode and groups say. |
| Gamepad (joystick or gamepad buttons, no letter keys, no mouse button) | The login session of any VT |
| `/dev/input/hotplug` | Everyone; it carries no input events |

The login session is Linux's audit session id (`/proc/<pid>/sessionid`): login, sshd and greetd's session worker start one by writing `/proc/self/loginuid`, and child processes inherit it. An ssh login or a service therefore gets no input devices, and `evtest` needs root there.

With `seat=1`, a login's `leandros-seat` hands the descriptors to the compositor, as logind does on Linux. Once it has opened a device, no other unprivileged process of that session can open a keyboard, mouse or touchpad, and what such a process had open is revoked. The opens end with the session.

A process without any login id opens by the file mode alone until the first graphical session with a login id begins (`[EVDEV] no graphical session has a login id yet` in the log). This keeps a root file system with an older greetd usable; what was opened that way is revoked at that moment.

### Console and VT keys

Every keyboard source passes `push_event`, so the VT rules are applied there:

| Keys | Effect |
|---|---|
| Ctrl+Alt+F*n* | Switch to VT *n*. No client sees the chord. |
| Ctrl+Alt+Del | On a text console: init gets SIGINT and restarts the machine in order. Before init runs, or with `1` in `/proc/sys/kernel/ctrl-alt-del` (also `reboot(2)` with `CAD_ON`), the kernel syncs and restarts at once. A graphical session gets the keys itself. |
| Ctrl+Alt+Esc | Back to VT 1, even from a client that grabbed the keyboard: the key is handled before delivery, so it cannot be grabbed. |

A key goes to the kernel's line discipline only while the console owns the keyboard, not while a compositor holds the VT in `KD_GRAPHICS` or its owner reads raw scancodes. Keys on text VTs are translated by the console keymap (US by default; `loadkmap` changes it). See [TTY and VT](servers/tty-and-vt.md).

## Input sources

### virtio-input

One driver serves every virtio-input function on the bus. It is polled from the 100 Hz tick on CPU 0, taking locks only by `try_lock`; that limits sampling to 100 Hz. Device registers are read through assembly accessors (`ldrb`, `strb`), because a compiler-chosen addressing mode with write-back traps under HVF.

### USB HID

Boot-protocol keyboards and mice work over xHCI interrupt pipes, on real machines and with `run-qemu.sh --usb-input`. USB HID can be a loadable module ([Modules](kernel/modules.md)).

- Each pipe keeps eight transfers queued and is harvested from the boot CPU's tick. A halted endpoint is recovered step by step across ticks, at most 16 times.
- Keyboards: the boot report is compared with the previous one and turned into key events. A held key is sent again as a press after the console's repeat delay; libinput ignores a press of a key that is down. The LEDs follow the VT on screen, or the `EV_LED` events a compositor writes.
- Mice: libinput rejects a node that is both absolute and relative, so relative motion is added up into an absolute position (one count is one pixel, no acceleration) on `event1`.
- Devices that have no boot protocol (QEMU's `usb-tablet`, media keys, gamepads) are logged as unsupported. Devices behind a hub work.

### PS/2 (x86_64)

The driver decides as Linux does whether a controller exists (the ACPI 8042 flag, the status port, a flush, a self-test with timeouts) and checks again after the xHCI hand-off from the BIOS, because firmware often only emulates the controller for USB keyboards. The devices have Linux's names and ids on `BUS_I8042`; a trackstick has the `POINTING_STICK` property. The mouse port (mouse, Synaptics touchpad, trackstick) feeds `event1` like a USB mouse.

The lock LEDs follow the same state as those of a USB keyboard: the text console's while it owns the keyboard, else what the compositor wrote to the node. The timer tick of the boot CPU sends command 0xED when that state changes and never waits for the answer, which comes through IRQ 1; a keyboard that does not answer is left alone after three tries. Code that polls the data port itself (mouse setup, sleep) takes it with `aux_take` first, and the LEDs are sent again afterwards. `/proc/kbdled` (root) counts the commands and the keyboard's answers. Test: suite `ps2led`.

### Touchpads and multitouch

The laptop's pad is an I2C-HID Precision Touchpad ([laptop](hardware/laptop.md#touchpad-i2c-hid-precision-touchpad)). It is a node of its own on `BUS_I2C`, which libinput takes for a touchpad because it has `BTN_TOOL_FINGER` and no `INPUT_PROP_DIRECT`.

- **Protocol B.** Five slots: `ABS_MT_SLOT`, `ABS_MT_TRACKING_ID`, `ABS_MT_POSITION_X/Y`, `ABS_MT_TOOL_TYPE`, with `BTN_TOUCH`, `BTN_TOOL_FINGER` to `BTN_TOOL_QUINTTAP` and `BTN_LEFT`; `INPUT_PROP_POINTER|BUTTONPAD`. A contact without the confidence bit (a palm) is dropped.
- **State.** evdev keeps a slot table per device, so `EVIOCGMTSLOTS` answers.
- **Fallback.** If the I2C pad fails, the PS/2 Synaptics path is used. The trackstick stays a relative pointer either way.
- **Polling.** The pad's interrupt line is not wired. The driver polls every 8 ms while fingers are down and every 100 ms otherwise.

Gestures were checked with the capability probe and `uinputtest`, not yet with a finger in a compositor.

### uinput

`/dev/uinput` creates devices from userspace, as on Linux: keyboards, mice, gamepads and multitouch touchpads (`UI_SET_PROPBIT`, `UI_ABS_SETUP`).

- **Keyboards** made through uinput also type on the text consoles, like a USB keyboard. `bthid` makes Bluetooth keyboards and mice this way.
- **LEDs.** With `UI_SET_EVBIT(EV_LED)` and `UI_SET_LEDBIT`, a change that a client writes arrives in the creator's `read`; `bthid` lights a Bluetooth keyboard's Caps Lock with it.
- **Force feedback.** `UI_SET_FFBIT` with `ff_effects_max` (at most 32 slots; Linux allows 96). `EVIOCSFF`, `EVIOCRMFF` and `EVIOCGEFFECTS` of a client are passed to the creator as `UI_BEGIN_FF_UPLOAD`/`UI_END_FF_UPLOAD` and `UI_BEGIN_FF_ERASE`/`UI_END_FF_ERASE`, and a play event arrives in the creator's `read`.

### Laptop keys and lid

The brightness keys are `KEY_BRIGHTNESSDOWN` and `KEY_BRIGHTNESSUP`; mute and volume keys are mapped too. Lid and power button come from the switch device "ACPI Power Buttons" (`SW_LID`) ([laptop](hardware/laptop.md#acpi-power-battery-backlight-and-hotkeys)). The compositor changes the brightness through login1 `SetBrightness`, which writes `/sys/class/backlight/*/brightness`. Unknown extended scancodes are logged (`kbd: unmapped sc e0 xx`).

### Serial

The serial line is a terminal, not a keyboard. Its bytes go to the kernel's console queue only; no open of `event0` sees them, and a compositor on the display does not cut the serial console off. `evdev.serialkbd=1` (or root's ioctl `0x45f0` on `/dev/input/hotplug`) adds a separate node `serial-kbd` that gets each byte as a US-layout key press and release, for headless tests.

- Bytes that the console queue cannot take wait in a 4 KiB backlog. When that is full the UART is no longer read, and QEMU holds the sender back. Interrupt characters and Ctrl-T act when they arrive.
- On x86_64 the 16550's FIFO is set to a trigger level of 14 bytes (`uart_fifo_init`, FCR `0xC7`). With the firmware's level of one byte, QEMU delivered a few hundred bytes per second.

## Seat and device discovery

libinput, libevdev, mtdev and libxkbcommon with xkeyboard-config are Alpine's packages. Two shims replace the daemons they expect:

- **libudev** ([`shims/libudev`](../ports/input-stack/shims/libudev/libudev.c)): `card0` and `renderD128` from a table, and every evdev node from the records of `/dev/input/hotplug`, with `ID_INPUT_*` properties derived from the node's capabilities and paths that match the kernel's sysfs. An input monitor reports `add` and `remove`; a DRM monitor reports `change` on a display hot-plug. There are no rules and no database.
- **libseat** ([`shims/libseat`](../ports/input-stack/shims/libseat/libseat.c)): one seat, `seat0`. `open_device` is `open()`. The shim watches the active VT (`/dev/tty0`, or `/sys/class/tty/tty0/active` in a user's session) and calls `enable_seat` and `disable_seat` when its own VT comes to the foreground or leaves it. `switch_session` is `VT_ACTIVATE`.

There is no seatd. udevd runs for USB storage only ([`ports/udev`](../ports/udev/README.md)).

`/sys/class/input/event<N>` and `/sys/dev/char/13:<64+N>` are generated from evdev's live table, so a hot-plugged node appears when it registers. `capabilities/*` and `properties` are the same bitmaps that the ioctls answer. See [VFS](servers/vfs.md#synthetic-sys).

## Testing input in QEMU

- Inject pointer events with QMP `input-send-event` and absolute coordinates. HMP `mouse_move` sends relative events, which QEMU drops without a message because the only pointer is the absolute tablet. HMP `sendkey` cannot hold a chord, so Ctrl+Alt+F*n* needs QMP too. The runner opens a QMP socket per run.
- A harness that stops reading the serial console must not be taken for lost input: console output waits only up to a deadline and is then dropped, so a full serial line cannot stall the timer interrupt that polls the devices.

| Test | Covers |
|---|---|
| [`userland/evtest2`](../userland/evtest2) | The tablet's capabilities, motion frames, timestamps, the wheel, the clock per open, poll without false wake-ups |
| [`userland/evsplit`](../userland/evsplit) | Two readers of one node: both get every event; a grab excludes the other |
| [`userland/vttest`](../userland/vttest) | Revoke, grabs, keys and VTs, the session rules (`evdev_*` cases) |
| [`userland/uinputtest`](../userland/uinputtest) | uinput: a five-slot touchpad, force feedback, LEDs |

## Limits

- virtio-input and USB HID are polled at 100 Hz.
- USB mice and PS/2 mice have no acceleration of their own.
- Only boot-protocol USB devices work.
- The horizontal wheel is untested: QEMU's tablet has none.
- On aarch64 under QEMU, clicks while the pointer moves have been reported as ignored. Delivery to evdev is proven; the cause is not known.

## See also

- [TTY and VT](servers/tty-and-vt.md), [Graphics](graphics/README.md), [Desktop](desktop/README.md), [Debugging](development/debugging.md).
