#!/usr/bin/env bash
# builds the forkbench variants into $1 (default /tmp/forkexec-bin): s=tiny static, d=tiny dynamic, b=2 MiB static
set -e; D="${1:-/tmp/forkexec-bin}"; mkdir -p "$D"; H="$(cd "$(dirname "$0")" && pwd)"
T=x86_64-linux-musl
zig cc -target $T -O2 -s -static -o "$D/fb-static" "$H/forkbench.c"
zig cc -target $T -O2 -s -dynamic -o "$D/fb-dyn" "$H/forkbench.c"
zig cc -target $T -O2 -s -static -DPAD_KIB=2048 -o "$D/fb-big" "$H/forkbench.c"
ls -l "$D"
