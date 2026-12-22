#!/usr/bin/env bash
# Guards for build-all.sh: a stale container-built port must not be silently
# reused without a container, and a port failure must be fatal.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd); cd "$ROOT"
source scripts/container-lib.sh
eval "$(awk '/^(port_failed|stage_container_port)\(\) \{/{p=1} p{print} p&&/^}/{p=0}' scripts/build-all.sh)"
export LEANDROS_CONTAINER=none   # simulate "no docker/podman" without touching the real one
T=$(mktemp -d); P=$T/p; mkdir -p "$P/out/aarch64"; echo built > "$P/out/aarch64/file"; touch "$P/out/aarch64/.stamp"; sleep 1; touch "$P/build.sh"  # a tree with nothing but a stamp is no build
rc=0
(stage_container_port "$P" aarch64 zz Zz ZZ >/dev/null 2>&1) && { echo "FAIL: stale tree reused without container"; rc=1; }
sleep 1; touch "$P/out/aarch64/.stamp"
(stage_container_port "$P" aarch64 zz Zz ZZ >/dev/null 2>&1) || { echo "FAIL: fresh tree rejected"; rc=1; }
(LEANDROS_ALLOW_STALE_PORTS=1 stage_container_port "$P" aarch64 zz Zz ZZ >/dev/null 2>&1) || { echo "FAIL: override"; rc=1; }
(port_failed busd aarch64 x >/dev/null 2>&1) && { echo "FAIL: port failure not fatal"; rc=1; }
(LEANDROS_OPTIONAL_PORTS=a,busd port_failed busd aarch64 x >/dev/null 2>&1) || { echo "FAIL: optional port fatal"; rc=1; }
# hash-proven freshness survives a checkout that touches every source file
echo x > "$P/a"; leandros_port_record "$P" aarch64; sleep 1; touch "$P/a" "$P/build.sh"
(stage_container_port "$P" aarch64 zz Zz ZZ >/dev/null 2>&1) || { echo "FAIL: hash-fresh tree rejected after touch"; rc=1; }
echo y > "$P/a"
(stage_container_port "$P" aarch64 zz Zz ZZ >/dev/null 2>&1) && { echo "FAIL: changed source accepted"; rc=1; }
rm -rf "$T"
# step(): a port failure that LEANDROS_OPTIONAL_PORTS allows is not recorded as a good run, any other failure stops the
# build, a good run is recorded and skipped the next time
eval "$(awk '/^(step|step_record|_port_step)\(\) \{/{p=1} p{print} p&&/^}/{p=0}' scripts/build-all.sh)"
T=$(mktemp -d); mkdir -p "$T/scripts/toolchain" "$T/ports/optport"; cp scripts/stepcache.py "$T/scripts/"; cp scripts/toolchain/sysroot_guard.py "$T/scripts/toolchain/"
echo 'channel = "x"' > "$T/rust-toolchain.toml"
export LEANDROS_TOOLCHAIN=$T/tc
one() ( set -e; ROOT_DIR=$T; cd "$T"; step s --in ports --out o -- _port_step optport aarch64 lost )
printf '#!/bin/sh\necho old > o; exit 1\n' > "$T/ports/optport/build.sh"; chmod +x "$T/ports/optport/build.sh"
( set -e; export LEANDROS_OPTIONAL_PORTS=optport; one ) > "$T/log" 2>&1 || { echo "FAIL: optional port failure stopped the build"; rc=1; }
{ [ ! -e "$T/target/steps/s.json" ] && grep -q "not recorded, a part that may fail did" "$T/log"; } || { echo "FAIL: failed optional port recorded"; rc=1; }
( set -e; one ) > /dev/null 2>&1; [ $? -ne 0 ] && [ ! -e "$T/target/steps/s.json" ] || { echo "FAIL: failed port did not stop the build"; rc=1; }
printf '#!/bin/sh\necho new > o\n' > "$T/ports/optport/build.sh"
( set -e; one ) > "$T/log" 2>&1; [ -e "$T/target/steps/s.json" ] || { echo "FAIL: good run not recorded"; cat "$T/log"; rc=1; }
( set -e; one ) | grep -q "s: nothing changed" || { echo "FAIL: good run not skipped"; rc=1; }
rm -rf "$T"; [ $rc = 0 ] && echo "build guards OK"; exit $rc
