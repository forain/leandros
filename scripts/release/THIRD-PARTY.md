# Third-party files in the release images

Files in a released image that are not built from the LeandrOS sources and are not part of an Alpine package
with its own licence record. Each is fetched from a public source at a fixed revision and checked against a
sha256 pin before it goes into an image; the repository holds none of them. One section per image; a section
lists every such file of that image, and a file that is not listed is not shipped.

## Raspberry Pi 5 image

`leandros-<version>-rpi5-sdcard-desktop.img.xz`, `leandros-<version>-rpi5-sdcard-text.img.xz` and
`leandros-<version>-rpi5-usb-installer.img.xz`, built by `scripts/release/rpi5-image.sh`. All three hold every file listed
here. Pins:
`scripts/release/rpi5/boot-files.lock` (boot partition) and `ports/alpine/firmware.lock` (root partition).
`scripts/release/rpi5/image-test.sh` fails when a pin and this list differ.

### Boot partition (FAT, `RPI5BOOT`)

Source: <https://github.com/raspberrypi/firmware>, commit `88a0ae8876e800801ee5c27624138b3d02a21c63` (2026-10-21).
Its README says: "The dtbs, overlays and associated README are built from Linux kernel sources, released
under the GPL (see `boot/COPYING.linux`)". The kernel sources they were built from:
<https://github.com/raspberrypi/linux>, commit `7bc8e3ebb16d7287ad155d8d33c01c04dda1ee3d` (6.18.58, named in
`extra/git_hash` of the firmware commit); the device tree sources are below `arch/arm64/boot/dts/broadcom/`
and `arch/arm/boot/dts/overlays/` there. Every release carries that source as
`leandros-<version>-rpi5-device-tree-source.tar.xz`; `scripts/release/rpi5/dts-source.sh` makes the archive and checks
that it builds the three files byte for byte.

| File in the image | What | Source URL | sha256 | Licence |
|---|---|---|---|---|
| `bcm2712-rpi-5-b.dtb` | Device tree of the Raspberry Pi 5 | https://raw.githubusercontent.com/raspberrypi/firmware/88a0ae8876e800801ee5c27624138b3d02a21c63/boot/bcm2712-rpi-5-b.dtb | `03ce4742452ad52e3e8ec2259a0c705b496970e2b75e6e0b4e5446475ea1b926` | GPL-2.0-only |
| `overlays/overlay_map.dtb` | Table the firmware uses to pick the overlay for the chip revision | https://raw.githubusercontent.com/raspberrypi/firmware/88a0ae8876e800801ee5c27624138b3d02a21c63/boot/overlays/overlay_map.dtb | `2d4617de880e377a6a63ee1a642ec69b22700ed1b74d0e89bc5e7653b333121a` | GPL-2.0-only |
| `overlays/bcm2712d0.dtbo` | Overlay for the BCM2712 D0 revision | https://raw.githubusercontent.com/raspberrypi/firmware/88a0ae8876e800801ee5c27624138b3d02a21c63/boot/overlays/bcm2712d0.dtbo | `b73210c9256ff4b4963365f9acc49c0f7449f17eeddf21355e23dd011da899ec` | GPL-2.0-only |
| `licences/COPYING.linux` | Licence text for the three files above | https://raw.githubusercontent.com/raspberrypi/firmware/88a0ae8876e800801ee5c27624138b3d02a21c63/boot/COPYING.linux | `af8067302947c01fd9eee72befa54c7e3ef8a48fecde7fd71277f2290b2bf0f7` | (the GPL-2.0 text) |

Not shipped: `start4.elf`, `fixup4.dat` and `bootcode.bin` (Broadcom firmware under `boot/LICENCE.broadcom`). A
Raspberry Pi 5 does not read them: its firmware is in the board's EEPROM ("Instead of loading `start.elf`,
the firmware loads the Linux kernel", Raspberry Pi documentation, boot flow, "Differences on Raspberry Pi 5").
The EEPROM is not touched and no EEPROM update file is in the image. `kernel.img`, `initrd.cpio`,
`config.txt`, `cmdline.txt` and `README.txt` are LeandrOS's own.

### Root partition, `/lib/firmware` (Wi-Fi and Bluetooth of the CYW43455)

Taken from Alpine's packages `linux-firmware-brcm` and `linux-firmware-cypress` 20261124-r2, which carry the
files of the two Raspberry Pi repositories below; when Alpine no longer serves that package version the same
bytes come from these URLs (`scripts/alpine_firmware.py`). The chip loads them; no LeandrOS program is linked
with them.

| File in the image | What | Source URL | sha256 | Licence |
|---|---|---|---|---|
| `/lib/firmware/brcm/cyw43455-sdio.bin` | Wi-Fi firmware | https://raw.githubusercontent.com/RPi-Distro/firmware-nonfree/323b1ec66b69c7b8f0f5cfa47e282d085b2e129e/debian/added-firmware/cypress/cyfmac43455-sdio-standard.bin | `d608f866582519c0a28d86db43040f4f1b98dd1d153e72e9752586546b4a36c3` | Cypress binary licence ("binary-redist-Cypress" in the source repository's `debian/copyright`): distribution in object code form, solely for use with Cypress integrated circuit products; text shipped as `/lib/firmware/LICENCE.cypress` |
| `/lib/firmware/brcm/cyw43455-sdio.clm_blob` | Wi-Fi regulatory data (CLM) | https://raw.githubusercontent.com/RPi-Distro/firmware-nonfree/323b1ec66b69c7b8f0f5cfa47e282d085b2e129e/debian/added-firmware/cypress/cyfmac43455-sdio.clm_blob | `9823842cae9fb9a5dd1e5fb31f595516ec7deee341354bef30bb3026eee29cc1` | as above |
| `/lib/firmware/brcm/brcmfmac43455-sdio.raspberrypi,5-model-b.txt` | Wi-Fi board settings (NVRAM, a text file) | https://raw.githubusercontent.com/RPi-Distro/firmware-nonfree/323b1ec66b69c7b8f0f5cfa47e282d085b2e129e/debian/added-firmware/brcm/brcmfmac43455-sdio.txt | `ca709be81a78bdb6932936374f39943acbd7af07fae6151011127599a3ce9e3d` | as above by the rule `debian/added-firmware/*/*43455*` of `debian/copyright`; the same file gives GPL-2.0 for the per-board NVRAM files that come from upstream linux-firmware |
| `/lib/firmware/brcm/BCM4345C0.hcd` | Bluetooth patch | https://raw.githubusercontent.com/RPi-Distro/bluez-firmware/924fde7d1f0613d796e4512ac44ac33e4b91c4e3/debian/firmware/broadcom/BCM4345C0.hcd | `51c45e77ddad91a19e96dc8fb75295b2087c279940df2634b23baf71b6dea42c` | Cypress Wireless Connectivity Devices Driver End User Licence Agreement (`debian/copyright` of RPi-Distro/bluez-firmware, rule `debian/firmware/broadcom/*`): the same text |
| `/lib/firmware/LICENCE.cypress` | Licence text for the four files above | https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENCE.cypress | `ae0db6cc4db33941148df0f67de53e76a77b1b5a46b3165edb7040aa2750015f` | (the licence text) |
| `/lib/firmware/LICENCE.broadcom_bcm43xx` | Licence text that linux-firmware's list names for the Broadcom names of this chip family; staged with the files, covers none beyond them | https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/LICENSES/LICENCE.broadcom_bcm43xx | `b16056fc91b82a0e3e8de8f86c2dac98201aa9dc3cbd33e8d38f1b087fcec30d` | (the licence text) |
| `/lib/firmware/WHENCE` | linux-firmware's list of origins and licences | https://gitlab.com/kernel-firmware/linux-firmware/-/raw/20261124/WHENCE | `783450053f1668b80783e50dc84ddc1dc17379ee80cd3e7f55e8f77d5359cfdc` | (a list) |

Sources: <https://github.com/RPi-Distro/firmware-nonfree> commit `323b1ec66b69c7b8f0f5cfa47e282d085b2e129e`
and <https://github.com/RPi-Distro/bluez-firmware> commit `924fde7d1f0613d796e4512ac44ac33e4b91c4e3`.

The licence allows distribution only for use with the chip maker's products; the image is for the
Raspberry Pi 5, whose radio is that chip. Whoever passes the image on must keep the licence text with it.
