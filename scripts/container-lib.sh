# container-lib.sh — sourced (POSIX sh) by scripts/build-all.sh and the
# Alpine-staged ports (ports/firefox, ports/portal, ports/pipewire, ports/mesa,
# ports/nvk-tests).
#
# Ports do not call podman/docker directly any more: they run their Alpine
# step through leandros_alpine_run (bottom of this file), which has two
# backends -- a container on the host, and a chroot'ed Alpine root staged with
# apk.static when the build runs inside LeandrOS itself.
#
# Why: `docker info` against a wedged Docker Desktop never returns, and every
# port used it as its "is the daemon up?" probe, so one hung daemon hung the
# whole build-all forever. Everything here is bounded.
#
#   leandros_pick_container   sets CT to podman or docker — the first one that
#                             answers `info` within LEANDROS_CT_TIMEOUT seconds
#                             (default 20), podman first. LEANDROS_CONTAINER=
#                             podman|docker skips the probe and uses that tool;
#                             LEANDROS_CONTAINER=none means "no container".
#                             Returns 1 (CT empty) when nothing answers; the
#                             reason is in CT_WHY. The verdict is cached in
#                             LEANDROS_CONTAINER (exported) so later ports in
#                             the same build-all run do not probe again.
#   leandros_port_reuse PORTDIR ARCH NAME
#                             makes PORTDIR/out/ARCH usable without a container:
#                             keeps a complete (.stamp'ed) tree that is already
#                             there, even if stale, else copies the newest packaged tree
#                             from (1) the main checkout of this repository
#                             (worktrees share it) or (2) $LEANDROS_ARTIFACTS/
#                             NAME-out/ARCH. Only trees with a .stamp count.
#                             The copy keeps its old .stamp mtime, so the next
#                             build still sees the port as stale and retries the
#                             container when one is reachable.

# Run "$@" with a wall-clock bound of $1 seconds. 124 on timeout (like
# timeout(1), which macOS lacks by default). Output goes where the caller sends it.
leandros_bounded() {
  _lb_secs=$1; shift
  "$@" &
  _lb_pid=$!
  _lb_ticks=0
  while kill -0 "$_lb_pid" 2>/dev/null; do
    if [ "$_lb_ticks" -ge $((_lb_secs * 10)) ]; then
      kill "$_lb_pid" 2>/dev/null
      sleep 1
      kill -9 "$_lb_pid" 2>/dev/null
      wait "$_lb_pid" 2>/dev/null
      return 124
    fi
    sleep 0.1
    _lb_ticks=$((_lb_ticks + 1))
  done
  wait "$_lb_pid"
}

leandros_pick_container() {
  CT=""
  CT_WHY=""
  case "${LEANDROS_CONTAINER:-}" in
    none) CT_WHY="LEANDROS_CONTAINER=none"; return 1 ;;
    podman|docker)
      if command -v "$LEANDROS_CONTAINER" >/dev/null 2>&1; then
        CT=$LEANDROS_CONTAINER; return 0
      fi
      CT_WHY="LEANDROS_CONTAINER=$LEANDROS_CONTAINER is not installed"; return 1 ;;
  esac
  _pc_t=${LEANDROS_CT_TIMEOUT:-20}
  for _pc_tool in podman docker; do
    command -v "$_pc_tool" >/dev/null 2>&1 || continue
    _pc_rc=0
    leandros_bounded "$_pc_t" "$_pc_tool" info >/dev/null 2>&1 || _pc_rc=$?
    if [ "$_pc_rc" = 0 ]; then
      CT=$_pc_tool
      LEANDROS_CONTAINER=$CT; export LEANDROS_CONTAINER
      return 0
    fi
    if [ "$_pc_rc" = 124 ]; then
      CT_WHY="${CT_WHY}${CT_WHY:+; }'$_pc_tool info' did not answer within ${_pc_t} s (daemon hung?)"
    else
      CT_WHY="${CT_WHY}${CT_WHY:+; }'$_pc_tool info' failed (rc $_pc_rc: daemon/machine not running)"
    fi
  done
  [ -n "$CT_WHY" ] || CT_WHY="neither podman nor docker is installed"
  LEANDROS_CONTAINER=none; export LEANDROS_CONTAINER
  return 1
}

# leandros_port_srchash PORTDIR: content hash of every file of the port outside
# out/ (paths + bytes, mtime-independent: a fresh git checkout touches every file).
leandros_port_srchash() {
  # An Alpine-staged port (has build-in-alpine.sh) is also a function of the
  # image's Alpine lock (release + pins): fold its hash in, so a release bump can
  # never reuse a tree built from the old one.
  _ps_lock=""
  if [ -f "$1/build-in-alpine.sh" ] && [ -f "$1/../alpine/toolchain.lock" ]; then
    _ps_lock=$( { sha256sum "$1/../alpine/toolchain.lock" 2>/dev/null || shasum -a 256 "$1/../alpine/toolchain.lock"; } | cut -d' ' -f1)
  fi
  # What its container installs: this port's lines of <arch>.portlock (scripts/alpine-lock.py portlock).
  _ps_pkgs=""
  if [ -f "$1/build-in-alpine.sh" ]; then
    _ps_pkgs=$( _g=$(basename "$1"); for _a in aarch64 x86_64; do
      [ -f "$1/../alpine/$_a.portlock" ] && awk -v g="$_g" -v a="$_a" '$1 == "pkg" { n = split($2, t, ","); for (i = 1; i <= n; i++) if (t[i] == g) print a, $3, $4, $7 }' "$1/../alpine/$_a.portlock"
    done | { sha256sum 2>/dev/null || shasum -a 256; } | cut -d' ' -f1)
  fi
  # The installer links the shared crates lib/instsetup and lib/shadowhash: a change
  # there must never reuse a stale installer binary.
  _ps_extra=""
  case "$(basename "$1")" in leandros-installer|cosmic*)
    _ps_extra=$( for _d in "$1/../../lib/instsetup" "$1/../../lib/shadowhash"; do
      [ -d "$_d" ] && ( cd "$_d" && { git ls-files . 2>/dev/null || find . -type f; } | grep -v '^target/' | LC_ALL=C sort | while IFS= read -r f; do printf '%s\n' "$f"; cat "$f"; done )
    done | { sha256sum 2>/dev/null || shasum -a 256; } | cut -d' ' -f1) ;;
  esac
  ( cd "$1" && { if git rev-parse --is-inside-work-tree >/dev/null 2>&1 && [ -n "$(git ls-files . | head -n 1)" ]; then
        git ls-files . | grep -v '^out/' | sed 's|^|./|'; else find . -path ./out -prune -o -type f -print; fi; } | LC_ALL=C sort \
      | { while IFS= read -r f; do printf '%s\n' "$f"; cat "$f"; done; [ -z "$_ps_lock" ] || printf 'alpine-lock %s\n' "$_ps_lock"; [ -z "$_ps_pkgs" ] || printf 'port-packages %s\n' "$_ps_pkgs"; [ -z "$_ps_extra" ] || printf 'shared-libs %s\n' "$_ps_extra"; } \
      | { sha256sum 2>/dev/null || shasum -a 256; } | cut -d' ' -f1 )
}

# leandros_port_record PORTDIR ARCH: after a successful build, record the source
# hash the tree was built from, so any machine can prove the tree is current.
leandros_port_record() {
  [ -d "$1/out/$2" ] || return 1
  # An out tree holding only dotfiles (.stamp) is not a build: recording its hash
  # let the farm port cache serve it as "current" and ship an image without the port.
  [ -n "$(find "$1/out/$2" -type f ! -name '.*' 2>/dev/null | head -n 1)" ] || return 1
  leandros_port_srchash "$1" > "$1/out/$2/.srchash"
}

# leandros_port_fresh PORTDIR ARCH: true iff out/ARCH is provably current: its
# .srchash equals the port's current source hash (works across checkouts and
# machines, e.g. trees shipped to the box); a tree without .srchash falls back to
# "stamp newer than every file of the port" (valid only inside one checkout, and not for an Alpine-staged port).
leandros_port_fresh() {
  [ -f "$1/out/$2/.stamp" ] || return 1
  if [ -f "$1/out/$2/.srchash" ]; then
    [ "$(cat "$1/out/$2/.srchash")" = "$(leandros_port_srchash "$1")" ]
    return
  fi
  # What an Alpine-staged port installs is not in its own directory (ports/alpine/<arch>.portlock): times prove nothing, and
  # a tree of an older package version would pass here and stop the image build much later.
  [ ! -f "$1/build-in-alpine.sh" ] || return 1
  [ -z "$(find "$1" -path "$1/out" -prune -o -type f -newer "$1/out/$2/.stamp" -print 2>/dev/null | head -n 1)" ] || return 1
  # Fresh by mtime inside this checkout: record the content hash now, so the tree
  # can be shipped to another checkout/machine (box regress) and still be proven current.
  leandros_port_record "$1" "$2"
}

leandros_port_reuse() {
  _pr_dir=$1 _pr_arch=$2 _pr_name=$3
  _pr_dst="$_pr_dir/out/$_pr_arch"
  if [ -f "$_pr_dst/.stamp" ]; then
    echo "  reusing the previously staged $_pr_dst (may be older than the port sources)"
    return 0
  fi
  _pr_rel=${_pr_dir#"$(git -C "$_pr_dir" rev-parse --show-toplevel 2>/dev/null)/"}
  _pr_main=""
  _pr_common=$(git -C "$_pr_dir" rev-parse --path-format=absolute --git-common-dir 2>/dev/null) \
    && _pr_main=$(dirname "$_pr_common")
  for _pr_src in ${_pr_main:+"$_pr_main/$_pr_rel/out/$_pr_arch"} \
                 "${LEANDROS_ARTIFACTS:-$HOME/code/leandros-artifacts}/$_pr_name-out/$_pr_arch"; do
    [ -f "$_pr_src/.stamp" ] || continue
    [ "$(cd "$_pr_src" && pwd -P)" = "$(mkdir -p "$_pr_dst" && cd "$_pr_dst" && pwd -P)" ] && continue
    echo "  copying the packaged $_pr_name tree from $_pr_src"
    rm -rf "$_pr_dst.reuse"
    if cp -a "$_pr_src" "$_pr_dst.reuse"; then
      rm -rf "$_pr_dst" && mv "$_pr_dst.reuse" "$_pr_dst"
      return 0
    fi
    rm -rf "$_pr_dst.reuse"
  done
  rmdir "$_pr_dst" 2>/dev/null
  return 1
}

# ── Alpine (the image's release), with or without a container ────────────────────────────────
#
# One abstraction, two backends:
#
#   container  the host build (macOS / Linux): podman or docker runs
#              $ALPINE_IMAGE of the requested architecture, a foreign arch under
#              binfmt emulation. Exactly what the ports always did; the tool is
#              picked by leandros_pick_container above.
#   local      the build runs INSIDE LeandrOS, where there are no containers:
#              an Alpine $ALPINE_REL root is staged with the image's static apk-tools
#              (/usr/sbin/apk.static via /usr/sbin/alpine-sysroot, both from
#              ports/apk) under $LEANDROS_ALPINE_DIR, and the command runs
#              chroot'ed into a throw-away copy of it -- the same "fresh
#              $ALPINE_IMAGE, --rm" contract as the container. Native arch only:
#              there is no qemu-user in the guest, so asking for the other
#              architecture is a clear error, not an attempt.
#
#   leandros_in_guest        0 when this shell runs on LeandrOS: the kernel's
#                            uname -s is "Leandros" (Linux says "Linux"), and
#                            /etc/os-release ID=leandros as a second opinion.
#   leandros_pick_alpine     sets ALPINE_BACKEND (container|local) and
#                            ALPINE_TOOL (podman, docker or the apk.static
#                            path, for log lines); returns 1 with the reason in
#                            ALPINE_WHY. LEANDROS_ALPINE_BACKEND=container|local
#                            overrides the detection; the container side keeps
#                            honouring LEANDROS_CONTAINER.
#   leandros_alpine_run [--arch A] [--image I] [-e K=V]... [-v HOST:DIR[:ro]]... -- CMD...
#                            run CMD in Alpine $ALPINE_REL and return its status.
#                            --arch omitted = this machine's arch. --image
#                            (container only) replaces $ALPINE_IMAGE. Mounts: the
#                            container bind-mounts. LeandrOS has no bind mounts,
#                            so the local backend COPIES each HOST dir into the
#                            root first and, for the writable ones, copies DIR
#                            back onto HOST afterwards (new and changed files;
#                            deletions inside the run are not propagated).
#
# Local-backend knobs: LEANDROS_ALPINE_DIR (default /var/lib/leandros-alpine;
# keep it short, the kernel's path limit is 255 bytes INCLUDING this prefix),
# LEANDROS_ALPINE_KEEP=1 keeps the per-run root for inspection, and
# alpine-sysroot's own ALPINE_REPO.

# leandros_sysroot_merge SRC DEST: additive, no-clobber merge of SRC/. into the
# SHARED sysroot DEST that concurrent builds from different trees also merge into.
# Serialised by flock on DEST.lock; every new file is copied to a hidden temp name
# in its final directory and renamed into place (mv -n), so a reader never sees a
# half-written file and an existing file is never replaced. Without flock (macOS)
# the per-file rename still keeps it atomic.
leandros_sysroot_merge() {
  _sm_src=$1 _sm_dst=$2
  [ -d "$_sm_src" ] && [ -d "$_sm_dst" ] || return 1
  if command -v flock >/dev/null 2>&1; then
    (
      flock 8 || exit 1
      _leandros_sysroot_merge_locked "$_sm_src" "$_sm_dst"
    ) 8>>"$_sm_dst.lock"
  else
    _leandros_sysroot_merge_locked "$_sm_src" "$_sm_dst"
  fi
}

_leandros_sysroot_merge_locked() {
  ( cd "$1" && find . -mindepth 1 \( -type d -o -type f -o -type l \) -print ) | while IFS= read -r _sm_p; do
    _sm_t="$2/$_sm_p"
    if [ -d "$1/$_sm_p" ] && [ ! -L "$1/$_sm_p" ]; then mkdir -p "$_sm_t"; continue; fi
    if [ -e "$_sm_t" ] || [ -L "$_sm_t" ]; then continue; fi
    _sm_tmp="$(dirname "$_sm_t")/.merge.$$.$(basename "$_sm_t")"
    cp -a "$1/$_sm_p" "$_sm_tmp" && mv -n "$_sm_tmp" "$_sm_t"
    rm -f "$_sm_tmp"
  done
}

# The release comes from the image's lock (scripts/lib/alpine-release.sh).
for _cl_d in "${ROOT:-/nonexistent}/scripts/lib" "${ROOT_DIR:-/nonexistent}/scripts/lib" "${HERE:-/nonexistent}/../../scripts/lib" "${HERE:-/nonexistent}/../scripts/lib" "${HERE:-/nonexistent}/lib" "${LEANDROS_NETRETRY_DIR:-/nonexistent}"; do
  [ -f "$_cl_d/alpine-release.sh" ] && { . "$_cl_d/alpine-release.sh"; break; }
done
: "${ALPINE_REL:?container-lib.sh: alpine-release.sh not found (set ROOT or ALPINE_REL)}"

leandros_in_guest() {
  [ "$(uname -s 2>/dev/null)" = Leandros ] && return 0
  grep -qsE '^ID="?leandros"?$' /etc/os-release
}

# What the $ALPINE_IMAGE image is made of; the local base root gets the same set
# so a script written for the container sees the same userland.
LEANDROS_ALPINE_BASE_PKGS="alpine-baselayout alpine-baselayout-data alpine-keys
  alpine-release apk-tools busybox busybox-binsh ca-certificates-bundle
  musl-utils scanelf ssl_client"

leandros_pick_alpine() {
  ALPINE_BACKEND="" ALPINE_TOOL="" ALPINE_WHY=""
  _pa_mode=${LEANDROS_ALPINE_BACKEND:-auto}
  if [ "$_pa_mode" = auto ]; then
    if leandros_in_guest; then _pa_mode=local; else _pa_mode=container; fi
  fi
  case "$_pa_mode" in
    container)
      if leandros_pick_container; then
        ALPINE_BACKEND=container ALPINE_TOOL=$CT; return 0
      fi
      ALPINE_WHY=$CT_WHY; return 1 ;;
    local)
      _pa_apk=""
      for _pa_c in "${APK:-}" /usr/sbin/apk.static /sbin/apk.static; do
        [ -n "$_pa_c" ] && [ -x "$_pa_c" ] && { _pa_apk=$_pa_c; break; }
      done
      if [ -z "$_pa_apk" ]; then
        ALPINE_WHY="no apk.static (the image ships /usr/sbin/apk.static, ports/apk)"; return 1
      fi
      LEANDROS_ALPINE_SYSROOT=$(command -v alpine-sysroot 2>/dev/null || echo /usr/sbin/alpine-sysroot)
      if [ ! -x "$LEANDROS_ALPINE_SYSROOT" ]; then
        ALPINE_WHY="no alpine-sysroot (ports/apk/alpine-sysroot.sh)"; return 1
      fi
      if ! command -v chroot >/dev/null 2>&1; then
        ALPINE_WHY="no chroot command"; return 1
      fi
      if [ "$(id -u)" != 0 ]; then
        ALPINE_WHY="the local Alpine backend needs root (chroot(2) is euid-0 only)"; return 1
      fi
      ALPINE_BACKEND=local ALPINE_TOOL=$_pa_apk; return 0 ;;
    *) ALPINE_WHY="LEANDROS_ALPINE_BACKEND=$_pa_mode (want container|local)"; return 1 ;;
  esac
}

# Single-quote one word so it survives eval. Pure shell: the LeandrOS image
# has no sed.
_leandros_q() {
  _q_s=$1 _q_r=""
  while :; do
    case "$_q_s" in
      *\'*) _q_r="$_q_r${_q_s%%\'*}'\\''"; _q_s=${_q_s#*\'} ;;
      *) break ;;
    esac
  done
  printf "'%s'" "$_q_r$_q_s"
}

# leandros_alpine_image [aarch64|x86_64|linux/arm64|linux/amd64]: print an
# arch-specific local tag ($ALPINE_IMAGE-arm64 / -amd64) for $ALPINE_IMAGE. A
# --platform pull or run of $ALPINE_IMAGE REPLACES that tag with the pulled
# architecture (docker and podman), so nothing runs the bare tag any more:
# each arch gets its own tag, (re)pulled only when missing or wrong-arch.
# Needs $CT (leandros_pick_container). No arch = the host's architecture.
leandros_alpine_image() {
  case "${1:-$(uname -m)}" in
    aarch64|arm64|linux/arm64) _ai_a=arm64 ;;
    x86_64|amd64|linux/amd64)  _ai_a=amd64 ;;
    *) echo "leandros_alpine_image: unknown arch $1" >&2; return 2 ;;
  esac
  _ai_t="$ALPINE_IMAGE-$_ai_a"
  if [ "$("$CT" image inspect --format '{{.Architecture}}' "$_ai_t" 2>/dev/null)" != "$_ai_a" ]; then
    "$CT" pull -q --platform "linux/$_ai_a" "$ALPINE_IMAGE" >/dev/null 2>&1 \
      && "$CT" tag "$ALPINE_IMAGE" "$_ai_t" \
      || { echo "leandros_alpine_image: cannot pull $_ai_t" >&2; return 1; }
  fi
  printf '%s\n' "$_ai_t"
}

# leandros_port_pkgs ROOT GROUP ARCH PLATFORM DIR: put the locked packages of a port (GROUP in ports/alpine/portworld)
# into DIR/target, and the tools of a container of another architecture (PLATFORM: an arch or linux/arm64|amd64) into
# DIR/cross. The port's container installs these files and needs no network.
leandros_port_pkgs() {
  python3 "$1/scripts/alpine-lock.py" portpkgs "$3" "$2" "$5/target" || return 1
  case "$4" in
    aarch64|linux/arm64) _pp_host=aarch64 ;;
    x86_64|linux/amd64)  _pp_host=x86_64 ;;
    *) echo "leandros_port_pkgs: unknown platform $4" >&2; return 2 ;;
  esac
  [ "$_pp_host" = "$3" ] || python3 "$1/scripts/alpine-lock.py" portpkgs "$_pp_host" cross "$5/cross"
}

leandros_alpine_run() {
  _ar_arch="" _ar_image="$ALPINE_IMAGE" _ar_env="" _ar_cenv="" _ar_cmnt="" _ar_mlist=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --arch)  _ar_arch=$2; shift 2 ;;
      --image) _ar_image=$2; shift 2 ;;
      -e)      _ar_env="$_ar_env $(_leandros_q "$2")"
               _ar_cenv="$_ar_cenv -e $(_leandros_q "$2")"; shift 2 ;;
      -v)      _ar_cmnt="$_ar_cmnt -v $(_leandros_q "$2")"
               _ar_mlist="$_ar_mlist$2
"; shift 2 ;;
      --)      shift; break ;;
      *) echo "leandros_alpine_run: unknown option $1" >&2; return 2 ;;
    esac
  done
  [ $# -gt 0 ] || { echo "leandros_alpine_run: no command" >&2; return 2; }
  # the in-container scripts check /etc/alpine-release against this
  _ar_env="$_ar_env $(_leandros_q "ALPINE_REL=$ALPINE_REL")"
  _ar_cenv="$_ar_cenv -e $(_leandros_q "ALPINE_REL=$ALPINE_REL")"
  # retry helpers for apk/pip/wget inside the container (see scripts/lib/netretry.sh)
  for _ar_nd in "${LEANDROS_NETRETRY_DIR:-}" "${ROOT:-/nonexistent}/scripts/lib" "${HERE:-/nonexistent}/../../scripts/lib"; do
    if [ -f "$_ar_nd/netretry.sh" ]; then
      _ar_nd=$(cd "$_ar_nd" && pwd)
      _ar_cmnt="$_ar_cmnt -v $(_leandros_q "$_ar_nd:/netretry:ro")"
      _ar_mlist="$_ar_mlist$_ar_nd:/netretry:ro
"
      break
    fi
  done
  if [ -z "${ALPINE_BACKEND:-}" ]; then
    leandros_pick_alpine || { echo "no Alpine backend: $ALPINE_WHY" >&2; return 1; }
  fi
  if [ "$ALPINE_BACKEND" = container ]; then
    case "$_ar_arch" in
      aarch64) _ar_plat="--platform linux/arm64" ;;
      x86_64)  _ar_plat="--platform linux/amd64" ;;
      linux/*) _ar_plat="--platform $_ar_arch" ;;
      "")      _ar_plat="" ;;
      *) echo "leandros_alpine_run: unknown arch $_ar_arch" >&2; return 2 ;;
    esac
    if [ "$_ar_image" = "$ALPINE_IMAGE" ]; then
      _ar_image=$(leandros_alpine_image "${_ar_arch:-}") || return 1
    fi
    # Shared package cache (apk packages+indexes per release, verified source
    # tarballs); see net_apk / net_fetch_verified in scripts/lib/netretry.sh.
    # LEANDROS_PKGCACHE=<dir> moves it, LEANDROS_PKGCACHE_OFF=1 disables it,
    # LEANDROS_OFFLINE=1 forbids the network inside the build,
    # LEANDROS_CT_ARGS adds extra `run` arguments (e.g. "--network=none --name X").
    if [ "${LEANDROS_PKGCACHE_OFF:-0}" != 1 ]; then
      _ar_pc=${LEANDROS_PKGCACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/leandros-pkgcache}
      if mkdir -p "$_ar_pc/apk/$ALPINE_REL" "$_ar_pc/distfiles" 2>/dev/null; then
        _ar_cmnt="$_ar_cmnt -v $(_leandros_q "$_ar_pc/apk/$ALPINE_REL:/apkcache") -v $(_leandros_q "$_ar_pc/distfiles:/distfiles")"
      fi
    fi
    [ -z "${LEANDROS_OFFLINE:-}" ] || _ar_cenv="$_ar_cenv -e LEANDROS_OFFLINE=$LEANDROS_OFFLINE"
    eval "\"\$CT\" run --rm ${LEANDROS_CT_ARGS:-} $_ar_plat $_ar_cenv $_ar_cmnt $(_leandros_q "$_ar_image") \"\$@\""
    return
  fi
  _leandros_alpine_run_local "$@"
}

# leandros_alpine_stage LOG [leandros_alpine_run args] -- CMD...
# The one way a port runs its Alpine staging step. CMD must print
# '=== rc=N arch=A ===' as its last line (rc=0 = success); LOG receives its
# output. A container that dies without a trace (shared storage races, a hung
# mirror) is retried up to LEANDROS_STAGE_TRIES (3) times with a pause; every
# failed attempt's log is KEPT as LOG.tryN. After the last failure it returns 1
# with a plain final message (port, what failed, how to read the log) on
# stderr; it never returns 0 for a step whose log does not end in rc=0, so the
# caller cannot ship a stale or half-written tree.
leandros_alpine_stage() {
  _as_log=$1; shift
  _as_max=${LEANDROS_STAGE_TRIES:-3}; _as_try=1
  while :; do
    leandros_alpine_run "$@" > "$_as_log" 2>&1 || true
    tail -n 1 "$_as_log" | grep -q '^=== rc=0 ' && return 0
    cp "$_as_log" "$_as_log.try$_as_try" 2>/dev/null || true
    # a deterministic failure (not a lost container or network) is not retried
    if grep -qE 'unable to select packages|unsatisfiable constraints|UNTRUSTED|sha256 mismatch|not in the distfile cache' "$_as_log" \
       && ! grep -qiE 'netretry:|temporary error|network|Could not resolve|DNS' "$_as_log"; then
      break
    fi
    [ "$_as_try" -lt "$_as_max" ] || break
    echo "leandros_alpine_stage: attempt $_as_try of $_as_max failed (log kept: $_as_log.try$_as_try), retrying" >&2
    sleep $((_as_try * 5 + $$ % 7)); _as_try=$((_as_try + 1))
  done
  echo "ERROR: Alpine staging step failed after $_as_try attempt(s); last lines of $_as_log:" >&2
  grep -m 4 -E 'ERROR' "$_as_log" | sed 's/^/    first errors: /' >&2
  tail -n 8 "$_as_log" | sed 's/^/    /' >&2
  grep -qE "ERROR: .*(cannot download|not in the distfile cache)|network error|DNS|Could not resolve|temporary error" "$_as_log" \
    && echo "  cause looks like NETWORK: warm the cache once online (LEANDROS_PKGCACHE=${LEANDROS_PKGCACHE:-~/.cache/leandros-pkgcache}) or build with LEANDROS_OFFLINE=1 only after a warm run" >&2
  echo "  logs: $_as_log and $_as_log.try1.. (kept)" >&2
  return 1
}

_leandros_alpine_run_local() {
  _rl_native=$(uname -m)
  case "$_ar_arch" in
    ""|"$_rl_native") _rl_ok=1 ;;
    linux/arm64) if [ "$_rl_native" = aarch64 ]; then _rl_ok=1; else _rl_ok=0; fi ;;
    linux/amd64) if [ "$_rl_native" = x86_64 ]; then _rl_ok=1; else _rl_ok=0; fi ;;
    *) _rl_ok=0 ;;
  esac
  if [ "$_rl_ok" = 0 ]; then
    echo "❌ in-guest Alpine builds are native only: wanted $_ar_arch, this machine is $_rl_native" >&2
    echo "   (there is no qemu-user inside LeandrOS: build $_ar_arch on a $_ar_arch guest or on the host)" >&2
    return 3
  fi
  [ "$_ar_image" = "$ALPINE_IMAGE" ] || echo "note: the local Alpine backend ignores --image $_ar_image" >&2
  _rl_dir=${LEANDROS_ALPINE_DIR:-/var/lib/leandros-alpine}
  _rl_base="$_rl_dir/$_rl_native-base"
  if [ ! -f "$_rl_base/lib/apk/db/installed" ]; then
    echo "staging the Alpine $ALPINE_REL base root $_rl_base" >&2
    # shellcheck disable=SC2086
    APK="$ALPINE_TOOL" "$LEANDROS_ALPINE_SYSROOT" "$_rl_base" $LEANDROS_ALPINE_BASE_PKGS >&2 \
      || { echo "❌ could not stage $_rl_base" >&2; return 1; }
  fi
  _rl_run="$_rl_dir/run.$$"
  rm -rf "$_rl_run"
  mkdir -p "$_rl_run"
  cp -a "$_rl_base/." "$_rl_run/" || { echo "❌ cannot copy $_rl_base" >&2; return 1; }
  cp /etc/resolv.conf "$_rl_run/etc/resolv.conf" 2>/dev/null || true
  mkdir -p "$_rl_run/tmp" "$_rl_run/proc" "$_rl_run/dev" "$_rl_run/root"
  chmod 1777 "$_rl_run/tmp"
  _rl_ifs=$IFS
  IFS='
'
  _rl_back=""
  for _rl_v in $_ar_mlist; do
    _rl_h=${_rl_v%%:*} _rl_rest=${_rl_v#*:}
    _rl_c=${_rl_rest%%:*}
    mkdir -p "$_rl_run$_rl_c"
    if [ -d "$_rl_h" ]; then
      cp -a "$_rl_h/." "$_rl_run$_rl_c/" \
        || { IFS=$_rl_ifs; echo "❌ cannot copy $_rl_h into the root" >&2; return 1; }
    fi
    case "$_rl_rest" in *:ro) ;; *) _rl_back="$_rl_back$_rl_h:$_rl_c
" ;; esac
  done
  IFS=$_rl_ifs
  # The container contract: a clean environment plus the -e pairs, cwd /.
  _rl_rc=0
  eval "chroot $(_leandros_q "$_rl_run") /usr/bin/env -i \
    PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    HOME=/root TERM=dumb $_ar_env \"\$@\"" || _rl_rc=$?
  IFS='
'
  for _rl_b in $_rl_back; do
    _rl_h=${_rl_b%%:*} _rl_c=${_rl_b#*:}
    mkdir -p "$_rl_h"
    cp -a "$_rl_run$_rl_c/." "$_rl_h/" \
      || { echo "⚠️  copy-back of $_rl_c to $_rl_h failed" >&2; [ "$_rl_rc" != 0 ] || _rl_rc=1; }
  done
  IFS=$_rl_ifs
  if [ "${LEANDROS_ALPINE_KEEP:-0}" = 1 ]; then
    echo "kept the run root $_rl_run" >&2
  else
    rm -rf "$_rl_run"
  fi
  return $_rl_rc
}
