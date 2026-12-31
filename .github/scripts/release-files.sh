#!/usr/bin/env bash
# release-files.sh, sourced: the files of a release. Reads VERSION; call `release_files <dir>`:
#   pc        the PC image, .iso as it is or .iso.xz when the plain file is too large for a release; exactly one
#   pi_usb, pi_text, pi_desktop   the Raspberry Pi 5 images
#   images    all four, in the order the release shows them
#   pi_source the source of the device tree files in the Raspberry Pi 5 images (scripts/release/rpi5/dts-source.sh)
#   assets    the images and the source: everything that has a .sha256 of its own
# shellcheck disable=SC2034
release_files() {
    local dir="$1" iso="leandros-$VERSION-pc-x86_64.iso" f
    pc="$iso"
    if [[ -f "$dir/$iso" && -f "$dir/$iso.xz" ]]; then
        echo "::error title=Two PC images::$iso and $iso.xz are both there; a release carries one of them."; return 1
    fi
    if [[ -f "$dir/$iso.xz" ]]; then pc="$iso.xz"; fi
    pi_usb="leandros-$VERSION-rpi5-usb-installer.img.xz"
    pi_text="leandros-$VERSION-rpi5-sdcard-text.img.xz"
    pi_desktop="leandros-$VERSION-rpi5-sdcard-desktop.img.xz"
    images=("$pc" "$pi_usb" "$pi_text" "$pi_desktop")
    pi_source="leandros-$VERSION-rpi5-device-tree-source.tar.xz"
    assets=("${images[@]}" "$pi_source")
    for f in "${assets[@]}"; do
        [[ -f "$dir/$f" && -f "$dir/$f.sha256" ]] || { echo "::error title=Missing file::$f or its .sha256 did not arrive from the build job."; return 1; }
    done
}
