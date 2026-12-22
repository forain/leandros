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
# deny-warnings.sh: a warning fails the build, by name, also when the crate is up to date, and also when the step was
# recorded by a build that only printed it; other people's code is let through
cp -r scripts/lib "$T/scripts/"; mkdir -p "$T/ports/sysbus/src"
sed -n 's/^channel/[toolchain]\nchannel/p' rust-toolchain.toml > "$T/ports/sysbus/rust-toolchain.toml"
printf '[package]\nname = "w"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n' > "$T/ports/sysbus/Cargo.toml"
echo 'fn left_over() {} fn main() {}' > "$T/ports/sysbus/src/main.rs"
printf '#!/bin/sh\ncd ports/sysbus && cargo build --offline --target-dir "$OLDPWD/w" && echo built > ../../o\n' > "$T/ports/sysbus/build.sh"; chmod +x "$T/ports/sysbus/build.sh"
mkdir "$T/ports/theirs"; sed 's/sysbus/theirs/' "$T/ports/sysbus/build.sh" > "$T/ports/theirs/build.sh"; chmod +x "$T/ports/theirs/build.sh"
cp -r "$T"/ports/sysbus/{src,Cargo.toml,rust-toolchain.toml} "$T/ports/theirs/"
denied() ( set -e; unset CARGO_BUILD_WARNINGS; . "$T/scripts/lib/deny-warnings.sh"; export CARGO_BUILD_WARNINGS=$1; ROOT_DIR=$T; cd "$T"
    step w --in ports --out o -- _port_step "$2" aarch64 lost )
named() { [ "$1" -ne 0 ] && grep -A1 "^error: denied warning: function .left_over. is never used" "$T/log" | grep -q -- "--> src/main.rs:1:4"; }
( denied deny sysbus ) > "$T/log" 2>&1; named $? || { echo "FAIL: warning does not fail the build"; cat "$T/log"; rc=1; }
( denied deny sysbus ) > "$T/log" 2>&1; named $? || { echo "FAIL: warning of an up-to-date crate does not fail the build"; cat "$T/log"; rc=1; }
( denied warn sysbus ) > "$T/log" 2>&1 && [ -e "$T/target/steps/w.json" ] || { echo "FAIL: CARGO_BUILD_WARNINGS=warn fails"; cat "$T/log"; rc=1; }
( denied deny sysbus ) > "$T/log" 2>&1; named $? || { echo "FAIL: warning hidden by a recorded step"; cat "$T/log"; rc=1; }
mkdir -p "$T/b/scripts" "$T/bin"; cp -r scripts/lib "$T/b/scripts/"
timeout 20 env PATH="$T/scripts/lib/deny-warnings:$T/b/scripts/lib/deny-warnings:$PATH" cargo --version > "$T/log" 2>&1 || { echo "FAIL: the wrappers of two trees call each other"; rc=1; }
# C: denied for a recorded clang only, otherwise said once
printf '#!/bin/sh\n[ "$1" != --version ] || { echo "Some clang version $V.1"; exit; }\necho "args $*"\n' > "$T/bin/cc"; chmod +x "$T/bin/cc"
cc_args() ( export V=$1 CARGO_BUILD_WARNINGS=deny DENIED_CC="$T/bin/cc"; . "$T/scripts/lib/deny-warnings.sh"; DENY_CLANG=" 7 8 "; cc_denied x; cc_denied y )
[ "$(cc_args 8 2>&1 | tr '\n' ' ')" = "args -Werror x args -Werror y " ] || { echo "FAIL: C warnings of a recorded clang"; rc=1; }
[ "$(cc_args 9 2>&1 | sed 's/^note: .*clang 9 .*/note/' | tr '\n' ' ')" = "note args x args y " ] || { echo "FAIL: C warnings of a new clang"; rc=1; }
( denied deny theirs ) > "$T/log" 2>&1 && ! grep -q left_over "$T/log" || { echo "FAIL: warning of other people's code"; cat "$T/log"; rc=1; }
rm -rf "$T"; [ $rc = 0 ] && echo "build guards OK"; exit $rc
