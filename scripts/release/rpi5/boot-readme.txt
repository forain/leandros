LeandrOS @VERSION@ for the Raspberry Pi 5 (source revision @REV@)

This is the boot partition of the SD card image. The Raspberry Pi 5 firmware
(in the board's EEPROM, which this image does not touch) reads config.txt,
loads kernel.img, initrd.cpio and the device tree from here, and the kernel
mounts the second partition (f2fs, label leandros-root) as its root.

Accounts of the live system: leandro / leandro and root / root. They work at
the screen and on the serial console (3-pin debug connector, 115200 8N1).
The ssh server does not accept these default passwords; set a password or
install a key first.

Files that are not built from the LeandrOS sources, with their sources,
versions and licences: THIRD-PARTY.md. Licence texts: licences/ here and
/lib/firmware/LICENCE.cypress on the root partition.
