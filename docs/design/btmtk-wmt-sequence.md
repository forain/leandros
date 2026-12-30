# MediaTek MT7921K Bluetooth (USB 0e8d:0608): observed set-up sequence

> **Record.** What the controller was seen to do; the driver `drivers/src/bt/btmtk.rs` was built from it. The driver and its options are described in [Bluetooth](../servers/bluetooth.md#e-laptop-transport-btusb-and-the-intel-8265).

This page summarises what the controller of a desktop PC shows when its
Bluetooth driver is unbound and bound again (btmon HCI capture, xHCI URB lengths, and read-only
vendor register reads / one replayed patch-status query from user space).
No firmware bytes, device addresses or serials are recorded here. The driver is
`drivers/src/bt/btmtk.rs`, written from this behaviour only.

Host-side notes: usbmon is not built into the desktop kernel, so the data stage
of control transfers was reconstructed from btmon (HCI level) and verified by
replaying single requests through usbfs.

## Sequence

| # | Direction | What |
|---|-----------|------|
| 1 | EP0 vendor IN `C0/63`, wValue = reg>>16, wIndex = reg&0xffff, 4 bytes | reg `0x70010200` -> `0x00007961` (chip), `0x80021004` -> `0x00008a01` (ROM/fw version), `0x70010020` -> `0x00000018` (flavour) |
| 2 | file | `BT_RAM_CODE_MT7961_1_2_hdr.bin` = `_1` + (`a` if flavour bit 7) + `_` + (version & 0xff) + 1 |
| 3 | HCI cmd `fc6f` (EP0 class request), params `01 01 36 00 00` + 53 bytes | WMT patch download, flag 0, section map (bytes 11..64 of a 64-byte map entry at 0x60 + 64*i of the patch, entries whose type & 0xffff == 2); one per binary section (two on this patch) |
| 4 | EP0 vendor IN `C0/01`, wValue `0x30`, 64 bytes | WMT answer, returned as an HCI event: `e4 05 02 01 01 00 02` (status 2 = section already in the chip; empty until the answer is ready) |
| 5 | (not observed: the chip already held the patch) | status 0: the section bytes follow as 250-byte WMT op 1 commands, flag 1 first / 2 / 3 last, each answered; written from the documented protocol, untested on hardware |
| 6 | ~120 ms | gap before function control |
| 7 | `fc6f` `01 06 02 00 00 01` | WMT function control, BT on; answer `e4 05 02 06 01 00 00` |
| 8 | HCI `fd98` params `08 01` | Command Complete, status 0 (purpose undocumented) |
| 9 | standard HCI | Reset, Read Local Features/Version/..., then AOSP/vendor extension probes |

Total set-up on the desktop with the patch already in the chip: about 170 ms.
Interface layout is the generic one (E0/01/01: interrupt IN, bulk IN/OUT), so
`xhci::btusb` already binds it; the answer path in step 4 is the only
MediaTek-specific transfer type.

## Licence

The patch comes from linux-firmware (redistributable), via Alpine's
`linux-firmware-mediatek`, pinned in `ports/alpine/firmware.lock`; nothing is
committed. Linux's btmtk/btusb MediaTek code is GPL-2.0-only and was not copied.
