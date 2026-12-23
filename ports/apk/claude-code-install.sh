#!/bin/sh
# claude-code-install — install the Claude Code CLI into an Alpine root in LeandrOS.
#
# Runs in the LeandrOS root shell, as root. Installed as /usr/sbin/claude-code-install
# (ports/apk stages it next to alpine-sysroot).
#
# The npm package @anthropic-ai/claude-code carries no JavaScript any more: its
# postinstall copies the platform package's native executable, a single Bun
# (JavaScriptCore) binary linked against musl (interpreter /lib/ld-musl-<arch>.so.1,
# NEEDED libc.musl-<arch>.so.1 only). It therefore runs in an Alpine root and needs
# neither node nor npm. This script:
#   1. stages (or extends) the Alpine root with alpine-sysroot: bash (Claude Code's
#      shell), curl, CA certificates, ripgrep (its search tool), git;
#   2. downloads the linux-<arch>-musl package straight from registry.npmjs.org and
#      checks it against the sha512 npm publishes for that version (latest by default);
#   3. unpacks the executable to ROOT/opt/claude-code/<version>/claude and links
#      ROOT/usr/local/bin/claude to it.
# Everything downloaded goes to a new private directory (mktemp -d, mode 0700) under
# ROOT/var/lib/claude-code, which is removed at the end. An executable that is already
# there is kept only when it has the checksum recorded when it was installed.
# Any user then runs it with /bin/claude (userland/claude-run, set-user-ID root),
# which mounts /proc, /dev, /tmp and /home into the root, enters it and drops
# back to the caller's ids before starting the CLI.
#
# Environment: CLAUDE_CODE_ROOT (default /opt/alpine; /bin/claude honours it for
# root only), CLAUDE_CODE_VERSION to pin a release instead of the latest (its
# sha512 comes from the registry, or CLAUDE_CODE_SHA512 (hex) when given).
set -eu
umask 022
ROOT="${CLAUDE_CODE_ROOT:-/opt/alpine}"
ARCH=$(uname -m)
case "$ARCH" in
  aarch64) PKG=linux-arm64-musl ;;
  x86_64)  PKG=linux-x64-musl ;;
  *) echo "claude-code-install: no Claude Code build for $ARCH" >&2; exit 1 ;;
esac
say() { echo "[claude-code-install] $*"; }
REG="https://registry.npmjs.org/@anthropic-ai/claude-code-$PKG"

# Latest release by default; CLAUDE_CODE_VERSION pins one (then the registry
# is asked for that version's integrity unless CLAUDE_CODE_SHA512 is given).
# The sha512 is the integrity npm publishes for the tarball, hex-encoded here.
# Alpine's curl runs inside the root: the LeandrOS image has no curl of its own.
say "Alpine root $ROOT"
/usr/sbin/alpine-sysroot "$ROOT" busybox bash curl ca-certificates ripgrep git
VER="${CLAUDE_CODE_VERSION:-latest}"
SUM="${CLAUDE_CODE_SHA512:-}"
fail() { echo "claude-code-install: $*" >&2; exit 1; }
# the LeandrOS root has no sed/tr/head: busybox of the Alpine root does the parsing
bb() { chroot "$ROOT" /bin/busybox "$@"; }

# The work directory as seen from inside the root; its parents are root's alone.
STATE=/var/lib/claude-code
mkdir -p "$ROOT$STATE"
chown 0:0 "$ROOT$STATE"
chmod 0700 "$ROOT$STATE"
WORK=$(bb mktemp -d "$STATE/work.XXXXXX")
case "$WORK" in
  "$STATE"/work.?*) ;;
  *) fail "no work directory" ;;
esac
trap 'rm -rf "$ROOT$WORK"' EXIT
trap 'exit 1' HUP INT TERM

if [ "$VER" = latest ] || [ -z "$SUM" ]; then
  META="$WORK/meta.json"
  say "registry lookup: $REG/$VER"
  chroot "$ROOT" /usr/bin/curl -fsSL --retry 5 --retry-delay 2 --retry-all-errors -o "$META" "$REG/$VER"
  # the metadata is one JSON object; pick "version" and dist.integrity
  RVER=$(bb tr ',' '\n' < "$ROOT$META" | bb sed -n 's/^.*"version":"\([0-9][^"]*\)".*$/\1/p' | bb head -n 1)
  INTEG=$(bb tr ',' '\n' < "$ROOT$META" | bb sed -n 's/^.*"integrity":"sha512-\([^"]*\)".*$/\1/p' | bb head -n 1)
  [ -n "$RVER" ] && [ -n "$INTEG" ] || fail "no version/sha512 integrity in the registry answer"
  [ "$VER" = latest ] || [ "$VER" = "$RVER" ] || fail "asked $VER, registry says $RVER"
  VER="$RVER"
  if [ -z "$SUM" ]; then
    SUM=$(echo "$INTEG" | bb base64 -d | bb od -An -tx1 -v | bb tr -d ' \n')
  fi
fi
# The version becomes part of a path.
case "$VER" in
  [0-9]*) ;;
  *) fail "bad version" ;;
esac
case "$VER" in
  *[!0-9A-Za-z.+-]*) fail "bad version" ;;
esac
case "$SUM" in
  *[!0-9a-f]*|"") fail "bad sha512" ;;
esac
[ ${#SUM} -eq 128 ] || fail "sha512 must be 128 hex digits"
URL="$REG/-/claude-code-$PKG-$VER.tgz"

# sha512 of a file inside the root, hex only
sum_of() { bb sha512sum "$1" | bb head -c 128; }

DEST="/opt/claude-code/$VER"
# The record of an installed executable: "<sha512 of the package> <sha512 of the executable>".
REC="$STATE/$VER.sum"
if [ -f "$ROOT$DEST/claude" ] && [ ! -L "$ROOT$DEST/claude" ] && [ -f "$ROOT$REC" ] &&
   [ "$(bb head -n 1 "$REC")" = "$SUM $(sum_of "$DEST/claude")" ]; then
  say "$DEST/claude already installed"
else
  TGZ="$WORK/package.tgz"
  say "fetch $URL"
  # Alpine's curl, inside the root: the LeandrOS image has no curl of its own.
  # It only needs DNS (alpine-sysroot copied resolv.conf) and the CA bundle.
  chroot "$ROOT" /usr/bin/curl -fL --retry 5 --retry-delay 2 --retry-all-errors -o "$TGZ" "$URL"
  [ "$(sum_of "$TGZ")" = "$SUM" ] || fail "the package does not match its sha512"
  mkdir "$ROOT$WORK/unpack"
  bb tar -xzf "$TGZ" -C "$WORK/unpack" --strip-components=1 package/claude
  [ -f "$ROOT$WORK/unpack/claude" ] && [ ! -L "$ROOT$WORK/unpack/claude" ] || fail "no executable in the package"
  chown 0:0 "$ROOT$WORK/unpack/claude"
  chmod 0755 "$ROOT$WORK/unpack/claude"
  XSUM=$(sum_of "$WORK/unpack/claude")
  [ ${#XSUM} -eq 128 ] || fail "cannot read the unpacked executable"
  mkdir -p "$ROOT$DEST"
  rm -f "$ROOT$REC"
  mv -f "$ROOT$WORK/unpack/claude" "$ROOT$DEST/claude"
  echo "$SUM $XSUM" > "$ROOT$WORK/rec"
  mv -f "$ROOT$WORK/rec" "$ROOT$REC"
fi
mkdir -p "$ROOT/usr/local/bin"
# Relative, so it resolves the same from inside and outside the root.
ln -sf "../../..$DEST/claude" "$ROOT/usr/local/bin/claude"
# The launcher of earlier versions of this script; /bin/claude replaces it.
rm -f /usr/bin/claude
say "installed $VER ($PKG); run: claude --version"
