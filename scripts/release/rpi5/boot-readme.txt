LeandrOS @VERSION@ for the Raspberry Pi 5 (source revision @REV@)

[sd-desktop] SD card image with the desktop: an installed system.
[sd-text] SD card image without a desktop: an installed system that ends at a text login.
[usb] USB image: the desktop runs from this stick, and the installer puts LeandrOS on
[usb] the SD card or on another disk. The stick itself is never written.

This is the boot partition. The Raspberry Pi 5 firmware (in the board's EEPROM,
which this image does not touch) reads config.txt, loads kernel.img, initrd.cpio
and the device tree from here, and the kernel mounts the second partition
(f2fs, label leandros-root) as its root.

[sd-desktop sd-text] Accounts: leandro / leandro and root / root. They work at the screen and on the
[sd-desktop sd-text] serial console (3-pin debug connector, 115200 8N1). The ssh server does not
[sd-desktop sd-text] accept these published passwords.
[sd-desktop] Set your own ones in a terminal: passwd, and for root: sudo passwd root
[sd-text] The first login asks for a new password. For root: sudo passwd root
[usb] Accounts: the live session logs in as leandro without a password, root is locked,
[usb] and nobody can come in over the network. The installer asks for your own account.
[sd-text]
[sd-text] Network: Ethernet starts by itself. Wi-Fi: netctl scan, netctl connect NAME.
[sd-text] Programs: apk add <package>. A desktop on this card: use the desktop image instead;
[sd-text] some of its files come with that image and not from a package.

Files that are not built from the LeandrOS sources, with their sources,
versions and licences: THIRD-PARTY.md. Licence texts: licences/ here and
/lib/firmware/LICENCE.cypress on the root partition.
