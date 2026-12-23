#!/bin/sh
# build-in-alpine.sh <x86_64|aarch64> -- stage Alpine 3.24's libflatpak.so.0 and
# its DT_NEEDED closure (ostree, json-glib, libxmlb, libcurl, libarchive, gpgme,
# polkit client libs ...) for LeandrOS (cosmic-store links it). Same Alpine
# release and method as ports/gstreamer (same musl and GLib): mkfs overlays
# the closure; the image's own copy of a soname wins.
# Output: /out/<arch>.alpine/ (the image tree).
# Mounts: /src (this dir), /pkgs (the locked packages), /out, /leandros-libc.
ARCH="$1"
case "$ARCH" in
  aarch64|x86_64) ;;
  *) echo "usage: $0 <x86_64|aarch64>"; echo "=== rc=2 arch=$ARCH ==="; exit 2 ;;
esac
(
  set -e
  # The packages come from /pkgs (ports/alpine/<arch>.portlock, hashes checked on the host); there is no network here.
  [ "${ALPINE_REL:?}" = edge ] || grep -q "^${ALPINE_REL}\." /etc/alpine-release || { echo "want Alpine $ALPINE_REL"; exit 3; }
  if [ "$(uname -m)" = "$ARCH" ]; then
    R=""; APK="apk"
    command apk add --allow-untrusted --no-network --repositories-file /dev/null /pkgs/target/*.apk >/dev/null
    CC="cc"
  else
    R=$(mktemp -d /tmp/fp-root.XXXXXX)
    command apk add --allow-untrusted --no-network --repositories-file /dev/null /pkgs/cross/*.apk >/dev/null
    mkdir -p "$R/etc/apk/keys"; cp /usr/share/apk/keys/$ARCH/* "$R/etc/apk/keys/"
    APK="command apk --root $R --arch $ARCH"
    $APK add --allow-untrusted --no-network --repositories-file /dev/null --initdb --no-scripts /pkgs/target/*.apk >/dev/null
    CC="clang --target=$ARCH-alpine-linux-musl --sysroot=$R -fuse-ld=lld"
  fi
  FPV=$($APK info -e -v flatpak)
  echo "package: $FPV (alpine $(cat /etc/alpine-release))"
  W=$(mktemp -d /tmp/fp-work.XXXXXX); S=$W/stage; mkdir -p "$S/usr/lib"
  LIBFP=$(cd "$R/usr/lib" && ls libflatpak.so.0* | head -1)
  [ -n "$LIBFP" ] || { echo "libflatpak.so.0 not found in the flatpak packages"; exit 6; }
  cp -L "$R/usr/lib/$LIBFP" "$S/usr/lib/libflatpak.so.0"
  # The ostree CLI: the image's apk db is told it provides `ostree` (the closure ships
  # libostree from that package), so `apk add ostree` is a no-op there -- ship the binary
  # too, or the package would be claimed but its command missing.
  mkdir -p "$S/usr/bin"; cp -L "$R/usr/bin/ostree" "$S/usr/bin/ostree"
  # Same for the flatpak CLI (the closure names the flatpak package) and its sandbox
  # helper bwrap: the in-guest flatpaktest runs apps through the real bwrap, network-free.
  for b in flatpak bwrap xdg-dbus-proxy; do cp -L "$R/usr/bin/$b" "$S/usr/bin/$b"; done
  # flatpak run of a real app: the filtered session bus needs xdg-dbus-proxy, and the
  # document/host-command portal bridge in the sandbox is flatpak-session-helper.
  mkdir -p "$S/usr/lib/flatpak"; SH=$(find "$R/usr" -name flatpak-session-helper | head -1); echo "session-helper: ${SH#$R}"; cp -L "$SH" "$S/usr/lib/flatpak/flatpak-session-helper"
  # -- closure ------------------------------------------------------------------
  is_excluded() {
    case "$1" in
      libc.musl-*|ld-musl-*|libc.so) return 0 ;;
    esac
    [ "$1" = libflatpak.so.0 ] && return 0
    return 1
  }
  find_lib() {
    for d in "$R/usr/lib" "$R/lib"; do
      [ -e "$d/$1" ] && { echo "$d/$1"; return 0; }
    done
    return 1
  }
  needed_of() { readelf -d "$1" 2>/dev/null | sed -n 's/.*(NEEDED).*Shared library: \[\(.*\)\].*/\1/p'; }
  { needed_of "$S/usr/lib/libflatpak.so.0"; needed_of "$S/usr/bin/ostree"; needed_of "$S/usr/bin/flatpak"; needed_of "$S/usr/bin/bwrap"; needed_of "$S/usr/bin/xdg-dbus-proxy"; needed_of "$S/usr/lib/flatpak/flatpak-session-helper"; echo libflatpak.so.0; } > $W/queue
  : > $W/seen; : > "$S/CLOSURE.txt"; : > $W/missing
  while [ -s $W/queue ]; do
    sort -u $W/queue > $W/q2; : > $W/queue
    for so in $(cat $W/q2); do
      grep -qx "$so" $W/seen && continue
      echo "$so" >> $W/seen
      if is_excluded "$so"; then echo "skip   $so" >> "$S/CLOSURE.txt"; continue; fi
      src=$(find_lib "$so") || { echo "$so" >> $W/missing; echo "MISSING $so" >> "$S/CLOSURE.txt"; continue; }
      cp -L "$src" "$S/usr/lib/$so"
      real=$(cd "$(dirname "$src")" && readlink -f "$src")
      echo "alpine $so  <- ${real#$R} ($($APK info -W "${real#$R}" 2>/dev/null | awk '{print $NF}'))" >> "$S/CLOSURE.txt"
      needed_of "$real" >> $W/queue
    done
  done
  if [ -s $W/missing ]; then echo "unresolved DT_NEEDED:"; cat $W/missing; exit 4; fi
  readelf --dyn-syms -W "$R/lib/ld-musl-$ARCH.so.1" | grep -qw __stack_chk_guard || { echo "libc does not export __stack_chk_guard"; exit 5; }
  find "$S" -type f | while read -r f; do if file -b "$f" | grep -q '^ELF'; then echo "$f"; fi; done > $W/all-elves
  # -- unresolved-symbol audit (same method as ports/gstreamer) ----------------------
  if [ -f /leandros-libc/libc.so ]; then
    { echo /leandros-libc/libc.so; cat $W/all-elves; } > $W/deflibs
    for f in $(cat $W/deflibs); do
      readelf --dyn-syms -W "$f" | awk '$7!="UND" && $8!="" {sub(/@.*/,"",$8); print $8}'
    done | sort -u > $W/defined
    for f in $(cat $W/all-elves); do
      readelf --dyn-syms -W "$f" | awk '$7=="UND" && $5!="WEAK" && $8!="" {sub(/@.*/,"",$8); print $8}' | sort -u \
        | comm -23 - $W/defined | sed "s|^|${f#$S}: |"
    done > "$S/SYMCHECK.txt"
    echo "unresolved strong symbols: $(wc -l < "$S/SYMCHECK.txt")"; head -60 "$S/SYMCHECK.txt"
  else
    echo "no /leandros-libc/libc.so mounted; symbol audit skipped" > "$S/SYMCHECK.txt"
  fi
  echo "$FPV alpine-$ALPINE_REL" > "$S/LIBFLATPAK-VERSION"
  echo "== staged size =="; du -sh "$S"
  rm -rf "/out/$ARCH.alpine"; mkdir -p "/out/$ARCH.alpine"
  cp -a "$S/." "/out/$ARCH.alpine/"
)
echo "=== rc=$? arch=$ARCH ==="
