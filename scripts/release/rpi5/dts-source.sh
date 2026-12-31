#!/usr/bin/env bash
# The source of the device tree files that the Raspberry Pi 5 images carry (GPL-2.0-only), as an archive for the
# release that has those images.
#
# Usage: dts-source.sh <version> <out dir>
#   writes <out dir>/leandros-<version>-rpi5-device-tree-source.tar.xz and its .sha256
#
# boot-files.lock names the commit of github.com/raspberrypi/linux the files were built from. That commit is fetched
# (its id covers the content) and the sources, every file they include, the makefiles and the licence texts are taken
# from it. The archive's own build.sh then builds the files from nothing but the archive, and each must be byte for
# byte the pinned file; else the script stops. The same input gives the same archive.
# Needs: git, a C preprocessor (cc -E), dtc, GNU tar, xz.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VERSION="${1:?usage: dts-source.sh <version> <out dir>}"
OUT="${2:?usage: dts-source.sh <version> <out dir>}"
LOCK="$HERE/boot-files.lock"
REPO=https://github.com/raspberrypi/linux.git
die() { echo "dts-source: $*" >&2; exit 1; }
[[ "$VERSION" =~ ^[0-9A-Za-z.+-]+$ ]] || die "bad version $VERSION"

commit="$(sed -nE 's|^#.*raspberrypi/linux commit ([0-9a-f]{40}) .*|\1|p' "$LOCK")"
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || die "$LOCK does not name exactly one commit of raspberrypi/linux"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
name="leandros-$VERSION-rpi5-device-tree-source"
src="$work/linux" tree="$work/$name"
mkdir -p "$src" "$tree" "$OUT"

g() { git -C "$src" -c advice.detachedHead=false "$@"; }
g init -q
g sparse-checkout set --no-cone /COPYING /LICENSES/ /include/ /arch/arm64/boot/dts/broadcom/ \
    /arch/arm/boot/dts/broadcom/ /arch/arm/boot/dts/overlays/ /scripts/Makefile.dtbs /scripts/Makefile.lib
for try in 1 2 3; do
    if g fetch -q --depth 1 --filter=blob:none "$REPO" "$commit"; then break; fi
    [[ $try -lt 3 ]] || die "cannot fetch $commit of $REPO"
    sleep $((try * 10))
done
[[ "$(g rev-parse FETCH_HEAD)" == "$commit" ]] || die "$REPO gave another commit than $commit"
g remote add origin "$REPO"
g config remote.origin.promisor true
g config remote.origin.partialclonefilter blob:none
g checkout -q "$commit"
time="$(g show -s --format=%ct "$commit")"

# <file in the images> <its source>
cat > "$tree/files.txt" <<'LIST'
bcm2712-rpi-5-b.dtb arch/arm64/boot/dts/broadcom/bcm2712-rpi-5-b.dts
overlays/overlay_map.dtb arch/arm/boot/dts/overlays/overlay_map.dts
overlays/bcm2712d0.dtbo arch/arm/boot/dts/overlays/bcm2712d0-overlay.dts
LIST

cat > "$tree/build.sh" <<'BUILD'
#!/bin/sh
# build.sh [<out dir>]: builds the files of files.txt from this folder, as the kernel's `make dtbs` does.
# Needs a C preprocessor (cc -E) and the device tree compiler (dtc).
set -eu
cd "$(dirname "$0")"
out="${1:-out}"
while read -r file src; do
    mkdir -p "$out/$(dirname "$file")"
    "${CC:-cc}" -E -nostdinc -undef -D__DTS__ -x assembler-with-cpp -I include -o "$out/$file.tmp" "$src"
    dtc -q -@ -H epapr -I dts -O dtb -b 0 -i "$(dirname "$src")" -o "$out/$file" "$out/$file.tmp"
    rm "$out/$file.tmp"
done < files.txt
BUILD
chmod 755 "$tree/build.sh"

cat > "$tree/README.txt" <<README
Source of the device tree files in the Raspberry Pi 5 images of LeandrOS $VERSION

  files.txt   the files as they are named on the boot partition, and the source of each
  build.sh    builds them: sh build.sh [<out dir>]   (needs cc and dtc)

Everything else in this folder is an unchanged part of the Linux kernel of Raspberry Pi,
https://github.com/raspberrypi/linux, commit
$commit
LeandrOS ships the files as Raspberry Pi built them. build.sh gives the same files, byte for byte.

Licence: GPL-2.0-only for the three files; see COPYING, LICENSES/ and the first lines of each source file.
README

# the sources and what they include, then the makefiles that build them in the kernel tree, then the licence texts
while read -r _ dts; do
    ( cd "$src" && "${CC:-cc}" -E -nostdinc -undef -D__DTS__ -x assembler-with-cpp -I include -M -MT x "$dts" ) \
        | tr ' \\' '\n\n' | sed -e '/^$/d' -e '/^x:$/d'
done < "$tree/files.txt" > "$work/list"
printf '%s\n' COPYING arch/arm64/boot/dts/broadcom/Makefile arch/arm/boot/dts/overlays/Makefile \
    scripts/Makefile.dtbs scripts/Makefile.lib >> "$work/list"
( cd "$src" && find LICENSES -type f ) >> "$work/list"
sort -u "$work/list" | while read -r f; do
    [[ -f "$src/$f" && ! -L "$src/$f" && "$f" != /* && "$f" != *..* ]] || die "$f is not a plain file of the commit"
    install -D -m 644 "$src/$f" "$tree/$f"
done

sh "$tree/build.sh" "$work/built"
n=0
while read -r file _; do
    pin="$(awk -v f="$file" '$1 !~ /^#/ && $2 == f { print $1 }' "$LOCK")"
    got="$(sha256sum "$work/built/$file" | cut -d' ' -f1)"
    [[ -n "$pin" && "$got" == "$pin" ]] || die "$file built from the source is $got, the images carry ${pin:-no such file}"
    n=$((n + 1))
done < "$tree/files.txt"
# every device tree file of the images has its source here
pinned="$(awk '$1 !~ /^#/ && $2 ~ /\.dtbo?$/' "$LOCK" | wc -l)"
[[ $n -eq $pinned ]] || die "$LOCK has $pinned device tree files, the archive has the source of $n"

archive="$OUT/$name.tar.xz"
tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mode='u=rwX,go=rX' --mtime="@$time" \
    --format=ustar -cf - "$name" | xz -9 -T1 > "$archive.part"
mv "$archive.part" "$archive"
( cd "$OUT" && sha256sum "$name.tar.xz" > "$name.tar.xz.sha256" )
echo "dts-source: $archive: source of $n files at commit $commit, builds the shipped files"
