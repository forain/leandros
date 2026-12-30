#!/usr/bin/env bash
# inputs.sh <x86_64|aarch64>  -- on a checkout of the public repository and nothing else, fetch or make everything
# `scripts/build-all.sh --arch <arch>` reads from outside the checkout. Run it again at any time: what is there and right
# is kept. scripts/release/deps-ubuntu.sh installs the host tools it needs.
#
# What it makes, and from what:
#   ../brush             github.com/reubeno/brush at the commit ports/brush/sync.sh pins, plus ports/brush/patches
#   ../crossterm         crossterm 0.29.0 from crates.io (sha256 below), plus ports/brush/crossterm/*.patch
#   ../coreutils ../bottom-leandros ../disks-rs
#                        the public repositories at the commits in SIBLINGS below
#   <artifacts>/m5-session-ship/share/fonts
#                        Open Sans and Noto Sans Mono (SIL Open Font License), the fonts COSMIC and its terminal ask for,
#                        from their repositories at the commits in FONTS below, each file with its sha256
#   .limine-cache/       the Limine release build-all.sh names, from its git tag at the commit in LIMINE below
#   <artifacts>/llvm-musl/            the static musl sysroot (scripts/toolchain/mk-sysroot.sh, ports/alpine/toolchain.lock)
#   <artifacts>/m3-gl-stack/sysroot-<arch>
#                        the base folder of the dynamic musl sysroot: musl and the unwinder from the static sysroot above,
#                        libseat and libudev from ports/input-stack. scripts/alpine-dev.py adds the locked -dev packages.
# <artifacts> is ~/code/leandros-artifacts: build scripts have that path written in, so it is not a choice here. It only
# holds what this script and the build put there.
#
# DOOM is left out: its sources and data are not public, and build-all.sh skips it without ../doomgeneric.
# COSMIC, Mesa, ffmpeg, Firefox and the rest of the desktop are packages; build-all.sh fetches them by the locks in
# ports/alpine/ (sha256 for every package), the device firmware by ports/alpine/firmware.lock, NVIDIA's GSP firmware by
# ports/openrm/version.sh, greetd and sudo-rs from their repositories at the commits in ports/*/build.sh.
#
# The locks follow Alpine edge, which drops a package when its next build is out. When a pinned package is gone, this
# script moves every lock to what Alpine serves now (scripts/alpine-pins.py ensure, as build-all.sh would) and says so:
# the build is then not the committed one. LEANDROS_APK_LOCKED=1 keeps the locks and fails later if a package is gone.
#
# LEANDROS_INPUTS_KEEP_CACHE=1 keeps the other architecture's packages that moving the locks downloaded.
#
# At the end it prints one line for every input with its hash; the same lines are in target/release-inputs-<arch>.txt.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
PARENT="$(cd "$ROOT/.." && pwd)"
ARCH="${1:-}"
case "$ARCH" in x86_64|aarch64) ;; *) echo "usage: inputs.sh <x86_64|aarch64>" >&2; exit 2 ;; esac

# name | repository | commit | what it is
SIBLINGS="
coreutils|https://github.com/forain/coreutils.git|c8af20b3279ba012e970bb56468f3cd8f5156618|uutils coreutils, branch leandros
bottom-leandros|https://github.com/forain/bottom-leandros.git|e61385b77c0790b2328456b64e66f9684f299c74|the bottom monitor
disks-rs|https://github.com/AerynOS/disks-rs|aa9db1c474095639f6bef19b3d757ae48b184a21|disk provisioning crates (disktester)
"
BRUSH_REPO=https://github.com/reubeno/brush.git
CROSSTERM_VERSION=0.29.0
CROSSTERM_SHA256=d8b9f2e4c67f833b660cdb0a3523065869fb35570177239812ed4c905aeff87b   # as in brush's Cargo.lock
# version | commit of the tag v<version>-binary of github.com/limine-bootloader/limine
LIMINE="
11.4.1|5be26a73d7b7b4d4477d18be94e1d16e615adf56
"
# file below share/fonts | sha256 | where from
OPENSANS=https://raw.githubusercontent.com/googlefonts/opensans/6cbc400d4855abee59d85c4ed871d510399bce7b
NOTO=https://raw.githubusercontent.com/notofonts/notofonts.github.io/e0ddd89f2ace818daaa29029b6f19374b8ce4d77
FONTS="
open-sans/OpenSans-Regular.ttf|c53aceea2dcf5b4098099c0c4d0a061d17e178a049317b42a422b1a9f7f8eb59|$OPENSANS/fonts/ttf/OpenSans-Regular.ttf
open-sans/OpenSans-Bold.ttf|27da758f4dcac9a65abe914c13b463b42982b9909bc65713424099f4810bd1e6|$OPENSANS/fonts/ttf/OpenSans-Bold.ttf
open-sans/OpenSans-Semibold.ttf|4a413711684a9dd564ef0f1c10cb62b5d9f7eb6df2cff962f5341a6ecd5f64ae|$OPENSANS/fonts/ttf/OpenSans-SemiBold.ttf
open-sans/LICENSE|01cd5ffb3a528c219a86e49a814c6c53bd8a69b9a3c305dd237074ba1c811af7|$OPENSANS/OFL.txt
noto/NotoSansMono-Regular.ttf|db4d43374dcaf3d613296f6305c98b6c6a6a479fafa0c59fc4b5f3d3fafbf7d0|$NOTO/fonts/NotoSansMono/hinted/ttf/NotoSansMono-Regular.ttf
noto/NotoSansMono-Bold.ttf|036922e0b16d008fec7ced395a26c8bc6b110cc15cdb8b7757c433ff1864959b|$NOTO/fonts/NotoSansMono/hinted/ttf/NotoSansMono-Bold.ttf
noto/LICENSE|f2095b08bed08b23a6fe26112fcd679a2bee3f002eef077eb05d215ed1051bd8|$NOTO/fonts/LICENSE
"
ART="$HOME/code/leandros-artifacts"
MARK=.release-inputs          # in a folder this script made: the key of what it was made from

say() { echo "inputs: $*"; }
die() { echo "inputs: $*" >&2; exit 1; }
sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
REPORT="$ROOT/target/release-inputs-$ARCH.txt"
mkdir -p "$ROOT/target"; : > "$REPORT.new"
note() { printf '%s\n' "$*" >> "$REPORT.new"; }   # <kind> <name> <hash> <where from>

[[ -z "${LEANDROS_ARTIFACTS:-}" || "$(cd "$LEANDROS_ARTIFACTS" 2>/dev/null && pwd -P)" == "$(mkdir -p "$ART" && cd "$ART" && pwd -P)" ]] \
    || die "LEANDROS_ARTIFACTS=$LEANDROS_ARTIFACTS: several build scripts only know $ART; unset it, or make $ART a link to it"
mkdir -p "$ART"
for t in git curl python3 cargo tar patch; do command -v "$t" >/dev/null 2>&1 || die "no $t on PATH (scripts/release/deps-ubuntu.sh)"; done
. "$ROOT/scripts/lib/netretry.sh"

# --- the package locks --------------------------------------------------------------------------------------------
lock_sum() { (cd "$ROOT" && cat ports/alpine/*.lock ports/alpine/*.devlock ports/alpine/*.genlock ports/alpine/*.portlock ports/alpine/*.privlock 2>/dev/null | sha256 | cut -c1-64); }
before="$(lock_sum)"
OTHER="$([[ "$ARCH" == x86_64 ]] && echo aarch64 || echo x86_64)"
APK_CACHE="${LEANDROS_APK_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/leandros/apk}"
[[ -d "$APK_CACHE/$OTHER" ]] && other_was_there=1 || other_was_there=0
python3 "$ROOT/scripts/alpine-pins.py" ensure || die "the package locks cannot be made to fit what the repositories serve"
if [[ "$(lock_sum)" != "$before" ]]; then
    say "the locks in ports/alpine moved to what Alpine serves now: this build is not the committed one (git diff ports/alpine)"
    LOCKS_MOVED=yes
else
    LOCKS_MOVED=no
fi
# Moving the locks fetches the packages of both architectures (one index state for both). A build for one of them does
# not read the other's: when this run brought them, they go again (2 GB less on a build machine).
if [[ "$other_was_there" == 0 && -d "$APK_CACHE/$OTHER" && "${LEANDROS_INPUTS_KEEP_CACHE:-0}" != 1 ]]; then
    rm -rf "${APK_CACHE:?}/$OTHER"
    say "package cache of $OTHER removed again (LEANDROS_INPUTS_KEEP_CACHE=1 keeps it)"
fi
for f in "$ROOT"/ports/alpine/*.lock "$ROOT"/ports/alpine/*.devlock "$ROOT"/ports/alpine/*.genlock "$ROOT"/ports/alpine/*.portlock "$ROOT"/ports/alpine/*.privlock; do
    [[ -f "$f" ]] || continue
    note "lock ${f#"$ROOT/"} $(sha256 "$f" | cut -c1-64) $([[ -z "$(git -C "$ROOT" status --porcelain -- "$f" 2>/dev/null)" ]] && echo committed || echo moved)"
done

# --- sibling checkouts --------------------------------------------------------------------------------------------
# fetch_commit <dir> <repository> <commit>: a new checkout of exactly that commit (one commit, no history)
fetch_commit() {
    local dir="$1" repo="$2" pin="$3" tmp="$1.new.$$"
    rm -rf "$tmp"; git init -q "$tmp"
    net_git -C "$tmp" fetch -q --depth 1 "$repo" "$pin" || { rm -rf "$tmp"; die "cannot fetch $pin from $repo"; }
    git -C "$tmp" checkout -q --detach FETCH_HEAD
    [[ "$(git -C "$tmp" rev-parse HEAD)" == "$pin" ]] || { rm -rf "$tmp"; die "$repo: got another commit than $pin"; }
    mv "$tmp" "$dir"
}
# sibling <name> <repository> <commit>: ../<name> is that commit. A checkout that is there with another commit or with
# changes is somebody's work: it is not touched, the script stops.
sibling() {
    local name="$1" repo="$2" pin="$3" dir="$PARENT/$1"
    if [[ -e "$dir" ]]; then
        [[ -e "$dir/.git" ]] || die "$dir is there and is no git checkout; move it away"
        [[ "$(git -C "$dir" rev-parse HEAD)" == "$pin" ]] || die "$dir is at $(git -C "$dir" rev-parse --short HEAD), the build wants $pin; move it away or check that commit out"
        [[ -z "$(git -C "$dir" status --porcelain --untracked-files=no)" ]] || die "$dir has changes that are not committed"
        say "$name: $pin (kept)"
    else
        fetch_commit "$dir" "$repo" "$pin"
        say "$name: $pin (fetched)"
    fi
    note "git $name $pin $repo"
}
while IFS='|' read -r name repo pin _what; do
    [[ -n "$name" ]] || continue
    sibling "$name" "$repo" "$pin"
done <<< "$SIBLINGS"

# brush: the pinned commit of upstream, then the patches of this tree as commits (ports/brush/sync.sh).
BRUSH_PIN="$(sed -n 's/^PIN=\([0-9a-f]\{40\}\)$/\1/p' "$ROOT/ports/brush/sync.sh")"
[[ -n "$BRUSH_PIN" ]] || die "no PIN in ports/brush/sync.sh"
brush_patches="$(cat "$ROOT"/ports/brush/patches/*.patch | sha256 | cut -c1-64)"
if [[ ! -e "$PARENT/brush" ]]; then
    fetch_commit "$PARENT/brush" "$BRUSH_REPO" "$BRUSH_PIN"
    GIT_COMMITTER_NAME=release-inputs GIT_COMMITTER_EMAIL=release-inputs@localhost \
        "$ROOT/ports/brush/sync.sh" apply "$PARENT/brush" >/dev/null
fi
"$ROOT/ports/brush/sync.sh" check "$PARENT/brush" >/dev/null \
    || die "$PARENT/brush is not $BRUSH_PIN plus ports/brush/patches; move it away, or run ports/brush/sync.sh apply $PARENT/brush"
say "brush: $BRUSH_PIN + $(ls "$ROOT"/ports/brush/patches/*.patch | wc -l | tr -d ' ') patches"
note "git brush $BRUSH_PIN $BRUSH_REPO"
note "patches ports/brush/patches $brush_patches in-tree"

# crossterm: the crate as crates.io serves it, plus the patches of this tree. brush's Cargo.toml names ../crossterm.
ct_patches="$(cat "$ROOT"/ports/brush/crossterm/*.patch | sha256 | cut -c1-64)"
ct_key="crossterm $CROSSTERM_VERSION $CROSSTERM_SHA256 patches $ct_patches"
ct="$PARENT/crossterm"
if [[ -e "$ct" && ! -f "$ct/$MARK" ]]; then
    die "$ct is there and this script did not make it; move it away (the build takes crossterm from there)"
fi
if [[ "$(cat "$ct/$MARK" 2>/dev/null)" != "$ct_key" ]]; then
    tmp="$ct.new.$$"; rm -rf "$tmp"; mkdir -p "$tmp"
    net_curl -fsSL -o "$tmp/crate.tar.gz" "https://static.crates.io/crates/crossterm/crossterm-$CROSSTERM_VERSION.crate"
    [[ "$(sha256 "$tmp/crate.tar.gz" | cut -c1-64)" == "$CROSSTERM_SHA256" ]] || { rm -rf "$tmp"; die "crossterm-$CROSSTERM_VERSION.crate has another sha256 than $CROSSTERM_SHA256"; }
    tar -xzf "$tmp/crate.tar.gz" -C "$tmp"
    for p in "$ROOT"/ports/brush/crossterm/*.patch; do
        patch -s -p1 -d "$tmp/crossterm-$CROSSTERM_VERSION" < "$p" || { rm -rf "$tmp"; die "$p does not apply to crossterm $CROSSTERM_VERSION"; }
    done
    echo "$ct_key" > "$tmp/crossterm-$CROSSTERM_VERSION/$MARK"
    rm -rf "$ct"; mv "$tmp/crossterm-$CROSSTERM_VERSION" "$ct"; rm -rf "$tmp"
    say "crossterm: $CROSSTERM_VERSION + patches (made)"
else
    say "crossterm: $CROSSTERM_VERSION + patches (kept)"
fi
note "crate crossterm-$CROSSTERM_VERSION $CROSSTERM_SHA256 https://static.crates.io/crates/crossterm/crossterm-$CROSSTERM_VERSION.crate"
note "patches ports/brush/crossterm $ct_patches in-tree"

# --- fonts --------------------------------------------------------------------------------------------------------
# The packer takes /usr/share/fonts from <ship tree>/share/fonts; every tree copies the shared ship tree when it makes
# its own (scripts/m5-ship-dir.sh). Fonts that are there and not from this script are somebody's: kept.
fonts_key="$(printf '%s' "$FONTS" | sha256 | cut -c1-64)"
fonts="$ART/m5-session-ship/share/fonts"
fmark="$ART/m5-session-ship/share/$MARK-fonts"      # beside the folder: every file in it goes into the image
if [[ -d "$fonts" && ! -f "$fmark" ]]; then
    say "fonts: $fonts is not from this script; kept as it is"
    note "local m5-session-ship/share/fonts - not-made-by-inputs.sh"
else
    if [[ "$(cat "$fmark" 2>/dev/null)" != "$fonts_key" || ! -d "$fonts" ]]; then
        mkdir -p "$(dirname "$fonts")"; tmp="$fonts.new.$$"; rm -rf "$tmp"; mkdir -p "$tmp"
        while IFS='|' read -r rel sum url; do
            [[ -n "$rel" ]] || continue
            mkdir -p "$tmp/$(dirname "$rel")"
            net_curl -fsSL -o "$tmp/$rel" "$url" || { rm -rf "$tmp"; die "cannot fetch $url"; }
            [[ "$(sha256 "$tmp/$rel" | cut -c1-64)" == "$sum" ]] || { rm -rf "$tmp"; die "$url has another sha256 than $sum"; }
        done <<< "$FONTS"
        rm -rf "$fonts"; mv "$tmp" "$fonts"; echo "$fonts_key" > "$fmark"
        say "fonts: Open Sans, Noto Sans Mono (fetched)"
    else
        say "fonts: Open Sans, Noto Sans Mono (kept)"
    fi
    while IFS='|' read -r rel sum url; do [[ -z "$rel" ]] || note "file fonts/$rel $sum $url"; done <<< "$FONTS"
fi
# A ship tree of this checkout that was made before the fonts were there gets them now.
own="$(LEANDROS_M5_SHIP= "$ROOT/scripts/m5-ship-dir.sh" "$ROOT")"
if [[ -d "$own" && "$own" != "$ART/m5-session-ship" && ! -d "$own/share/fonts" ]]; then
    mkdir -p "$own/share" && cp -R "$fonts" "$own/share/fonts.new.$$" && mv "$own/share/fonts.new.$$" "$own/share/fonts"
    say "fonts: copied into $own"
fi

# --- Limine -------------------------------------------------------------------------------------------------------
# build-all.sh would download the tag's archive without a hash; a folder that is there is taken as it is.
lv="$(sed -n 's/^DEFAULT_LIMINE_VERSION="\(.*\)"$/\1/p' "$ROOT/scripts/build-all.sh")"
lpin="$(awk -F'|' -v v="$lv" '$1 == v { print $2 }' <<< "$LIMINE")"
[[ -n "$lv" && -n "$lpin" ]] || die "build-all.sh wants Limine '$lv'; add the commit of its tag v$lv-binary to LIMINE in $0"
ldir="$ROOT/.limine-cache/limine-$lv-binary"
if [[ "$(cat "$ldir/$MARK" 2>/dev/null)" != "$lpin" ]]; then
    rm -rf "$ldir" "$ldir.git"
    mkdir -p "$ROOT/.limine-cache"
    fetch_commit "$ldir.git" https://github.com/limine-bootloader/limine.git "$lpin"
    mkdir -p "$ldir.new" && git -C "$ldir.git" archive HEAD | tar -x -C "$ldir.new"
    echo "$lpin" > "$ldir.new/$MARK"
    rm -rf "$ldir.git"; mv "$ldir.new" "$ldir"
    say "limine: $lv at $lpin (fetched)"
else
    say "limine: $lv at $lpin (kept)"
fi
for f in BOOTX64.EFI BOOTAA64.EFI; do [[ -s "$ldir/$f" ]] || die "$ldir has no $f"; done
note "git limine-$lv-binary $lpin https://github.com/limine-bootloader/limine.git"

# --- the musl sysroots --------------------------------------------------------------------------------------------
# Static: the locked toolchain packages. Its place is named by the lock, so a moved lock gives a new one.
"$ROOT/scripts/toolchain/mk-sysroot.sh" "$ARCH"
T="$(cd "$ROOT" && . scripts/toolchain/env.sh && echo "$TC_ROOT/$ARCH")"
[[ -f "$T/stamp" ]] || die "no static sysroot at $T"
# libseat and libudev of this tree, linked with it.
LEANDROS_SHIMS_REQUIRED=1 "$ROOT/ports/input-stack/build-shims.sh" "$ARCH" >/dev/null
SH="$ROOT/target/input-stack-sysroot/$ARCH"

# The base folder of the dynamic sysroot: the files scripts/toolchain/dyn/base-files.list names, nothing else
# (scripts/release/sysroot-base.py says which file comes from where). A folder made by hand is not touched.
base="$ART/m3-gl-stack/sysroot-$ARCH"
if [[ -d "$base" && ! -f "$base/$MARK" ]]; then
    say "dynamic sysroot base: $base is not from this script; kept as it is"
    note "local m3-gl-stack/sysroot-$ARCH - not-made-by-inputs.sh"
else
    base_key="$( { cat "$T/stamp" "$ROOT/scripts/toolchain/dyn/base-files.list" "$HERE/sysroot-base.py"; cd "$SH" && find . -type f | LC_ALL=C sort | xargs cat; } | sha256 | cut -c1-64)"
    if [[ "$(cat "$base/$MARK" 2>/dev/null)" != "$base_key" ]]; then
        tmp="$base.new.$$"; rm -rf "$tmp"; mkdir -p "$(dirname "$base")"
        python3 -I "$HERE/sysroot-base.py" "$T/sysroot" "$SH" "$tmp" || { rm -rf "$tmp"; die "cannot put the dynamic sysroot base together"; }
        echo "$base_key" > "$tmp/$MARK"
        rm -rf "$base"; mkdir -p "$(dirname "$base")"; mv "$tmp" "$base"
        say "dynamic sysroot base: made $base"
    else
        say "dynamic sysroot base: kept $base"
    fi
    note "made m3-gl-stack/sysroot-$ARCH $base_key toolchain.lock+ports/input-stack"
fi
note "lock ports/alpine/toolchain.lock $(sha256 "$ROOT/ports/alpine/toolchain.lock" | cut -c1-64) musl=$(python3 -I "$ROOT/scripts/toolchain/toolchain-lock.py" print "$ARCH" musl)"
# The dynamic sysroot itself: fails here, with the reason, when a -dev package is gone or does not fit the lock.
dyn="$(sh "$ROOT/scripts/toolchain/dyn/sysroot.sh" "$ARCH")" || die "the dynamic sysroot cannot be made (see above)"
say "dynamic sysroot: $dyn/sysroot-$ARCH"

# --- what was used ------------------------------------------------------------------------------------------------
note "rev leandros $(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown) locks-moved=$LOCKS_MOVED"
mv "$REPORT.new" "$REPORT"
say "inputs of this build ($REPORT):"
sed 's/^/  /' "$REPORT"
say "ready: ./scripts/build-all.sh --arch $ARCH"
