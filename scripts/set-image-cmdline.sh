#!/usr/bin/env bash
# Set (or clear) the kernel command line of a built boot image in place:
# rewrites the `cmdline:` line of /limine.conf on the image's ESP (the FAT
# partition build-all.sh puts at sector 2048).
#
#   scripts/set-image-cmdline.sh leandros-limine-x86_64.img "i915.fake=2"
#   scripts/set-image-cmdline.sh leandros-limine-x86_64.img ""     # clear (keeps root= and leandros.vmimage=)
#
# The root=, leandros.vmimage= and lockdep= options of the image stay unless the new line has its own.
# Needs mtools (mcopy). The next build-all.sh run rewrites the image anyway.
set -euo pipefail
img="${1:?image}"
line="${2-}"
off=$((2048 * 512))
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mcopy -n -i "$img@@$off" ::/limine.conf "$tmp/limine.conf"
python3 - "$tmp/limine.conf" "$line" <<'EOF'
import sys
p, line = sys.argv[1], sys.argv[2]
# Keep the image's root= (build-all.sh names the QEMU root by label) unless
# the new line brings its own, so a test knob cannot drop the root hint.
lines = open(p).read().splitlines()
# The mark of an image built for a virtual machine stays as well, unless the line sets it.
if not any(t.startswith("leandros.vmimage=") for t in line.split()):
    for l in lines:
        if l.strip().startswith("cmdline:"):
            line = " ".join([t for t in l.split() if t.startswith("leandros.vmimage=")][-1:] + [line]).strip()
# So does the lockdep= option of the image (a run with the lock checker on): a test that replaces the line runs its guest
# with the checker too, unless the line brings its own (lockdep=0 turns it off).
if not any(t.startswith("lockdep=") for t in line.split()):
    for l in lines:
        if l.strip().startswith("cmdline:"):
            ld = [t for t in l.split() if t.startswith("lockdep=")]
            if ld:
                line = (line + " " + ld[-1]).strip()
if not any(t.startswith("root=") for t in line.split()):
    for l in lines:
        if l.strip().startswith("cmdline:"):
            roots = [t for t in l.split() if t.startswith("root=")]
            if roots:
                line = (roots[-1] + " " + line).strip()
out, inserted = [], False
for l in lines:
    if l.strip().startswith("cmdline:"):
        continue
    out.append(l)
    if not inserted and line and l.strip().startswith("path:") and "kernel" in l:
        out.append("\tcmdline: " + line)
        inserted = True
open(p, "w").write("\n".join(out) + "\n")
EOF
mcopy -o -i "$img@@$off" "$tmp/limine.conf" ::/limine.conf
echo "$img: cmdline = '${line}'"
