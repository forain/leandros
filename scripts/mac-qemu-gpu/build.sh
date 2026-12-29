#!/usr/bin/env bash
. "$(cd "$(dirname "$0")/.." && pwd)/lib/netretry.sh"
# Build a standalone, CLI-driven QEMU for Apple Silicon macOS with host-GPU
# virgl rendering: HVF + virtio-gpu-gl / virtio-vga-gl, virglrenderer on
# ANGLE (OpenGL ES over Metal), egl-headless for offscreen use (pixels over
# VNC: a GL scanout has no surface for QMP screendump). Homebrew's qemu has no
# virglrenderer and no *-gl devices; this does not use UTM's app or binaries.
#
#   GL stack:  guest Mesa virgl -> virtio-gpu-gl -> virglrenderer 1.3.0
#              (patched: eventfd stand-in, so fences retire on virgl's thread;
#              integer-typed vertex inputs on GLES hosts)
#              -> libepoxy 1.5.10 (patched: EGL on macOS) -> ANGLE libEGL/
#              libGLESv2 (Metal backend, built here from source) -> Metal
#   QEMU:      11.1.1 + one patch to ui/egl-helpers.c: an ANGLE EGL display
#              on macOS (egl-headless gets a context without GBM), and a
#              BGRA_EXT readback texture (strict ES rejects RGBA+BGRA, which
#              made every egl-headless frame black)
#
# ANGLE-on-Vulkan variant (--angle-vulkan): ANGLE also gets its Vulkan backend
# over MoltenVK, and QEMU defaults ANGLE to it.  ANGLE's Metal backend stops at
# OpenGL ES 3.0 (upstream too), so the guest's virgl reports ES 3.0 and has no
# SSBOs; wgpu/iced need ES 3.1 + storage buffers.  ANGLE-Vulkan-MoltenVK
# reaches ES 3.1 (19 vertex / 23 fragment SSBOs on an M4 Max) once its ES 2.0
# cap for the missing VK_EXT_provoking_vertex is lifted on Apple
# (patches/angle-vulkan-moltenvk.patch: flat varyings take the first vertex).
# Installs to its own prefix/work dir unless LEANDROS_QEMU_PREFIX/_WORK are set.
# Runtime ANGLE backend is still switchable: ANGLE_DEFAULT_PLATFORM=metal|vulkan.
# run-qemu.sh and driver.py prefer ~/.local/qemu-gpu-gles31 over ~/.local/qemu-gpu
# when both exist, and set VK_DRIVER_FILES to Homebrew's MoltenVK ICD for it.
#
# Usage: scripts/mac-qemu-gpu/build.sh [--angle-vulkan] [--force] [stage...]
#   stages: gn angle epoxy virgl qemu   (default: all, in order; each stage is
#           skipped when its stamp exists — pass --force to rebuild)
#           venus: EXPERIMENTAL extra QEMU in $PREFIX-venus (see stage_venus)
# Env:    LEANDROS_QEMU_PREFIX  install prefix   (default ~/.local/qemu-gpu)
#         LEANDROS_QEMU_WORK    sources + builds (default ~/.cache/leandros-qemu-gpu)
#         SDKROOT               (default: newest CLT SDK that has libc++ headers)
#         --angle-vulkan changes the defaults to ~/.local/qemu-gpu-gles31 and
#         ~/.cache/leandros-qemu-gpu-gles31, and also needs
#         `brew install molten-vk vulkan-loader` (runtime dependencies)
# Host needs: Command Line Tools (no Xcode required), Homebrew with
#   meson ninja pkgconf python3 glib pixman libslirp libpng jpeg-turbo zstd
#   libusb snappy lzo gnutls capstone dtc
# Everything installs under the prefix; nothing touches Homebrew or /usr/local.
set -euo pipefail

ANGLE_VK=0
for a in "$@"; do [ "$a" = --angle-vulkan ] && ANGLE_VK=1; done
if [ "$ANGLE_VK" = 1 ]; then
    PREFIX="${LEANDROS_QEMU_PREFIX:-$HOME/.local/qemu-gpu-gles31}"
    WORK="${LEANDROS_QEMU_WORK:-$HOME/.cache/leandros-qemu-gpu-gles31}"
else
    PREFIX="${LEANDROS_QEMU_PREFIX:-$HOME/.local/qemu-gpu}"
    WORK="${LEANDROS_QEMU_WORK:-$HOME/.cache/leandros-qemu-gpu}"
fi
HERE="$(cd "$(dirname "$0")" && pwd)"
PATCHES="$HERE/patches"
NCPU="$(sysctl -n hw.ncpu)"
FORCE=0

# ── pinned sources ──────────────────────────────────────────────────────────
QEMU_VER=11.1.1
QEMU_URL=https://download.qemu.org/qemu-$QEMU_VER.tar.xz
QEMU_SHA=079ffbff8a7111bbc89022107cbabf3bbfd614d5fc9d7cc675991196aca12482
VIRGL_VER=1.3.0
VIRGL_REPO=https://gitlab.freedesktop.org/virgl/virglrenderer.git
# A commit, not the tag's archive: GitLab packs archives anew, so their checksum changes.
VIRGL_COMMIT=ca50e008863837e094747a69974dde3ae148aeaa
EPOXY_VER=1.5.10
EPOXY_URL=https://github.com/anholt/libepoxy/archive/refs/tags/$EPOXY_VER.tar.gz
EPOXY_SHA=a7ced37f4102b745ac86d6a70a9da399cc139ff168ba6b8002b4d8d43c900c15
# Experimental Venus (see `venus` stage): UTM's virglrenderer fork, which ports
# vkr to macOS (no epoll/memfd/eventfd), over MoltenVK from Homebrew.
VENUS_VIRGL_REPO=https://github.com/utmapp/virglrenderer.git
VENUS_VIRGL_COMMIT=5d26f605f50f8e22002ec6db5fb775e1992d4e96
GN_REPO=https://gn.googlesource.com/gn
GN_COMMIT=2dfb8cbd3b749242ee4492a7f15eba6889d52c7f
# ANGLE: the same revision + dependency set as MacPorts' angle 2.1.28727
# (chromium stable), fetched as GitHub tarballs — no depot_tools, no Xcode.
ANGLE_REV=72b8f72a7587ec776d7d2a57d275a6e9b1781b1d
ANGLE_POS=28727
ANGLE_DEPS=(
  # name  url  sha256  dest (relative to the ANGLE tree)
  "angle https://github.com/google/angle/archive/$ANGLE_REV.tar.gz 658f054a48f0a45d0817307448a006450e36b472f77cd44c92fa484432c2b45c ."
  "build https://github.com/gsource-mirror/chromium-src-build/archive/18940f0d92f236dd7b8672516700afa2b1f3d123.tar.gz e481a6d424cb9ca66b8fe7592924346d31658360998d6d246bcb7369b9df09a1 build"
  "testing https://github.com/gsource-mirror/chromium-src-testing/archive/491a1efb39359ee1e82d063ab3c32016f2fee111.tar.gz 5a1957de8ad7ffdc7925ae2d6dc0bcea36779ca2b0839b31b0be8c0a6b26b0ad testing"
  "crjsoncpp https://github.com/gsource-mirror/chromium-src-third_party-jsoncpp/archive/f62d44704b4da6014aa231cfc116e7fd29617d2a.tar.gz 7360eff9ce58208c68da260db23bdc29bbc00c769905af10aa45af0dd308aba4 third_party/jsoncpp"
  "rust https://github.com/gsource-mirror/chromium-src-third_party-rust/archive/4dec6f65bcb34c4c289736b0e6fd571b35c6c665.tar.gz afd7eec4003255bad8a37b8f557e7bd508e1ec3eb5b2e37027098dae417c1a69 third_party/rust"
  "zlib https://github.com/gsource-mirror/chromium-src-third_party-zlib/archive/5eb4d7ed380f214e7a0a23c18f629048d3ba9e00.tar.gz 1bd98d6024de834deb46caf5087b5d5408a94cd2d6cdf8d508ce1e7f9ddefead third_party/zlib"
  "spvh https://github.com/KhronosGroup/SPIRV-Headers/archive/496543121ce6419f23d6fa5d7194ba66c36212d2.tar.gz a9bb9c48713245eacf97cc539b6f1d45405a92d8813f8b82e635f0a085ee9898 third_party/spirv-headers/src"
  "spvt https://github.com/KhronosGroup/SPIRV-Tools/archive/b40380bfa431d028fb7ca8eb375e4d21ea98a70e.tar.gz ebc06345ece01d6c7ec0b3d0c9f6a27eb2e59ac4d97376f5e4d5ca38abf096c7 third_party/spirv-tools/src"
  "vkh https://github.com/KhronosGroup/Vulkan-Headers/archive/31386378257ac8653ce5b32c93baec385259ebbe.tar.gz efe79256adb6f2a5112bdcd03712d3aeb59a2e1a54a9e97650223dfe57b12067 third_party/vulkan-headers/src"
  "astc https://github.com/ARM-software/astc-encoder/archive/2319d9c4d4af53a7fc7c52985e264ce6e8a02a9b.tar.gz 8b5068ef28a8db1cb354d89d9cefd19d43eddfc72c3468fce7ebb92b2431d4c4 third_party/astc-encoder/src"
  "jsoncpp https://github.com/open-source-parsers/jsoncpp/archive/42e892d96e47b1f6e29844cc705e148ec4856448.tar.gz 0b40e4598d68d3dbd8cab90b249e18f1363ecc694c38f727851f4db34b6887ec third_party/jsoncpp/source"
)
# --angle-vulkan only (pins from ANGLE's DEPS at $ANGLE_REV). Chromium's VMA
# commit carries its BUILD.gn and exists only on googlesource: git, by hash.
ANGLE_VK_DEPS=(
  "vul https://github.com/KhronosGroup/Vulkan-Utility-Libraries/archive/634022187b2cd1e02e4793e75cdc569ed90e1f51.tar.gz a995530e9761333daa8cc63a2a7b4ed3f2d008258214ad5a16eb15d17666e3b6 third_party/vulkan-utility-libraries/src"
)
SLIRP_VER=4.9.8
SLIRP_URL=https://gitlab.freedesktop.org/slirp/libslirp/-/archive/v$SLIRP_VER/libslirp-v$SLIRP_VER.tar.gz
SLIRP_SHA=8e6419aba575d9b35a188ae3c1f2c4ba5140469100823561122bd890e5b94bae
ANGLE_VMA_REPO=https://chromium.googlesource.com/external/github.com/GPUOpen-LibrariesAndSDKs/VulkanMemoryAllocator
ANGLE_VMA_COMMIT=7e55b011e16182fc349149abbd3aaf3b1db46421

# ── toolchain ───────────────────────────────────────────────────────────────
[ "$(uname -s)/$(uname -m)" = "Darwin/arm64" ] || { echo "Apple Silicon macOS only" >&2; exit 1; }
if [ -z "${SDKROOT:-}" ]; then
    # The CLT "MacOSX.sdk" symlink may point at an SDK whose libc++ headers or
    # .tbd stubs are broken (seen: MacOSX27.0 "tapi error: malformed file");
    # prefer the newest 26.x SDK that has libc++ headers.
    for s in /Library/Developer/CommandLineTools/SDKs/MacOSX26*.sdk \
             /Library/Developer/CommandLineTools/SDKs/MacOSX*.sdk; do
        [ -f "$s/usr/include/c++/v1/map" ] && { SDKROOT="$s"; break; }
    done
fi
# Build against a private snapshot of that SDK: a Command Line Tools update
# replaces /Library/Developer/CommandLineTools/SDKs in place, and a build that
# straddles one fails mid-way ("library 'System' not found").
mkdir -p "$WORK/sdk"
SDKROOT="$(cd "$SDKROOT" && pwd -P)"
_snap="$WORK/sdk/$(basename "$SDKROOT")"
if [ ! -e "$_snap/usr/lib/libSystem.tbd" ]; then
    rsync -a "$SDKROOT/" "$_snap/"
fi
SDKROOT="$_snap"
export SDKROOT
export CC=/usr/bin/clang CXX=/usr/bin/clang++ OBJC=/usr/bin/clang
export MACOSX_DEPLOYMENT_TARGET=14.0
BREW="$(brew --prefix)"
export PATH="$BREW/bin:/usr/bin:/bin:/usr/sbin:/sbin"
# in-place sed that works with both BSD and GNU sed
sed_i() { if sed --version >/dev/null 2>&1; then sed -i "$@"; else sed -i '' "$@"; fi; }
# the build tools (meson, gn, ANGLE scripts) need python3 >= 3.11; the CLT
# python3 is 3.9. Fall back to a Homebrew python on a private shim dir.
_pyok() { "$1" -c 'import sys; sys.exit(sys.version_info < (3, 11))' 2>/dev/null; }
if ! _pyok python3; then
    for _p in python3.13 python3.12 python3.11; do
        if _pyok "$BREW/bin/$_p"; then
            mkdir -p "$WORK/pyshim"; ln -sf "$BREW/bin/$_p" "$WORK/pyshim/python3"
            export PATH="$WORK/pyshim:$PATH"; break
        fi
    done
    _pyok python3 || { echo "python3 >= 3.11 required (brew install python@3.13)" >&2; exit 1; }
fi
export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig:$BREW/lib/pkgconfig:$BREW/share/pkgconfig"
mkdir -p "$WORK/dl" "$PREFIX/lib"
echo "prefix=$PREFIX work=$WORK SDKROOT=$SDKROOT"

fetch() { # url sha256 file
    local f="$WORK/dl/$3"
    if [ ! -f "$f" ]; then net_curl -fsSL --retry 3 -o "$f.part" "$1"; mv "$f.part" "$f"; fi
    echo "$2  $f" | shasum -a 256 -c --status || { echo "checksum mismatch: $f" >&2; exit 1; }
}
unpack() { # file dest
    rm -rf "$2"; mkdir -p "$2"; tar xf "$WORK/dl/$1" -C "$2" --strip-components=1
}
stamp() { [ "$FORCE" = 0 ] && [ -f "$WORK/.stamp-$1" ]; }
done_stamp() { touch "$WORK/.stamp-$1"; echo "== $1 done"; }

stage_gn() {
    stamp gn && return 0
    rm -rf "$WORK/gn"; net_git clone -q "$GN_REPO" "$WORK/gn"
    git -C "$WORK/gn" checkout -q "$GN_COMMIT"
    (cd "$WORK/gn" && AR=/usr/bin/ar python3 build/gen.py >/dev/null && ninja -C out gn)
    done_stamp gn
}

stage_angle() {
    stamp angle && return 0
    local src="$WORK/angle" d name url sha dest
    for d in "${ANGLE_DEPS[@]}"; do
        read -r name url sha dest <<<"$d"; fetch "$url" "$sha" "angle-$name.tgz"
    done
    unpack angle-angle.tgz "$src"
    for d in "${ANGLE_DEPS[@]:1}"; do
        read -r name url sha dest <<<"$d"; unpack "angle-$name.tgz" "$src/$dest"
    done
    if [ "$ANGLE_VK" = 1 ]; then
        for f in molten-vk vulkan-loader; do
            [ -d "$BREW/opt/$f" ] || { echo "angle-vulkan: brew install $f" >&2; exit 1; }
        done
        for d in "${ANGLE_VK_DEPS[@]}"; do
            read -r name url sha dest <<<"$d"; fetch "$url" "$sha" "angle-$name.tgz"
            unpack "angle-$name.tgz" "$src/$dest"
        done
        local vma="$WORK/dl/angle-vma.git"
        if [ "$(git -C "$vma" rev-parse HEAD 2>/dev/null)" != "$ANGLE_VMA_COMMIT" ]; then
            rm -rf "$vma"; git init -q "$vma"
            git -C "$vma" fetch -q --depth 1 "$ANGLE_VMA_REPO" "$ANGLE_VMA_COMMIT"
            git -C "$vma" checkout -q FETCH_HEAD
        fi
        rm -rf "$src/third_party/vulkan_memory_allocator"
        git -C "$vma" archive --prefix=vulkan_memory_allocator/ HEAD | tar x -C "$src/third_party"
    fi
    cp "$PATCHES/angle-macports/gclient_args.gni" "$src/build/config/"
    (cd "$src"
     for p in patch-commit-id.diff patch-apple-toolchain.diff patch-src-common-platform.diff; do
         patch -s -p0 < "$PATCHES/angle-macports/$p"
     done
     patch -s -p1 < "$PATCHES/angle-clt-no-xcode.patch"
     sed_i "s|@COMMIT_POSITION@|$ANGLE_POS|" src/commit_id.py
     local vkargs="angle_enable_vulkan=false"
     if [ "$ANGLE_VK" = 1 ]; then
         patch -s -p1 < "$PATCHES/angle-vulkan-moltenvk.patch"
         sed_i "s|@ANGLE_VULKAN_LOADER@|$BREW/opt/vulkan-loader/lib/libvulkan.1.dylib|" \
             src/common/vulkan/libvulkan_loader.cpp
         vkargs="angle_enable_vulkan=true angle_use_custom_libvulkan=false
            angle_enable_swiftshader=false angle_enable_vulkan_validation_layers=false"
     fi
     "$WORK/gn/out/gn" gen out --script-executable=python3 --args="
        mac_sdk_min=\"14.0\" mac_deployment_target=\"14.0\" target_cpu=\"arm64\"
        install_prefix=\"$PREFIX\"
        is_official_build=true is_clang=false use_custom_libcxx=false
        treat_warnings_as_errors=false fatal_linker_warnings=false
        enable_rust=false angle_build_tests=false
        angle_enable_metal=true angle_enable_gl=true $vkargs"
     ANGLE_UPSTREAM_HASH="${ANGLE_REV:0:12}" ninja -C out angle
     ninja -C out install_angle >/dev/null)
    local f
    for f in libEGL libGLESv2; do
        install_name_tool -id "$PREFIX/lib/$f.dylib" "$PREFIX/lib/$f.dylib"
    done
    # GLES 1 is never used (virglrenderer needs ES 3), and its load command
    # has no header room for an absolute libGLESv2 path: drop it.
    rm -f "$PREFIX/lib/libGLESv1_CM.dylib" "$PREFIX/lib/pkgconfig/glesv1_cm.pc"
    # ANGLE installs headers the rest of the stack must not pick up
    rm -rf "$PREFIX/include/"{CL,GLX,WGL,GLSLANG,vulkan,platform} "$PREFIX/include/"*.h
    sed_i "s|^prefix=.*|prefix=$PREFIX|" "$PREFIX/lib/pkgconfig/"{egl,glesv2}.pc
    done_stamp angle
}

stage_epoxy() {
    stamp epoxy && return 0
    fetch "$EPOXY_URL" "$EPOXY_SHA" "libepoxy-$EPOXY_VER.tar.gz"
    unpack "libepoxy-$EPOXY_VER.tar.gz" "$WORK/libepoxy"
    (cd "$WORK/libepoxy"
     patch -s -p1 < "$PATCHES/libepoxy-1.5.10-angle-macos.patch"
     # dlopen ANGLE by absolute path: no DYLD_* environment needed at runtime
     sed_i "s|@ANGLE_LIBDIR@|$PREFIX/lib/|" src/dispatch_common.c
     meson setup build --prefix="$PREFIX" --buildtype=release \
        -Degl=yes -Dglx=no -Dx11=false -Dtests=false \
        -Dc_args="-I$PREFIX/include" >/dev/null
     meson compile -C build && meson install -C build >/dev/null)
    done_stamp epoxy
}

stage_virgl() {
    stamp virgl && return 0
    rm -rf "$WORK/virglrenderer"
    net_git clone -q --depth 1 --branch "$VIRGL_VER" "$VIRGL_REPO" "$WORK/virglrenderer"
    git -C "$WORK/virglrenderer" checkout -q "$VIRGL_COMMIT"
    # eventfd stand-in (an O_RDWR FIFO) so VIRGL_RENDERER_THREAD_SYNC works:
    # fences retire from virgl's sync thread instead of QEMU's 10 ms poll
    (cd "$WORK/virglrenderer" && patch -s -p1 < "$PATCHES/virglrenderer-1.3.0-macos-eventfd.patch")
    # type vertex inputs / fragment outputs as int where the formats are (the
    # "VIRGL_USE_INTEGER" path) on every GLES host: ANGLE does not reinterpret
    # a float-declared input fed integer data, so wgpu text drew one glyph
    (cd "$WORK/virglrenderer" && patch -s -p1 < "$PATCHES/virglrenderer-1.3.0-gles-integer-attribs.patch")
    # no triangle fans: ANGLE-on-Vulkan passes them to MoltenVK, which draws
    # only the first triangle of each (half of every shader blit, and of the
    # guest's fan-drawn clears, came out unwritten = magenta on this stack)
    (cd "$WORK/virglrenderer" && patch -s -p1 < "$PATCHES/virglrenderer-1.3.0-no-triangle-fans.patch")
    # a fence whose sync object cannot be created (host GL context lost: on
    # macOS after the Metal GPU watchdog kills command buffers and IOGPU stops
    # taking the process's work) retires instead of being dropped, so QEMU
    # still answers the guest's fenced commands and the guest does not hang
    (cd "$WORK/virglrenderer" && patch -s -p1 < "$PATCHES/virglrenderer-1.3.0-retire-fences-on-context-loss.patch")
    # virglrenderer's code generators want PyYAML
    [ -x "$WORK/venv/bin/python3" ] || python3 -m venv "$WORK/venv"
    "$WORK/venv/bin/pip" -q install pyyaml
    (cd "$WORK/virglrenderer"
     PATH="$WORK/venv/bin:$PATH" meson setup build --prefix="$PREFIX" --buildtype=release \
        -Dplatforms=egl -Dtests=false -Dvenus=false \
        -Dc_args="-I$PREFIX/include" >/dev/null
     PATH="$WORK/venv/bin:$PATH" meson compile -C build && meson install -C build >/dev/null)
    done_stamp virgl
}

# libslirp built from source with a macOS patch: on a non-Linux host there is
# no IP_RECVERR, so stock slirp never learns that a UDP destination refused
# the datagram and never sends the guest an ICMP port-unreachable. The patch
# connect()s the per-flow UDP socket so the kernel reports ECONNREFUSED.
stage_slirp() {
    stamp slirp && return 0
    fetch "$SLIRP_URL" "$SLIRP_SHA" "libslirp-$SLIRP_VER.tar.gz"
    unpack "libslirp-$SLIRP_VER.tar.gz" "$WORK/libslirp"
    (cd "$WORK/libslirp" && patch -s -p1 < "$PATCHES/libslirp-$SLIRP_VER-macos-udp-refused.patch")
    (cd "$WORK/libslirp"
     meson setup build --prefix="$PREFIX" --buildtype=release --default-library=shared >/dev/null
     meson compile -C build && meson install -C build >/dev/null)
    done_stamp slirp
}

qemu_build() { # <build dir name> <install prefix>
    (cd "$WORK/qemu"
     rm -rf "$1" && mkdir -p "$1" && cd "$1"
     ../configure --prefix="$2" \
        --target-list=aarch64-softmmu,x86_64-softmmu \
        --enable-hvf --enable-cocoa --enable-opengl --enable-virglrenderer \
        --enable-slirp --enable-vnc --enable-png --enable-zstd \
        --disable-sdl --disable-gtk --disable-docs --disable-werror \
        --extra-cflags="-I$PREFIX/include" --extra-ldflags="-L$PREFIX/lib"
     make -j"$NCPU" && make install >/dev/null)
}

stage_qemu() {
    stamp qemu && return 0
    [ -f "$WORK/.stamp-slirp" ] || stage_slirp
    fetch "$QEMU_URL" "$QEMU_SHA" "qemu-$QEMU_VER.tar.xz"
    unpack "qemu-$QEMU_VER.tar.xz" "$WORK/qemu"
    (cd "$WORK/qemu" && patch -s -p1 < "$PATCHES/qemu-11.1-egl-angle-macos.patch")
    if [ "$ANGLE_VK" = 1 ]; then # ANGLE's default backend: Vulkan (ES 3.1)
        sed_i 's|g_setenv("ANGLE_DEFAULT_PLATFORM", "metal", FALSE)|g_setenv("ANGLE_DEFAULT_PLATFORM", "vulkan", FALSE)|' \
            "$WORK/qemu/ui/egl-helpers.c"
        grep -q '"ANGLE_DEFAULT_PLATFORM", "vulkan"' "$WORK/qemu/ui/egl-helpers.c"
    fi
    qemu_build build "$PREFIX"
    done_stamp qemu
}

# EXPERIMENTAL, not part of the default stages. A second QEMU in
# "$PREFIX-venus" whose virglrenderer has Venus. Reaches: venus capset, a
# Venus context, host-visible ring blobs mapped into the guest. Stops at: the
# render server rejects the guest's first command, vkCreateInstance ("CS
# error"), so zink/vktest fail. Needs `brew install molten-vk vulkan-loader`.
stage_venus() {
    stamp venus && return 0
    [ -f "$WORK/.stamp-qemu" ] || { echo "venus: build the qemu stage first" >&2; exit 1; }
    for f in molten-vk vulkan-loader; do
        [ -d "$BREW/opt/$f" ] || { echo "venus: brew install $f" >&2; exit 1; }
    done
    local src="$WORK/virglrenderer-venus"
    [ -d "$src/.git" ] || net_git clone -q "$VENUS_VIRGL_REPO" "$src"
    git -C "$src" checkout -q "$VENUS_VIRGL_COMMIT"
    (cd "$src" && rm -rf build
     PATH="$WORK/venv/bin:$PATH" meson setup build --prefix="$PREFIX-venus" --buildtype=release \
        -Dplatforms=egl -Dtests=false -Dvenus=true -Dneptune=false -Dvtest=false \
        -Dcheck-gl-errors=false -Dvulkan-dload=false -Drender-server-mode=process \
        -Dc_args="-I$PREFIX/include" >/dev/null
     PATH="$WORK/venv/bin:$PATH" meson compile -C build && meson install -C build >/dev/null)
    PKG_CONFIG_PATH="$PREFIX-venus/lib/pkgconfig:$PKG_CONFIG_PATH" qemu_build build-venus "$PREFIX-venus"
    done_stamp venus
}

STAGES=()
for a in "$@"; do
    case "$a" in
        --force) FORCE=1 ;;
        --angle-vulkan) ;;
        gn|angle|epoxy|virgl|slirp|qemu|venus) STAGES+=("$a") ;;
        *) echo "unknown stage/flag: $a" >&2; exit 2 ;;
    esac
done
[ ${#STAGES[@]} -gt 0 ] || STAGES=(gn angle epoxy virgl slirp qemu)
for s in "${STAGES[@]}"; do "stage_$s"; done

cat <<EOF
== installed: $PREFIX/bin/qemu-system-aarch64 (+ x86_64)
   check:  $PREFIX/bin/qemu-system-aarch64 -device help | grep -- -gl
   run:    LEANDROS_QEMU_PREFIX=$PREFIX ./scripts/run-qemu.sh aarch64   (auto-detected at the default prefix)
EOF
