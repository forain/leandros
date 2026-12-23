#!/bin/sh
# sysroot.sh <aarch64|x86_64>  -- print the folder F whose F/sysroot-<arch> holds the headers and libraries this tree's
# locks name (scripts/alpine-dev.py makes it when it is missing). DYN_S3, when set, names another such folder.
[ -n "${1:-}" ] || { echo "usage: sysroot.sh <aarch64|x86_64>" >&2; exit 2; }
if [ -n "${DYN_S3:-}" ]; then echo "$DYN_S3"; exit 0; fi
exec python3 -I "$(dirname "$0")/../../alpine-dev.py" sysroot "$1"
