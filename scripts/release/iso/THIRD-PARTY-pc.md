# Third-party files in the PC release image

`leandros-<version>-pc-x86_64.iso`, built by `scripts/release/pc-iso.sh`. Listed here is what the image carries that
is neither built from the LeandrOS sources nor part of an Alpine package with its own licence record. The repository
holds none of these files: each comes from a public source and is checked against a sha256 pin before it goes into the
image. `scripts/release/iso/check-content.py` compares the lists for `/lib/firmware` and the fonts with every image it
is given, by name and sha256: a file there that is not listed stops the build.

## Boot files (ISO 9660 file system and ESP)

Limine 11.4.1, <https://github.com/limine-bootloader/limine>, tag `v11.4.1-binary`, BSD-2-Clause; the text is in the
image as `/licenses/limine.txt`. Pins: `scripts/release/iso/limine-11.4.1.sha256`.

| File in the image | What |
|---|---|
| `EFI/BOOT/BOOTX64.EFI` | UEFI boot loader |
| `limine-bios.sys`, `boot/limine-bios-cd.bin`, partition 3 and the code in the first sector | BIOS boot loader |

## Root volume, `/lib/firmware`

Taken from Alpine's `linux-firmware-*` packages 20261124-r2; when Alpine no longer serves that version the same bytes
come from the URLs below (`scripts/alpine_firmware.py`, pins in `ports/alpine/firmware.lock`). The devices load these
files; no LeandrOS program is linked with them. The licence texts are beside them in `/lib/firmware`.

What the licences ask, in short (the texts decide):

- Intel (`LICENCE.iwlwifi_firmware`, `LICENCE.ibt_firmware`, `LICENSE.i915`): redistribution in binary form without
  modification, with the copyright notice and the disclaimer; no reverse engineering.
- MediaTek (`LICENCE.mediatek`): redistribution for use with devices that contain MediaTek chips, not as part of the
  kernel or in a form that would put the files under the GPL.
- Realtek (`LICENSE.r8169`): distribution with the copyright notice.

| File in the image | What | Source URL | sha256 | Licence |
|---|---|---|---|---|
| `/lib/firmware/iwlwifi-8265-36.ucode` | Wi-Fi firmware, Intel 8265 | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/intel/iwlwifi/iwlwifi-8265-36.ucode?h=20261124 | `1336afcd028ed094d1fe33893c84c273bb5711be52970040344a75a12f276d56` | `LICENCE.iwlwifi_firmware` |
| `/lib/firmware/intel/ibt-12-16.sfi` | Bluetooth firmware, Intel 8265 | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/intel/ibt-12-16.sfi?h=20261124 | `75b8b8cc10abd616a96066bce9ce62be80ebc293d6a4e9a0a11c3ecc5d3ca373` | `LICENCE.ibt_firmware` |
| `/lib/firmware/intel/ibt-12-16.ddc` | Bluetooth firmware, Intel 8265 | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/intel/ibt-12-16.ddc?h=20261124 | `3ca252ad20e8f76d6d906536bf9e5abe6654c657183584a48e90a0dcf40ac4d5` | `LICENCE.ibt_firmware` |
| `/lib/firmware/mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin` | Bluetooth firmware, MT7921 | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin?h=20261124 | `7a440a0f7404c73a2f03d8cc0475ac9f7fdc931b494dce37705e7d578153dbae` | `LICENCE.mediatek` |
| `/lib/firmware/mediatek/BT_RAM_CODE_MT7961_1a_2_hdr.bin` | Bluetooth firmware, MT7921 | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/mediatek/BT_RAM_CODE_MT7961_1a_2_hdr.bin?h=20261124 | `671d18fd594a73bc4747c1922b17271878c8bb26fa8fd122238e797d52e337e9` | `LICENCE.mediatek` |
| `/lib/firmware/i915/kbl_dmc_ver1_04.bin` | Display microcontroller, Gen9 graphics | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/i915/kbl_dmc_ver1_04.bin?h=20261124 | `2cde41c3e5ad181423bcc3e98ff9c49f743c88f18646af4d0b3c3a9664b831a1` | `LICENSE.i915` |
| `/lib/firmware/rtl_nic/rtl8168d-1.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168d-1.fw?h=20261124 | `ded779f55b3fc5bb8576b2d2b6c724581c72160b3c2f88e33b42dc6c2c4e70b0` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168d-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168d-2.fw?h=20261124 | `35dd68c01a7b24f6e554bd2c0b9cf57cf962a826651f66e75ffcea37cf2c3bb9` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168e-1.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168e-1.fw?h=20261124 | `c38d6818a99336c8e43883bbc136f9fab3b1b470ec0e86c61bf5dac617fe94bd` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168e-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168e-2.fw?h=20261124 | `0a489929b270df1533645a75d55ff357fd66e42057aa4e198ab738930de39386` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168e-3.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168e-3.fw?h=20261124 | `1287fdd82ff2f60d75c9970c108b49cfd11456ad3fe29c9666b8539a35777dbf` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168f-1.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168f-1.fw?h=20261124 | `ed3794c651d38b807168c7c49431bb8036922b16766588c520a20287f277615d` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168f-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168f-2.fw?h=20261124 | `5586b2093502f7dec762f23091fa90d6d8731e7d873509072ce2eae23ab8ee99` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8411-1.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8411-1.fw?h=20261124 | `e66a3183787c80987e1e36c9f7d4b2c3cd5d976640b83f462702f914febc4b38` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8411-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8411-2.fw?h=20261124 | `80dbdacba4d5dfee46b6c2b4e433f6f2eeb756d29ad46bf2362ba20c8ec594b1` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168g-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168g-2.fw?h=20261124 | `f878ec719f78e0b104bc73362a9862611858bec893f58a1b3b289a0a57d71d25` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168g-3.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168g-3.fw?h=20261124 | `e4d5e62b0a5a097af34c7aa3c55f634fd5be2c232e02c6b983ebd7e699cb27e9` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168h-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168h-2.fw?h=20261124 | `0b4beab008e308f28296c13188ee23edfeff7d865e398a7ade170495c8cec7e6` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8168fp-3.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8168fp-3.fw?h=20261124 | `c526c06aa0ab8d9b57ba2b730bb1e40a1c3513f8591e238dceb2e0f45210ed27` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8105e-1.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8105e-1.fw?h=20261124 | `03f7ee92f1a7c1723ac7a7447ae006930c9bb07e1d77c3d12bc70cc0d855bb00` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8402-1.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8402-1.fw?h=20261124 | `a14adee93b7c7ecc738137d910334761ecf9c64d3addeccbd024a2f902f7f808` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8106e-1.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8106e-1.fw?h=20261124 | `b249074519d87ff8bde17185894333c993f25f747f221305cf69a5d7b4519674` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8106e-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8106e-2.fw?h=20261124 | `ba4f7ed4bac4768810ba8a6c118457f5912f61a0380aa4fb322093caf52de0ef` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8107e-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8107e-2.fw?h=20261124 | `edc3a14a76852c411c4af5514dae5d55be37873f56a7563f80db7a76f2dc1ba7` | `LICENSE.r8169` |
| `/lib/firmware/rtl_nic/rtl8125b-2.fw` | PHY settings, Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtl_nic/rtl8125b-2.fw?h=20261124 | `529bf1c25c97ff52b401090d00ff89cc22351012336e5a0c9662728a3ee909ef` | `LICENSE.r8169` |
| `/lib/firmware/mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin` | Wi-Fi firmware, MT7921 | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin?h=20261124 | `a276c06c2b772adb50b86639d33c82824ff4c21d617feb78caea74c040b873f6` | `LICENCE.mediatek` |
| `/lib/firmware/mediatek/WIFI_RAM_CODE_MT7961_1.bin` | Wi-Fi firmware, MT7921 | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/mediatek/WIFI_RAM_CODE_MT7961_1.bin?h=20261124 | `b94217a951518a9c14095765f367bc5dd7698f2dc033941d6f18fc2ebd6a2ab9` | `LICENCE.mediatek` |
| `/lib/firmware/LICENCE.ibt_firmware` | Licence text: Intel Bluetooth | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENCE.ibt_firmware?h=20261124 | `5181b0b51efc79d5acb2c9bb92042878fdbad97a92114d4ab5e32e2b5b52fce4` | (text) |
| `/lib/firmware/LICENCE.iwlwifi_firmware` | Licence text: Intel Wi-Fi | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENCE.iwlwifi_firmware?h=20261124 | `16d5040c7cf851fc693b7542e20870935b99802533ea1bfd231c377a2305e5c5` | (text) |
| `/lib/firmware/LICENCE.mediatek` | Licence text: MediaTek Wi-Fi and Bluetooth | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENCE.mediatek?h=20261124 | `a90d3f66704d85889945fec5525ea77622549da83aced1aac99828383f8f1805` | (text) |
| `/lib/firmware/LICENCE.rtlwifi_firmware.txt` | Licence text staged with the others; covers no file of this image | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENCE.rtlwifi_firmware.txt?h=20261124 | `a61351665b4f264f6c631364f85b907d8f8f41f8b369533ef4021765f9f3b62e` | (text) |
| `/lib/firmware/LICENSE.i915` | Licence text: Intel graphics | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENSE.i915?h=20261124 | `8542aeabf2761935122d693561e16766ce1bcc2b0d003204f9040b7d6d929f2e` | (text) |
| `/lib/firmware/LICENSE.r8169` | Licence text: Realtek Ethernet | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENSE.r8169?h=20261124 | `f9689ba2640d61e7b4527ad84cbfa6a9f0ec11484e2c9f6b5500197e22c27ecd` | (text) |
| `/lib/firmware/WHENCE` | linux-firmware's list of origins and licences | https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/WHENCE?h=20261124 | `783450053f1668b80783e50dc84ddc1dc17379ee80cd3e7f55e8f77d5359cfdc` | (text) |

## Root volume, `/usr/share/fonts`

Open Sans and Noto Sans Mono, both under the SIL Open Font License 1.1 (redistribution with the licence text, not sold
alone, no renamed copies under the reserved names); the texts are the `LICENSE` files. Pins: `FONTS` in
`scripts/release/inputs.sh`. The older Open Sans 1.10 is under the Apache License 2.0 and does not belong beside this text.

| File | What | Source | sha256 | Licence |
|---|---|---|---|---|
| `/usr/share/fonts/open-sans/OpenSans-Regular.ttf` | OpenSans-Regular | https://raw.githubusercontent.com/googlefonts/opensans/6cbc400d4855abee59d85c4ed871d510399bce7b/fonts/ttf/OpenSans-Regular.ttf | `c53aceea2dcf5b4098099c0c4d0a061d17e178a049317b42a422b1a9f7f8eb59` | OFL-1.1 |
| `/usr/share/fonts/open-sans/OpenSans-Bold.ttf` | OpenSans-Bold | https://raw.githubusercontent.com/googlefonts/opensans/6cbc400d4855abee59d85c4ed871d510399bce7b/fonts/ttf/OpenSans-Bold.ttf | `27da758f4dcac9a65abe914c13b463b42982b9909bc65713424099f4810bd1e6` | OFL-1.1 |
| `/usr/share/fonts/open-sans/OpenSans-Semibold.ttf` | OpenSans-Semibold | https://raw.githubusercontent.com/googlefonts/opensans/6cbc400d4855abee59d85c4ed871d510399bce7b/fonts/ttf/OpenSans-SemiBold.ttf | `4a413711684a9dd564ef0f1c10cb62b5d9f7eb6df2cff962f5341a6ecd5f64ae` | OFL-1.1 |
| `/usr/share/fonts/open-sans/LICENSE` | Licence text | https://raw.githubusercontent.com/googlefonts/opensans/6cbc400d4855abee59d85c4ed871d510399bce7b/OFL.txt | `01cd5ffb3a528c219a86e49a814c6c53bd8a69b9a3c305dd237074ba1c811af7` | (text) |
| `/usr/share/fonts/noto/NotoSansMono-Regular.ttf` | NotoSansMono-Regular | https://raw.githubusercontent.com/notofonts/notofonts.github.io/e0ddd89f2ace818daaa29029b6f19374b8ce4d77/fonts/NotoSansMono/hinted/ttf/NotoSansMono-Regular.ttf | `db4d43374dcaf3d613296f6305c98b6c6a6a479fafa0c59fc4b5f3d3fafbf7d0` | OFL-1.1 |
| `/usr/share/fonts/noto/NotoSansMono-Bold.ttf` | NotoSansMono-Bold | https://raw.githubusercontent.com/notofonts/notofonts.github.io/e0ddd89f2ace818daaa29029b6f19374b8ce4d77/fonts/NotoSansMono/hinted/ttf/NotoSansMono-Bold.ttf | `036922e0b16d008fec7ced395a26c8bc6b110cc15cdb8b7757c433ff1864959b` | OFL-1.1 |
| `/usr/share/fonts/noto/LICENSE` | Licence text | https://raw.githubusercontent.com/notofonts/notofonts.github.io/e0ddd89f2ace818daaa29029b6f19374b8ce4d77/fonts/LICENSE | `f2095b08bed08b23a6fe26112fcd679a2bee3f002eef077eb05d215ed1051bd8` | (text) |

## Left out

- NVIDIA's GSP firmware (`/lib/firmware/nvidia/*`): it is taken out of NVIDIA's driver installer. The release kernel
  has no NVIDIA driver; both stay out until work on NVIDIA support goes on.
- DOOM's data files and SoundFont, arcade ROMs: not for redistribution, or not needed.
