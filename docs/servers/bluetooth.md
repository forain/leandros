# Bluetooth host seam: /dev/hci0 and btd.sock

Bluetooth is a userland host on a raw kernel node. The kernel brings the controller up and offers it as `/dev/hci0`; the daemon `btd` owns it and does HCI, L2CAP, pairing and link keys; clients such as `bthid` (input devices) and the desktop's `org.bluez` service talk to `btd` over a socket. Classic (BR/EDR) input devices work on the Pi 5 and on the laptop's Intel controller. Bluetooth Low Energy is scan only, and there is no audio (A2DP).

This page is the contract between the layers: the code names its sections A, B, C and H.

```
 bthid / btctl / org.bluez shim      userland clients
        |  AF_UNIX stream  /run/bluetooth/btd.sock   (section B)
 btd  (userland/btd, links lib/bt-host)   HCI core, ACL, L2CAP, SSP, link keys
        |  read/write whole H4 packets   /dev/hci0    (section A)
 kernel (Pi 5: UART + patchram + H4 framer; USB: btusb + Intel or MediaTek firmware)
```

## Using it

`btd` starts by itself once `/dev/hci0` exists (see [Supervision](#supervision)). Devices are paired from Settings > Bluetooth or with `btctl`:

| Command | Does |
|---|---|
| `btctl show` | the controller: address, version, state |
| `btctl scan [SECS]` | look for devices |
| `btctl devices` (also `list`, `paired-devices`) | known devices and their flags |
| `btctl pair ADDR`, `btctl remove ADDR` | pair; forget the key |
| `btctl connect ADDR [PSM]`, `btctl disconnect ADDR` | open a channel; end the link |
| `btctl block ADDR`, `btctl unblock ADDR` | refuse a device |
| `btctl power on\|off` | the radio |
| `btctl stats` | packet counts (root only) |
| `bthid connect ADDR \| forget ADDR \| list \| stats \| selftest SECS` | the input-device host |

Kernel command line:

| Option | Meaning |
|---|---|
| `bt=0` | no Bluetooth at all |
| `bthid=0` | no input-device host |
| `bt.baud=N` | Pi 5: the UART rate after set-up (default 3 Mbaud) |
| `bt.fw=0` | Pi 5: skip the firmware patch |
| `bt.bdaddr=auto\|dt\|otp\|keep\|xx:xx:xx:xx:xx:xx` | Pi 5: where the device address comes from |
| `btusb.fw=0` | USB: skip the firmware download, use the controller as found |
| `bt.skip=<vendor id>` | USB: leave that vendor's controllers alone (hex, for example `bt.skip=0e8d`) |
| `bt.mtk=1` | Bluetooth module only: run the MediaTek set-up |

`btd` options: `--idle-ms N` (default 5000), `--grace-ms N` (default 20000), `--accept-peripheral`, `--no-link-policy`, `--trace`, and for tests `--fd N` (controller on an inherited descriptor, any byte stream), `--dev PATH`, `--sock PATH`, `--keys PATH`. Without a controller it prints `[btd] no controller: /dev/hci0: errno N` and exits 1.

Files:

| Path | Content |
|---|---|
| `/run/bluetooth/btd.sock` | the client socket, `root:bluetooth 0660` |
| `/run/bluetooth/bthid.connect` | bthid's spool of addresses to connect, `root:bluetooth 0660` |
| `/var/lib/bluetooth/linkkeys` | link keys, `0600` in a `0700` directory, root's |
| `/var/lib/bluetooth/settings` | `powered on\|off` and `blocked ADDR` lines, `0600` |
| `/var/lib/bluetooth/hid-<ADDR>`, `hid-devices` | bthid's cache of HID descriptors and its device list |

The `bluetooth` group is gid 112 (Debian's convention). The session user is a member, which is what lets the desktop's applet work without root.

## A. Kernel raw HCI node `/dev/hci0` (Pi UART and btusb implement; btd consumes)

- Char device, `root:root 0600`. Exclusive: a second `open` fails with `EBUSY`.
- The node exists only once the controller's vendor set-up is done (firmware patch, baud rate, address). btd starts with its own `HCI_Reset`.
- `write(fd, buf, n)`: exactly **one whole H4 packet** per call, type byte first: `0x01` command (`01 op_lo op_hi plen params…`), `0x02` ACL (`02 h_lo h_hi l_lo l_hi data…`), `0x03` SCO. It returns `n`; `EINVAL` if the length field does not match; `EAGAIN` with `O_NONBLOCK` if the send queue (16 packets) is full.
- `read(fd, buf, n)`: exactly **one whole H4 packet** (`0x04` event, `0x02` ACL, `0x03` SCO, `0x05` ISO), never a part, never two. If `n` is too small the answer is `EMSGSIZE` and the packet stays queued. btd reads with a 4096-byte buffer. `O_NONBLOCK`: `EAGAIN` when empty.
- `poll`: `POLLIN` when a packet is queued, `POLLOUT` when a write will not block, `POLLHUP` and `EIO` if the controller died (btd logs and exits).
- The receive queue holds 64 packets; on overflow the kernel drops the **newest** and counts it (`[bt] rx drop`).
- There are no ioctls. Flow control (HCI command credits, completed-packet counts) is btd's job.
- btd also accepts a plain byte stream and frames it itself, so a pty or socket pair can stand in for tests.

`hcidev_core.rs` is this queue logic, pure and tested on the host; `hcidev.rs` is the kernel handler. Both transports share them.

## B. btd client API `/run/bluetooth/btd.sock` (btd implements; bthid/btctl consume)

AF_UNIX `SOCK_STREAM`. Every message is a frame `len:u16 LE | op:u8 | payload`, where `len` counts `op + payload`. All integers are little-endian. `bdaddr` is 6 bytes in **HCI order** (the reverse of the printed `AA:BB:CC:DD:EE:FF`). `bt_host::api` encodes and decodes (`no_std`, tested on the host); the blocking client is `btd::client`:

```rust
use btd::client::Bt;                       // dependency: btd = { path = "../btd" }
let mut bt = Bt::open()?;                  // connects to btd.sock
let ch = bt.connect(addr, 0x11)?;          // Channel { cid, peer_mtu }; blocks until open or failed
                                           // errors: client::Error::{Io(errno), Status(code)}
bt.listen(0x11)?; bt.listen(0x13)?;        // incoming channels on these PSMs go to THIS client
match bt.next()? {                         // blocking; or poll bt.fd() then bt.next()
    Msg::Recv { cid, data } => ..,        // one L2CAP SDU (reassembled)
    Msg::Incoming { cid, addr, psm, .. } => .., // already open (auto-accepted)
    Msg::Closed { cid, reason } => ..,
    _ => ..
}
bt.send(cid, &sdu)?; bt.close(cid)?;
```

Requests (client to btd):

| op   | name    | payload                       | reply |
|------|---------|-------------------------------|-------|
| 0x01 | CONNECT | req:u16 bdaddr[6] psm:u16     | CONNECT_RESULT |
| 0x02 | LISTEN  | psm:u16                       | RESULT(op=0x02) |
| 0x03 | SEND    | cid:u16 data…                 | none (errors: CLOSED) |
| 0x04 | CLOSE   | cid:u16                       | CLOSED |
| 0x10 | SCAN    | secs:u8 (0 = stop)            | DEVICE… then RESULT(op=0x10) at the end |
| 0x11 | DEVICES | -                             | DEVICE… then RESULT(op=0x11) |
| 0x12 | PAIR    | bdaddr[6]                     | RESULT(op=0x12) |
| 0x13 | REMOVE  | bdaddr[6]                     | RESULT(op=0x13) |
| 0x14 | INFO    | -                             | INFO |
| 0x15 | DISCONNECT | bdaddr[6]                  | RESULT(op=0x15) |
| 0x16 | CANCEL_PAIR | bdaddr[6]                 | RESULT(op=0x16); each open PAIR gets status 11 |
| 0x17 | BLOCK   | bdaddr[6] on:u8               | RESULT(op=0x17) |
| 0x18 | POWER   | on:u8                         | RESULT(op=0x18), before the change is complete (see INFO) |
| 0x19 | STATS   | -                             | HCI_STATS, LINK_STATS…, CHAN_STATS… then RESULT(op=0x19); root only (else status 4) |

Replies and events (btd to client):

| op   | name           | payload |
|------|----------------|---------|
| 0x81 | CONNECT_RESULT | req:u16 status:u8 cid:u16 peer_mtu:u16 |
| 0x83 | RECV           | cid:u16 data… |
| 0x84 | CLOSED         | cid:u16 reason:u8 (status code) |
| 0x85 | INCOMING       | cid:u16 bdaddr[6] psm:u16 peer_mtu:u16 |
| 0x86 | LINK           | bdaddr[6] up:u8 incoming:u8 (BR/EDR link up or down; sent to LISTEN owners) |
| 0x90 | DEVICE         | bdaddr[6] flags:u8 (1 paired, 2 connected, 4 LE, 8 LE-random, 16 stored key not accepted, 32 blocked, 64 input channel open) rssi:i8 class:u24 name… (UTF-8, rest of frame) |
| 0x91 | RESULT         | op:u8 status:u8 |
| 0x92 | INFO           | bdaddr[6] hci_ver:u8 lmp_subver:u16 manufacturer:u16 state:u8 (0 init, 1 ready, 2 dead, 3 switched off) name… |
| 0x93 | HCI_STATS      | events:u32 acl_rx:u32 no_link:u32 acl_tx:u32 (packets from and to the controller; ACL for an unknown handle) |
| 0x94 | LINK_STATS     | bdaddr[6] flags:u8 (1 LE, 2 secure) rx_packets:u32 rx_bytes:u64 rx_broken:u32 rx_no_chan:u32 tx_packets:u32 tx_bytes:u64 waiting:u32 (ACL packets since the link came up; bytes in the send queue) |
| 0x95 | CHAN_STATS     | cid:u16 bdaddr[6] psm:u16 open:u8 rx_packets:u32 rx_bytes:u64 rx_dropped:u32 tx_packets:u32 tx_bytes:u64 (SDUs; dropped = channel not open or link not secure) |

Status codes:

| Code | Meaning | Code | Meaning |
|---|---|---|---|
| 0 | ok | 7 | busy |
| 1 | no controller, or not ready | 8 | bad request |
| 2 | page timeout (unreachable) | 9 | timeout |
| 3 | authentication failed | 10 | remote closed, or link lost |
| 4 | refused (PSM not supported) | 11 | local close |
| 5 | security block | 12 | device blocked |
| 6 | no resources | 13 | not saved (see below) |

Semantics:

- **CONNECT** brings the link up if needed. For any PSM other than SDP (1) the device must be paired (else status 3 at once), and the link is first made secure with the stored key ([Security rules](#h-security-rules)); a paired device's SDP channel needs that too. CONNECT never pairs. Channels are L2CAP basic mode; our MTU is 672, and longer PDUs are dropped.
- **PAIR** opens a pairing for that one address, for at most 55 s: Secure Simple Pairing (we are NoInputNoOutput, so just-works; numeric comparison is accepted), else legacy PIN `0000`. For a device that is already paired it checks the stored key and replaces it only if the device no longer accepts it.
- **Channels belong to the client socket** that opened or accepted them. When it disconnects, btd closes them and drops its LISTENs.
- **LISTEN.** One client per PSM (a second gets status 7). PSMs below 0x1001 are for root only (status 4), as on Linux. Incoming channels on a listened PSM are accepted and configured by btd once the link is secure; the client sees INCOMING only when the channel is open. Other PSMs get "PSM not supported".
- **SEND.** The payload is at most `peer_mtu`; a larger one is dropped with a log line. SEND on a channel that is not the client's answers CLOSED(cid, 8).
- **Limits.** A device may have 16 channels, all together 512. A client may have 32 channels, 4 open PAIR requests and 4 LISTENs. At most 64 clients that are not root's are connected, 12 of one user.
- **btd never waits for a client.** Up to 256 KiB of answers and events wait for each one; beyond that it is disconnected.
- **Send queues.** Each link has its own queue of at most 64 KiB; what does not fit is dropped, echo answers first. Links take turns, and none may hold all of the controller's buffers. Channel data waits while the link is not secure, and is dropped when btd ends the link.
- **Idle links.** A link with no channel and no pending operation is disconnected after 5 s (`--idle-ms`); security traffic does not count as idle. An incoming link from a paired device gets 20 s (`--grace-ms`).
- **Link keys** are one line per device, `AA:BB:CC:DD:EE:FF <32 hex key> <key type> <name>`. The file is written atomically (new file, sync, rename). After a failed write the old file stays and btd tries again every 10 s. A new key is written before btd sends anything else.
- **Files that cannot be read.** btd never replaces a key or settings file it could not read whole; it tries again every 10 s and at each request that changes the file. Until then PAIR is refused with status 13. REMOVE, BLOCK and POWER answer 13 and are applied to the file once it can be read; REMOVE and BLOCK take effect at once all the same. Without the settings the radio stays off, because btd does not know which devices are blocked.
- **BLOCK** ends the link and pairing with a device and refuses its connections and pairings until it is unblocked or removed; its key stays.
- **POWER off** ends every link, stops scanning and resets the controller, which leaves it in standby; a CONNECT then gets status 1. Both settings apply again after a restart.
- **LE** is scan only (DEVICE with flag 4). An incoming LE link gets an ATT stub (MTU 23, everything else "request not supported") and an SMP stub ("pairing not supported").

## C. org.bluez for the desktop (`leandros-sysbus bluez`, ports/sysbus/src/bluez)

The COSMIC Bluetooth applet and Settings > Bluetooth speak BlueZ 5 D-Bus. `leandros-sysbus bluez`, activated by D-Bus from `org.bluez.service`, translates that to btd. Both programs are unmodified.

| D-Bus | btd |
|---|---|
| `/org/bluez` | `AgentManager1`, `ProfileManager1`. Agents are accepted and never called, since btd pairs just-works |
| `/org/bluez/hci0` (`Adapter1`) | exists once btd reports a ready controller, and stays while the radio is switched off |
| `/org/bluez/hci0/dev_AA_BB_…` (`Device1`) | one per device of DEVICES, polled every 1.5 s |
| `StartDiscovery` | SCAN in 30 s rounds until `StopDiscovery`, 10 minutes at most |
| `Pair`, `CancelPairing` | PAIR (`Already Exists` for a paired device), CANCEL_PAIR |
| `RemoveDevice`, `Disconnect` | REMOVE, DISCONNECT |
| `Powered`, `Blocked` | POWER, BLOCK |

`Connect` depends on the device. An input device (major class 5) is paired first if needed; then its address is appended to bthid's spool `/run/bluetooth/bthid.connect` and the shim waits up to 15 s for the link. Any other device, and an input device when no bthid runs, gets an SDP channel that is held open until `Disconnect`, because btd ends a link without channels after 5 s.

When a paired device does not accept its key, `Connect` fails with `br-connection-key-missing`, as BlueZ. When the device called by itself, the shim shows a desktop notification (at most one in 10 minutes for a device). The user removes the device and pairs it again.

Test: `dbus-run-session -- leandros-sysbus bluez-test` (in `regress`), which runs `bttest serve SOCK KEYS`: btd on a scripted controller.

## D. Pi 5 transport: UART HCI bring-up (`drivers/src/bt/`)

The Pi 5's CYW43455 Bluetooth is on `uarta` (`0x10_7d50_c000`). The device tree calls it `brcm,bcm7271-uart`: an 8250-family 16550 (register shift 2, 96 MHz clock, divisor 52 at 115200 and 2 at 3 Mbaud, automatic RTS/CTS), **not a PL011**. Receive is polled.

`bt::bringup` follows Linux's `btbcm` and `hci_bcm`: HCI Reset, Read Local Version, the `.hcd` firmware patch (`BCM4345C0.hcd` from Alpine's `linux-firmware-brcm`; each record is validated), 250 ms, Reset, the switch to 3 Mbaud, then Read Version and Read BD_ADDR. `/dev/hci0` appears only after all of it succeeded.

What the chip needs, each found on the real board:

- **Pin mux.** The firmware leaves GPIO 24-27 as plain GPIOs. They are switched to `uart0` (function 4; RTS and TXD without bias, CTS and RXD pulled up), and `BT_ON` (GPIO 29) is driven low before a power cycle.
- **Time after a reset.** The controller drops commands for 100 ms after every HCI Reset (`RESET_SETTLE_MS`). The first Read Local Version is tried twice.
- **RTS at the `BT_ON` edge.** The chip samples the host's RTS when `BT_ON` rises; with RTS asserted it answers the Reset and then ignores commands. RTS is held off across the edge, and there is one cold power-cycle retry.
- **Flow-control fallback.** If Read Local Version gets no answer under automatic flow control, the driver drives RTS/CTS itself and logs the pad levels.
- **Address.** The chip's placeholder address (`43:45:c0:00:1f:ac`) is replaced. With `bt.bdaddr=auto` the address is the firmware's Ethernet MAC + 2, because the OTP read fails on the Pi. Link keys are stored per address, so a new address means pairing every device again; `bt.bdaddr=keep` avoids that.

## E. Laptop transport: `btusb` and the Intel 8265

A USB Bluetooth controller is an interface of class E0/01/01. `drivers/usb/src/xhci/btusb.rs` opens its interrupt-IN and bulk endpoints, sends commands on endpoint 0 (class request `0x20`) and recovers a failed endpoint without resetting the xHCI controller, since the root file system may be on USB. `bt::usb_reasm` puts H4 packets together from USB chunks. The thread exists only when such an interface was found, and it registers the same `/dev/hci0`.

| Controller | Set-up | Firmware |
|---|---|---|
| Intel 8265 (`8087:0a2b`, HP EliteBook 840 G5) | `bt::btintel`: the secure-bootloader flow (version, boot parameters, the signed `.sfi` in `0xfc09` fragments, Intel Reset, the `.ddc` file, event mask). About 1.3 s. A controller that is already operational (warm reboot, kexec) skips the download | `ibt-12-16.sfi`/`.ddc`, Alpine `linux-firmware-intel` |
| MediaTek MT7921K (`0e8d:0608`) | `bt::btmtk`: the WMT patch download ([observed sequence](../design/btmtk-wmt-sequence.md)). The path that sends the patch bytes has not run on hardware | `BT_RAM_CODE_MT7961_1[a]_2_hdr.bin`, Alpine `linux-firmware-mediatek` |

**As a kernel module.** Bluetooth is a tristate (`CONFIG_BT`, default `y`). With `CONFIG_BT=m` the USB transport moves into `modules/bt` (alias `usb * * e0 01 01`); the HCI node and the Pi UART transport stay built in. In the module the MediaTek set-up runs only with `bt.mtk=1`. `scripts/kmod/autoloadtest.sh <arch> bt` tests the module with a made-up interface, because QEMU has no USB Bluetooth controller. See [../kernel/modules.md](../kernel/modules.md).

## F. Input devices: `bthid` and `/dev/uinput`

`userland/bthid` is the HID host, a btd client.

- It listens on PSMs 0x11 (control) and 0x13 (interrupt), so devices can reconnect by themselves, and opens both for outgoing connects.
- Its own SDP client reads the vendor and product ids and the HID descriptor, which it caches (at most 4096 bytes) in `/var/lib/bluetooth/hid-<ADDR>`.
- A parser of the report descriptor maps a device to a gamepad, keyboard or mouse, one evdev node each. Gamepads are normalised as on Linux (sticks `-32768..32767`, triggers `0..255`, hat, `BTN_SOUTH`…).
- Special handling exists for DualShock 4, DualSense, Switch Pro and 8BitDo in Switch mode (`057e:2009`); 8BitDo D-input and Xbox One S with classic firmware use the generic path.
- A device that sends a virtual cable unplug on the control channel ends its session.

**evdev nodes** are made through `/dev/uinput` ([`servers/evdev/src/uinput.rs`](../../servers/evdev/src/uinput.rs)), a subset of Linux's interface: `UI_SET_*BIT`, `UI_ABS_SETUP`, `UI_DEV_SETUP`, `UI_DEV_CREATE`/`DESTROY`, `UI_GET_VERSION`/`SYSNAME`, and multitouch slots. The node is `root 0600`; the nodes it makes are `root:input 0660` like USB ones. A uinput keyboard also types on the text consoles, as a USB keyboard does.

**Keyboard LEDs.** The LEDs in a keyboard's descriptor (Num, Caps, Scroll Lock, Compose, Kana) are LEDs of its evdev node. What the desktop writes to them, bthid reads back from uinput and sends as an output report (`0xa2`) on the interrupt channel.

**Not done:** Xbox Wireless controllers with new firmware use Bluetooth LE (HID over GATT), which needs an ATT/GATT client and SMP in btd.

### Connected, but nothing arrives

Counts show where the reports stop. They are numbers only, and root only, because they tell when somebody types. Run both commands, press ten keys, run both again:

```
btctl stats      # Controller, Link and Channel lines; psm 0x0013 carries the reports
bthid stats      # per device since bthid started; up to 2 s old
```

| What grows with the keys | Where it stops |
|---|---|
| nothing, `acl-rx` neither | device, radio or HCI transport |
| `acl-rx`, but only with `no-link`, `broken` or `no channel` | btd: link, reassembly or channel number |
| `dropped` of the channel | btd: channel not open or link not secure |
| `rx` of the channel, but not `interrupt` of bthid | socket between btd and bthid |
| `interrupt`, with `early` or `other` | bthid: device not set up, or no input reports |
| `reports`, with `silent` | bthid: the report decodes to no change |
| `events-failed` | `/dev/uinput` |
| `events-written` | after evdev: compositor or its configuration |

btd's trace mode (`BTD_TRACE=1`, `/etc/btd.trace` or `--trace`) logs `acl<`, `acl>`, `ncp` and `sig` lines with up to 32 bytes of each frame. It is no substitute for the counts: it logs what is typed.

## G. Incoming links, page crossing and reconnect

A sleeping gamepad wakes and pages the host; it does not wait to be paged. Both sides can page at once.

- **Page crossing.** An outgoing connect that loses to an incoming one (status `0x0b`) is not an error: btd waits up to 10 s for the incoming link, then reports busy. bthid tries a busy connect once more after 2 s, and connects itself when a LINK event is followed by 3 s of silence. A failed outgoing connect never ends a session that exists.
- **Who may connect.** Only a paired device, or one that is being paired. An L2CAP request other than SDP on a link that is not secure yet is answered "pending, authentication" and completes when the link is secure, or is refused with a security block.
- **Role.** btd accepts a connection as **central**. `--accept-peripheral`, `BTD_ACCEPT_PERIPHERAL=1` or `/etc/btd.accept-peripheral` select the peripheral role.
- **Connections btd makes.** As Linux does: the default link policy lets a device use sniff mode and switch roles; an L2CAP Information Request goes out before the first channel (4 s at most for the answer); inquiry and LE scan stop while a connection, pairing or channel is set up and go on 3 s later. `--no-link-policy`, `BTD_NO_LINK_POLICY=1` or `/etc/btd.no-link-policy` keep the policy at 0. The log shows role changes and each link's first six mode changes. Without these steps input devices stay silent on connections made from the Pi; that the steps cure this there is not confirmed.
- **Stale state.** A new connection for an address drops an older link to it. A channel timeout with no ACL credits left and none outstanding logs `ACL credit leak, restoring N` and resets the count.

Reconnect of a sleeping 8BitDo gamepad without any command is confirmed on the Pi 5.

## H. Security rules

`lib/bt-host/src/host.rs` follows BlueZ and the Linux HCI core.

- **Pairing needs the user.** Every kind of pairing (legacy PIN, SSP; SMP is always refused) is answered positively only while a PAIR request for that address is open. Connections, those of `bthid` included, never count as one.
- **Keys stay.** A stored link key is replaced only inside a PAIR request, never by a weaker kind of key (legacy PIN < unauthenticated P-192 < unauthenticated P-256 < authenticated P-192 < authenticated P-256; debug keys are never taken or loaded), and it stays stored until the new one has arrived. Only REMOVE deletes it.
- **Secure link.** A link is secure when btd itself authenticated the device with the stored key (encryption or authentication started by the device is no substitute), encryption is on, and the encryption key has 7 to 16 bytes (read again after every key refresh, before any further data). A key made with Secure Connections needs AES-CCM. Channels open and carry data only on a secure link; the one exception is SDP to a device that is not paired. When encryption goes off, data stops until the device has been authenticated again, for at most 10 s.
- **Failure.** A paired device that fails any of this is disconnected (reason 0x05). Its key is kept, clients get status 3, btd logs it, and after a rejected key DEVICE has flag 16.
- **Connectable** (page scan) only while a paired device exists or a pairing is open. Never discoverable. Calls from other addresses are rejected.

A keyboard that was reset or paired with another computer therefore stops connecting until the user removes it and pairs it again: Settings > Bluetooth, or `btctl remove ADDR` and `btctl pair ADDR` (`btctl devices` marks it "key rejected"). `btctl pair ADDR` alone also works; it replaces the key in place.

## Supervision

| Daemon | Started by | Condition |
|---|---|---|
| `btd` | init | `/dev/hci0` exists and no `bt=0` |
| `bthid` | runit (`/etc/service/bthid`) | no `bt=0` or `bthid=0`; it does not wait for `/dev/hci0` |
| `netctl watch --stamp` | runit (`/etc/service/netctl-watch`) | `/dev/netctl` exists |

init restarts `btd` after 1, 2, 4, 8 and 16 s and gives up after more than five exits that each came within 60 s of the start; exit status 127 (the program is missing) is not retried. Without runit (`svc=0`), or with a `down` file in a service directory, init starts and restarts that daemon in the same way. init's sweep of stray processes, which runs when the graphical login gives up, leaves these daemons alone. See [../userland/programs.md](../userland/programs.md).

## Code and tests

- [`lib/bt-host`](../../lib/bt-host): the host without I/O (HCI, L2CAP, pairing, the socket's frame format). Host tests: `cargo test -p bt-host --target <host triple>`.
- [`userland/btd`](../../userland/btd): `btd`, `btctl`, `bttest` and the `btd::client` library. [`userland/bthid`](../../userland/bthid): the HID host; its parser tests are `drivers/bthid-tests`.
- [`drivers/src/bt/`](../../drivers/src/bt): the Pi bring-up, `hcidev`, the Intel and MediaTek set-up; tests in `drivers/bt-tests`.
- [`ports/sysbus/src/bluez`](../../ports/sysbus/src/bluez): the `org.bluez` service.
- `bttest` and `blueztest` run in the `regress` suite on a scripted controller. QEMU has no Bluetooth controller, so the transports are tested on the hardware only.
