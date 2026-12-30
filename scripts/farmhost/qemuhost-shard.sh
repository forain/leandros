#!/bin/bash
# qemuhost-shard.sh - run runtests (aarch64 TCG) INSIDE a LeandrOS farmvm guest (farmhost stage 1).
#
#   scripts/farmhost/qemuhost-shard.sh setup            apk tools + QEMU wrapper prefix in the guest
#   scripts/farmhost/qemuhost-shard.sh push             copy .claude scripts configs + aarch64 images to /farm/tree, checked by sha256
#   scripts/farmhost/qemuhost-shard.sh run <tag> [runtests args...]    e.g. run t1 --suite memtest
#   scripts/farmhost/qemuhost-shard.sh pull <tag>       fetch the guest's output dir to $OUT/<tag>-guest
#   scripts/farmhost/qemuhost-shard.sh copytest [N] [MIB]  N (10) copies of a MIB (5120) MiB file into the guest over one ssh each:
#                                                        counts lost connections and wrong content. Keeps the guest log of a failure.
#
# Needs a running farmvm (scripts/farmvm.sh start) and aarch64 images in this checkout.
# Why a QEMU prefix: LeandrOS enforces W^X (mmap/mprotect PROT_WRITE|PROT_EXEC -> EINVAL), and QEMU's
# default TCG code buffer is RWX, so a stock `qemu-system-aarch64 -accel tcg` dies with
# "qemu_mprotect__osdep: mprotect failed: Invalid argument". `-accel tcg,split-wx=on` (separate RW and
# RX mappings of one memfd) works; the wrapper rewrites every `-accel tcg` to it. runtests/driver.py
# pick the wrapper up through LEANDROS_QEMU_PREFIX (bin/qemu-system-*, share/qemu firmware).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"; cd "$ROOT"
PORT=$(cut -d' ' -f2 /tmp/leandros-${FARMVM_NAME:-farmvm}-ssh 2>/dev/null) || { echo "no farmvm running" >&2; exit 1; }
KH=$(cut -d' ' -f3 /tmp/leandros-${FARMVM_NAME:-farmvm}-ssh)   # per-VM known_hosts written by farmvm.sh start
[ -n "$KH" ] || { echo "no per-VM known_hosts in the farmvm state file; restart farmvm" >&2; exit 1; }
G() { ssh -p "$PORT" -i "$HOME/.ssh/leandros_remote" -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$KH" -o LogLevel=ERROR root@127.0.0.1 "$@"; }
TREE=/farm/tree; PFX=/opt/qemuprefix   # on the ROOT fs: an absolute symlink on a non-root f2fs mount (/farm) is re-rooted at that volume (known f2fs limitation)
case "${1:-}" in
setup)
    # coreutils/util-linux subpackages report "trying to overwrite" for files leandros-base already
    # ships; apk skips them and the rest installs (non-fatal: check the tool list below).
    G 'apk update >/dev/null; apk add bash coreutils flock procps-ng zstd python3 rsync tar qemu-system-aarch64 qemu-img git mtools qemu-hw-display-virtio-gpu qemu-hw-display-virtio-gpu-pci qemu-hw-usb-host 2>&1 | grep -E "^[0-9]+ errors|^OK" '
    G "mkdir -p $PFX/bin $PFX/share && ln -sfn /usr/share/qemu $PFX/share/qemu
for a in aarch64 x86_64; do [ -x /usr/bin/qemu-system-\$a ] || continue
cat > $PFX/bin/qemu-system-\$a <<'W'
#!/bin/bash
# LeandrOS forbids W+X mappings: use QEMU's split RW/RX TCG buffer.
a=(); for x in \"\$@\"; do [ \"\$x\" = tcg ] && x=tcg,split-wx=on; a+=(\"\$x\"); done
exec /usr/bin/\$(basename \"\$0\") \"\${a[@]}\"
W
chmod +x $PFX/bin/qemu-system-\$a; done"
    G 'for c in python3 qemu-system-aarch64 flock timeout pgrep zstd bash rsync tar git; do printf "%s=%s\n" $c "$(command -v $c)"; done; apk list -I 2>/dev/null | grep -E "^(qemu-system-aarch64|python3|bash|zstd|flock|coreutils)-[0-9]"' ;;
push)
    G "mkdir -p $TREE"
    tar cf - .claude scripts configs | G "cd $TREE && tar xf -"
    # Every image is read back: a lost connection leaves a short file, and runtests would fail on it much later.
    for f in leandros-limine-aarch64.img f2fs-data0-aarch64.img; do
        [ -f "$f" ] || { echo "no $f: scripts/build-all.sh --arch aarch64" >&2; exit 1; }
        want=$(sha256sum < "$f" | cut -c1-64); got=""
        for try in 1 2 3; do
            echo "push $f (try $try)"
            cat "$f" | G "cat > $TREE/$f" && got=$(G "sha256sum < $TREE/$f" | cut -c1-64)
            [ "$got" = "$want" ] && break
            echo "push of $f failed or arrived with other content" >&2
        done
        [ "$got" = "$want" ] || exit 1
    done
    G "ls -l $TREE/*.img" ;;
run)
    tag="$2"; shift 2
    G "mkdir -p /farm/out; cd $TREE && FFSESSION_OUT=/farm/out LEANDROS_QEMU_PREFIX=$PFX python3 .claude/skills/run-leandros/runtests.py aarch64 $tag $*" ;;
pull)
    mkdir -p "${OUT:-/tmp}/$2-guest"; G "cd /farm/out && tar cf - tests-$2" | tar xf - -C "${OUT:-/tmp}/$2-guest" ;;
copytest)
    N="${2:-10}"; MIB="${3:-5120}"
    [[ "$N" =~ ^[1-9][0-9]*$ && "$MIB" =~ ^[1-9][0-9]*$ ]] || { echo "usage: copytest [N] [MIB]" >&2; exit 2; }
    D="${OUT:-$PWD/qemuhost-out}/copytest"; mkdir -p "$D"; F="$D/data"
    head -c $((MIB * 1048576)) /dev/urandom > "$F" || exit 1
    want=$(sha256sum < "$F" | cut -c1-64); lost=0; wrong=0
    for i in $(seq "$N"); do
        t=$(date +%s); rc=0
        cat "$F" | G "cat > /farm/copytest.bin" 2> "$D/copy$i.err" || rc=$?
        if [ $rc != 0 ]; then
            lost=$((lost + 1)); echo "copy $i: connection ended with $rc after $(($(date +%s) - t)) s: $(tail -n 1 "$D/copy$i.err")"
            G dmesg > "$D/copy$i.dmesg" 2>&1
        elif [ "$(G "sha256sum < /farm/copytest.bin" | cut -c1-64)" != "$want" ]; then
            wrong=$((wrong + 1)); echo "copy $i: other content"; G dmesg > "$D/copy$i.dmesg" 2>&1
        else
            echo "copy $i: ok, $(($(date +%s) - t)) s with the check"; rm -f "$D/copy$i.err"
        fi
    done
    G "rm -f /farm/copytest.bin"; rm -f "$F"
    echo "copytest: $N copies of $MIB MiB: $lost lost connections, $wrong with other content"
    [ $((lost + wrong)) = 0 ] ;;
*) sed -n 2,11p "$0"; exit 2 ;;
esac
