#!/usr/bin/env bash
# kmod-build.sh <arch>: build, link, check and stage the loadable modules.
#   modules = target/kconfig-<arch>/kmod-list (CONFIG_X=m, dash names) + $KMOD_EXTRA (space separated)
#   KMOD_EXTRA=all: every loadable module crate that applies to <arch> (the test fixtures kmbad_* excluded); sdhci
#     builds with KMOD_BOARD (default rpi5 in this mode). Every module is attempted; the failures are listed at the end.
#   KMOD_STRICT=1: an empty module list is an error (default: a quiet no-op, build-all calls this unconditionally).
# Exit status: 1 when any requested module failed to build, link or validate.
#   autoload: $KMOD_AUTOLOAD (space separated names) is appended to lib/modules/<id>/modules.load
# Needs target/final-<arch>/{kernel,kernel-direct} (the build-id directories, one per variant).
# Output: target/kmod/<arch>/{initrd,rootfs}/lib/modules/<build-id>/{<name>.kmod,modules.alias}
#   CONFIG_MODULES_ON_ROOT=y (target/kconfig-<arch>/.config): the initrd tree keeps only the modules of the start, the
#     root tree has all, both with modules.dep (scripts/kmod/split.py; CONFIG_INITRD_MODULES adds names to the initrd).
# A no-op (before any cargo work) when there is nothing to build.
set -euo pipefail
export CARGO_UNSTABLE_CHECKSUM_FRESHNESS=true   # sources by content, not by time (see scripts/build-all.sh)
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
source "$ROOT/scripts/lib/deny-warnings.sh"   # a compiler warning fails the build
arch="$1"
HERE="$ROOT/scripts/kmod"
OUT="${KMOD_OUT:-$ROOT/target/kmod/$arch}"   # KMOD_OUT: stage elsewhere (the kmodbuild regress check)

names=""
if [[ -s "$ROOT/target/kconfig-$arch/kmod-list" ]]; then
    names="$(tr '\n' ' ' < "$ROOT/target/kconfig-$arch/kmod-list")"
fi
extra="${KMOD_EXTRA:-}"
if [[ " $extra " == *" all "* ]]; then
    extra="$(printf '%s\n' $extra | { grep -vx all || true; } | tr '\n' ' ')"
    # Per-arch exclusions: crates whose driver source only exists on the other architecture. Keep this short.
    case "$arch" in
        x86_64) skip=" v3d " ;;   # Pi 5 V3D (driver module gated on aarch64)
        *)      skip=" coretemp k10temp " ;;   # Intel DTS MSRs / AMD SMN, x86_64 only
    esac
    # rpi_hevc: the Pi 5 HEVC decoder, its driver sources are gated on aarch64 (modules/rpi-hevc builds nothing else).
    [[ "$arch" == x86_64 ]] && skip="$skip""rpi_hevc "
    # nvidia needs NVIDIA's libnvrm.a (ports/openrm): only with KMOD_OPENRM=1 (it is also skipped when the archive is absent).
    [[ "${KMOD_OPENRM:-}" == 1 ]] || skip="$skip""nvidia "
    for d in "$ROOT"/modules/*/Cargo.toml; do
        m="$(basename "$(dirname "$d")")"; m="${m//-/_}"
        case "$m" in kmbad_*) continue;; esac
        if [[ "$skip" == *" $m "* ]]; then echo "kmod-build: $m ($arch) SKIPPED: not for this architecture / needs OpenRM"; continue; fi
        extra="$extra $m"
    done
    : "${KMOD_BOARD:=rpi5}"
fi
names="$(printf '%s\n' $names $extra | sed '/^$/d; s/-/_/g' | sort -u | tr '\n' ' ')"
if [[ -z "${names// /}" ]]; then
    [[ "${KMOD_STRICT:-}" == 1 ]] && { echo "kmod-build: no modules requested for $arch (kmod-list empty, KMOD_EXTRA unset)" >&2; exit 1; }
    exit 0
fi

cd "$ROOT"
python3 "$HERE/kmodpost.py" lint

find_tool() { # find_tool <name>: PATH, versioned, homebrew
    local t="$1" c
    for c in "$t" "$t-20" "$t-19" "$t-18" "$t-17" "/opt/homebrew/opt/llvm/bin/$t" "/usr/local/opt/llvm/bin/$t"; do
        if command -v "$c" >/dev/null 2>&1; then command -v "$c"; return 0; fi
    done
    echo "kmod-build: $t not found (install llvm)" >&2; return 1
}
LLD="$(find "$(rustc --print sysroot)" -name rust-lld | head -n 1)"
NM="$(find_tool llvm-nm)"; OBJDUMP="$(find_tool llvm-objdump)"
SPEC="$ROOT/targets/$arch-unknown-kernel.json"
variants=(kernel kernel-direct)
mkdir -p "$OUT/initrd/lib/modules" "$OUT/rootfs/lib/modules"

bid_of() { cat "$OUT/ksyms-$1.ld.buildid"; }
for v in "${variants[@]}"; do
    python3 "$HERE/ksyms.py" "$ROOT/target/final-$arch/$v" "$OUT/ksyms-$v.ld" >/dev/null
    mkdir -p "$OUT/initrd/lib/modules/$(bid_of $v)" "$OUT/rootfs/lib/modules/$(bid_of $v)"
    : > "$OUT/alias-$v"; : > "$OUT/softdep-$v"
done

# Host-side check with the loader's own validator.
HOST="$(rustc -vV | sed -n 's/^host: //p')"
RUSTFLAGS= cargo build -q -p kmod-elf --example kmodcheck --target "$HOST" --target-dir "$ROOT/target/kmod-host" --release
CHECK="$ROOT/target/kmod-host/$HOST/release/examples/kmodcheck"

# resolve_extra <arch> <archive-name>: path of a foreign archive named in modules/<dash>/link-extra (OpenRM cache), or fail.
resolve_extra() {
    local a="$1" n="$2" d
    for d in "${NVRM_LIB_DIR:-}" "${OPENRM_CACHE:-$HOME/.cache/leandros/openrm}/build-$a"; do
        [[ -n "$d" && -f "$d/$n" ]] && { echo "$d/$n"; return 0; }
    done
    return 1
}

build_one() { # build_one <name>: 0 = staged; any failure returns 1 after saying why on stderr
    local name="$1" dash base size feat lib v elf id d extra_ar
    dash="${name//_/-}"
    [[ -f "$ROOT/modules/$dash/Cargo.toml" ]] || { echo "kmod-build: no module crate modules/$dash" >&2; return 1; }
    read -r base size < <(python3 "$HERE/kmodpost.py" slot "$arch" "$name") || { echo "kmod-build: $name has no slot (modules/SLOTS)" >&2; return 1; }
    # Foreign archives linked after the module's staticlib (modules/<dash>/link-extra). A host without them
    # (no OpenRM) skips the module: not a failure.
    extra_ar=()
    if [[ -f "$ROOT/modules/$dash/link-extra" ]]; then
        local an ap
        for an in $(sed 's/#.*//' "$ROOT/modules/$dash/link-extra"); do
            if ! ap="$(resolve_extra "$arch" "$an")"; then
                echo "kmod-build: $name ($arch) SKIPPED: $an not found (set NVRM_LIB_DIR or build ports/openrm)"; return 0
            fi
            extra_ar+=("$ap")
        done
    fi
    echo "kmod-build: $name ($arch) slot $base size $size"
    # Board-specific modules (sdhci): the crate features mirror the kernel build's board.
    feat=""
    if [[ "$dash" == "sdhci" ]]; then
        [[ -n "${KMOD_BOARD:-}" ]] || { echo "kmod-build: sdhci needs KMOD_BOARD=rpi5 or raspi4b (the driver has no board-less build)" >&2; return 1; }
        feat="--features $KMOD_BOARD"
    fi
    if ! RUSTFLAGS= cargo build -q -p "kmod-$dash" $feat --target "$SPEC" --target-dir "$ROOT/target/kmod-build" --release \
        -Z build-std=core,alloc -Zbuild-std-features=compiler-builtins-mem -Zjson-target-spec >"$OUT/cargo-$name.log" 2>&1; then
        grep -E '^error' -A8 "$OUT/cargo-$name.log" | head -n 60 >&2; echo "kmod-build: cargo build of kmod-$dash failed (log: $OUT/cargo-$name.log)" >&2; return 1
    fi
    lib="$ROOT/target/kmod-build/$arch-unknown-kernel/release/libkmod_${name}.a"
    [[ -f "$lib" ]] || { echo "kmod-build: $lib missing" >&2; return 1; }
    covers+=(--covers "${lib%.a}.d")
    # kvm: the kapi_kvm_* exports exist only in a kernel built with CONFIG_KVM=m (feature mod-kvm); against any other
    # kernel the module can be compiled (checked above) but not linked.
    if [[ "$dash" == "kvm" ]] && ! grep -q 'kapi_kvm_register' "$OUT/ksyms-${variants[0]}.ld"; then
        echo "kmod-build: $name ($arch) compiled; link skipped: this kernel has no KVM=m exports (fleet run --kcfg kvmmod builds them)"; return 0
    fi
    local xp=() xa
    for xa in ${extra_ar[@]+"${extra_ar[@]}"}; do xp+=(--extra-archive "$xa"); done
    python3 "$HERE/kmodpost.py" lib "$arch" "kmod-$dash" "$SPEC" "$lib" "$NM" ${xp[@]+"${xp[@]}"} || return 1
    for v in "${variants[@]}"; do
        elf="$OUT/$v-$name.elf"
        "$LLD" -flavor gnu -static -nostdlib --gc-sections -z max-page-size=4096 -z norelro --build-id=none \
            --no-undefined -T "$HERE/kmod.ld" --defsym=SLOT_BASE="$base" --defsym=SLOT_SIZE="$size" \
            "$OUT/ksyms-$v.ld" -u kmod_init -e kmod_init "$lib" ${extra_ar[@]+"${extra_ar[@]}"} -o "$elf" 2>"$OUT/ld-$name.log" \
            || { grep -E 'undefined symbol' "$OUT/ld-$name.log" | sort -u | head -n 10 >&2; echo "kmod-build: link of $name ($v) failed" >&2; return 1; }
        id="$(bid_of $v)"
        d="$OUT/initrd/lib/modules/$id"
        python3 "$HERE/kmodpost.py" elf "$arch" "$elf" "$d/$name.kmod" "$OUT/ksyms-$v.ld.buildid" "$OBJDUMP" \
            --alias "$OUT/alias-$v" || return 1
        "$CHECK" "$d/$name.kmod" "$arch" "$id" || return 1
        cp "$d/$name.kmod" "$OUT/rootfs/lib/modules/$id/$name.kmod" || return 1
        # [package.metadata.kmod] softdep = ["other_module"]: loaded before this one (modules.softdep, `name: dep dep`).
        python3 - "$ROOT/modules/$dash/Cargo.toml" "$name" >>"$OUT/softdep-$v" <<'PY' || return 1
import sys, tomllib
m = tomllib.load(open(sys.argv[1], "rb")).get("package", {}).get("metadata", {}).get("kmod", {})
d = [x.replace("-", "_") for x in m.get("softdep", [])]
if d: print(sys.argv[2] + ": " + " ".join(d))
PY
    done
}

# CONFIG_MODULES_ON_ROOT: which modules the initrd keeps is decided after all are staged (split.py).
kcfg="$ROOT/target/kconfig-$arch/.config"
on_root=n; initrd_extra=""
if [[ -f "$kcfg" ]] && grep -q '^CONFIG_MODULES_ON_ROOT=y' "$kcfg"; then
    on_root=y
    initrd_extra="$(sed -n 's/^CONFIG_INITRD_MODULES="\(.*\)"$/\1/p' "$kcfg")"
fi

# The names of modules/BOOT that count for this build (split.py knows the words that may follow a name).
bootf="${LEANDROS_BOOT_FILE:-$ROOT/modules/BOOT}"
boot=""
[[ ! -f "$bootf" ]] || boot="$(python3 "$HERE/split.py" boot "$arch" "$on_root" "$bootf")"

failed=""
covers=()   # dep-info of the modules compiled now (a kept tree also has those of modules it no longer builds)
for name in $names; do
    build_one "$name" || failed="$failed $name"
done

for v in "${variants[@]}"; do
    id="$(bid_of $v)"
    sort -u "$OUT/alias-$v" > "$OUT/initrd/lib/modules/$id/modules.alias"
    cp "$OUT/initrd/lib/modules/$id/modules.alias" "$OUT/rootfs/lib/modules/$id/modules.alias"
    # modules.load = modules/BOOT (only =m names that were built, in BOOT order) then $KMOD_AUTOLOAD;
    # duplicates dropped WITHOUT sorting (the order is the root-disk probe order).
    load="$OUT/initrd/lib/modules/$id/modules.load"
    : > "$load"
    for m in $boot; do
        case " $names " in *" $m "*) echo "$m" >> "$load";; esac
    done
    for m in ${KMOD_AUTOLOAD:-}; do echo "$m" >> "$load"; done
    # KMOD_TEST: testblob.sh staged kmodtest.kmod here and listed it; keep it autoloaded (kmodctltest needs it).
    [[ "${KMOD_TEST:-}" == "1" && -f "$OUT/initrd/lib/modules/$id/kmodtest.kmod" ]] && echo kmodtest >> "$load"
    awk '!seen[$0]++' "$load" > "$load.tmp" && mv "$load.tmp" "$load"
    [[ -s "$load" ]] || rm -f "$load"
    rm -f "$OUT/alias-$v"
    if [[ -s "$OUT/softdep-$v" ]]; then
        sort -u "$OUT/softdep-$v" > "$OUT/initrd/lib/modules/$id/modules.softdep"
        cp "$OUT/initrd/lib/modules/$id/modules.softdep" "$OUT/rootfs/lib/modules/$id/modules.softdep"
    fi
    rm -f "$OUT/softdep-$v"
    if [[ "$on_root" == y ]]; then
        python3 "$HERE/split.py" apply "$OUT/initrd/lib/modules/$id" "$OUT/rootfs/lib/modules/$id" --names "$names" \
            --boot "$boot" --load "${KMOD_AUTOLOAD:-}" --extra "$initrd_extra" || failed="$failed (split)"
    fi
done
# Every source the compiler read has to be in the digest that names the modules' directory (digest.sh).
if [[ ${#covers[@]} -gt 0 ]] && ! "$HERE/digest.sh" "$arch" "${covers[@]}"; then failed="$failed (undeclared module inputs)"; fi
echo "kmod-build: staged $OUT"
if [[ -n "$failed" ]]; then echo "kmod-build: FAILED ($arch):$failed" >&2; exit 1; fi
echo "kmod-build: OK ($arch):" $names
