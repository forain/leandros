#!/usr/bin/env bash
# Build Leandros user-space programs.

set -euo pipefail
# macOS: pick an SDK whose libSystem the linker can read (see darwin-sdk.sh).
source "$(dirname "${BASH_SOURCE[0]}")/darwin-sdk.sh"
cd "$(dirname "$0")/.."
source scripts/lib/deny-warnings.sh   # a compiler warning fails the build

TARGET="aarch64-unknown-none"
MODE="debug"
CHECK=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --check)   CHECK=true ;;
        --release) MODE="release" ;;
        --target)
            shift
            case "$1" in
                amd64|x86_64) TARGET="x86_64-unknown-none" ;;
                aarch64) TARGET="aarch64-unknown-none" ;;
                *) echo "❌ Invalid target: $1. Use aarch64, x86_64, or amd64"; exit 1 ;;
            esac
            ;;
        *) echo "❌ Unknown option: $1"; exit 1 ;;
    esac
    shift
done

CARGO_ARGS=(--target "$TARGET" --manifest-path userland/Cargo.toml --workspace)

if [[ "$MODE" == "release" ]]; then
    CARGO_ARGS+=(--release)
fi

# Programs that need a real libc (TLS, sigaction/pthread/timer, stdio-less C
# ABI): no_std crates linked against static musl (<arch>-unknown-linux-musl)
# through the clang/lld linker wrapper, the same path as spawnwedge/killmt. Their
# start-up is musl's crt1 -> `main`; userland/muslrt holds the shared pieces.
MUSL_LINKED=(polltest abitest membartest fdmaxtest mqtest sysvtest pipebw conloss ptytest forktest shmtest racetest mmapbench ping waittest sigchldtest jobtest exectest smpwaketest idletest drmsmoke v3dmmutest v3dcputest v3dbocnt gpuqtest evtest2 uinputtest evsplit vttest venustest uptrtest i915test amdfaketest strtest pthreadtest timertest vdsotest sigtest sigtest2 epolltest wakepolltest kvmtest hevcstatelesstest privtest usbfstest nettest udptest syscalltest)

EXCLUDE_ARGS=()
for prog in "${MUSL_LINKED[@]}"; do
    EXCLUDE_ARGS+=(--exclude "$prog")
done

if [[ "$TARGET" == "aarch64-unknown-none" ]]; then
    MUSL_ARCH="aarch64"
else
    MUSL_ARCH="x86_64"
fi
MUSL_TARGET="${MUSL_ARCH}-unknown-linux-musl"
MUSL_RUSTFLAGS="-C linker=$PWD/scripts/linker-${MUSL_ARCH}-musl.sh -C link-self-contained=no -C relocation-model=static"

if $CHECK; then
    echo "[userland] cargo check …"
    cargo check "${CARGO_ARGS[@]}" "${EXCLUDE_ARGS[@]}"

    for prog in "${MUSL_LINKED[@]}"; do
        RUSTFLAGS="$MUSL_RUSTFLAGS" cargo check --manifest-path userland/Cargo.toml -p "$prog" --target "$MUSL_TARGET"
    done

    echo "[userland] OK — type-check passed"
    exit 0
fi

echo "[userland] cargo build …"
RUSTFLAGS="-C link-arg=--entry=_start -C link-arg=-static -C linker=rust-lld -C relocation-model=static" \
cargo build "${CARGO_ARGS[@]}" "${EXCLUDE_ARGS[@]}"

OUT="userland/target/${TARGET}/${MODE}"
mkdir -p "$OUT"

for prog in "${MUSL_LINKED[@]}"; do
    echo "[userland] Building $prog (musl)..."
    RUSTFLAGS="$MUSL_RUSTFLAGS" \
    cargo build --manifest-path userland/Cargo.toml -p "$prog" --target "$MUSL_TARGET" --release
    cp "userland/target/${MUSL_TARGET}/release/$prog" "${OUT}/$prog"
done

# C programs (DOOM, floattest) link libleandros_libc.a and are compiled by clang
# with the hardware float ABI (doubles in xmm0-7). x86_64-unknown-none is
# soft-float (doubles in rdi/rsi/rax, no SSE codegen), so on x86_64 the archive
# C links against is built for the leandros target (+sse,+sse2, hard-float):
# every exported double function and every compiler-rt float builtin
# (__powidf2, __floattidf, ...) then matches the C caller (lane floatabi).
# aarch64-unknown-none is already hard-float, its archive is used as is.
if [[ "$TARGET" == "x86_64-unknown-none" ]]; then
    echo "[userland] Building hard-float libleandros_libc.a for C programs..."
    RUSTFLAGS="-C link-arg=--entry=_start -C link-arg=-static -C linker=rust-lld -C relocation-model=static" \
    cargo build --manifest-path userland/Cargo.toml -p leandros-libc --target targets/x86_64-unknown-leandros.json -Z build-std=core,alloc -Zjson-target-spec --release
fi

# C programs below are built with clang + the locked Alpine musl sysroot (scripts/toolchain, static ET_EXEC);
# skipped with a warning without clang.
case "$TARGET" in
    aarch64-unknown-none) ZT=aarch64-linux-musl ;;
    *)                    ZT=x86_64-linux-musl ;;
esac
if scripts/toolchain/ensure.sh "${ZT%%-*}"; then
    CCT=cc_denied; DENIED_CC="$PWD/scripts/toolchain/${ZT}-cc"   # clang with -Werror (scripts/lib/deny-warnings.sh)
    # memcpybench-musl: memcpybench built against the static musl (Alpine musl mem*), to compare with the libc/musl-dynamic mem* (lane relibcmem).
    "$CCT" -O2 -fno-builtin -s -o "${OUT}/memcpybench-musl" userland/memcpybench-c/memcpybench.c
    # sysbench: null-syscall (getppid) ns/call, median of 5 (lane a64ret).
    "$CCT" -O2 -s -o "${OUT}/sysbench" userland/sysbench-c/sysbench.c
    # tcpresv: large TCP send/recv via ring reserve/commit: byte-exact streams, close/RST stress, MSG_PEEK (lanes txresv/rxresv).
    "$CCT" -O2 -s -Wall -o "${OUT}/tcpresv" userland/tcpresv/tcpresv.c -lpthread
    # tcpstream: loopback shard checks (lane loshardB); needs /proc/sys/net/core/loshard.
    "$CCT" -O2 -s -Wall -o "${OUT}/tcpstream" userland/tcpstream/tcpstream.c -lpthread
    # loshardtest: loopback shard leak / fork-shared fd / raw ICMP / listen-close race (lane loshardC).
    "$CCT" -O2 -s -Wall -o "${OUT}/loshardtest" userland/loshardtest/loshardtest.c -lpthread
    # ec2bench: TCP/UDP loopback benchmarks shared with the EC2 perf comparison (lane tcpperf).
    "$CCT" -O2 -s -o "${OUT}/ec2bench" scripts/ec2bench/ec2bench.c -lpthread
    # netlinktest: NETLINK_ROUTE dumps, getifaddrs, if_nameindex, SIOCGIF* (nICEr / Firefox WebRTC ICE gathering).
    echo "[userland] Building netlinktest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/netlinktest" userland/netlinktest/netlinktest.c
    # nfttest: NETLINK_NETFILTER / nf_tables control plane via Alpine nft (podnat L1).
    echo "[userland] Building nfttest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/nfttest" userland/nfttest/nfttest.c
    # ip6test: AF_INET6 TCP/UDP on ::1, the family filter (design-ipv6 L1).
    echo "[userland] Building ip6test (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/ip6test" userland/ip6test/ip6test.c
    # udpselftest: UDP to our own interface IP is delivered locally; an unresolved next hop does not block the socket.
    "$CCT" -O2 -s -Wall -o "${OUT}/udpselftest" userland/udpselftest/udpselftest.c
    # wakelat: wakeup latency of wait4/waitid/pipe/socket/poll/epoll/futex/signal/nanosleep, affinity.
    echo "[userland] Building wakelat (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/wakelat" userland/wakelat/wakelat.c -lpthread
    # pollnarrow: blocked /dev/netctl and console readers park on a narrow poll tag.
    echo "[userland] Building pollnarrow (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/pollnarrow" userland/pollnarrow/pollnarrow.c
    # listentag: a TCP listener's pollers park on its own key and see every connect at once.
    echo "[userland] Building listentag (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/listentag" userland/listentag/listentag.c
    # vfstag: blocked flock/signalfd/inotify/device waiters park on a narrow poll tag.
    echo "[userland] Building vfstag (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/vfstag" userland/vfstag/vfstag.c
    # nettag2: blocking socket I/O and unbound/ICMP sockets park on a narrow tag and still wake at once.
    echo "[userland] Building nettag2 (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/nettag2" userland/nettag2/nettag2.c
    # kparks: console poll/epoll, empty poll sets and VT_WAITACTIVE park on a narrow poll tag.
    echo "[userland] Building kparks (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/kparks" userland/kparks/kparks.c
    # klogpersist: appends /proc/klog to /var/log/klog.persist (RAM-only-log boards, lane pireset).
    echo "[userland] Building klogpersist (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/klogpersist" userland/klogpersist/klogpersist.c
    # netcheck: the end-to-end Internet check behind /bin/net-autotest (net.test=1).
    echo "[userland] Building netcheck (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/netcheck" userland/netcheck/netcheck.c
    # ec2init (lane ec2init): EC2 first boot, IMDSv2 key + hostname; started by init.
    echo "[userland] Building ec2init (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/ec2init" userland/ec2init/ec2init.c
    # sndtest (lane hda): plays test tones through /dev/pipewire, the path
    # PipeWire's sink uses; run at boot by /bin/snd-autotest (snd.test=1).
    echo "[userland] Building sndtest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/sndtest" userland/sndtest/sndtest.c -lm
    # camtest (lane lapv4l2): V4L2 mmap capture from /dev/video0; --probe is the no-camera regress check.
    echo "[userland] Building camtest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/camtest" userland/camtest/camtest.c
    # vdectest (lane v4l2m2m): V4L2 m2m framework + media requests against the virtual vdec-test decoder.
    echo "[userland] Building vdectest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/vdectest" userland/vdectest/vdectest.c
    # uaccesstest: read(2)/write(2) on never-touched user pages (console, pipe, file, socket, pty).
    echo "[userland] Building uaccesstest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/uaccesstest" userland/uaccesstest/uaccesstest.c
    # proctest: rusage/faults, /proc links, clone3/pdeathsig/CLONE_FS (checked against a host kernel).
    echo "[userland] Building proctest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/proctest" userland/proctest/proctest.c
    # proctest-cold.bin: 2 MiB of real bytes nothing reads before proctest's majflt_cold (staged into /bin).
    yes proctest-cold | head -c 2097152 > "${OUT}/proctest-cold.bin" || true  # yes dies of SIGPIPE under pipefail
    # elfbsstest: ELF loader zeroes .bss past p_filesz even with file bytes there (design elfbss R1).
    echo "[userland] Building elfbsstest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/elfbsstest" userland/elfbsstest/elfbsstest.c
    # chroottest: openat2, vfork/clone3, PATH_MAX paths, /proc in a chroot (checked against a host kernel).
    echo "[userland] Building chroottest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/chroottest" userland/chroottest/chroottest.c
    echo "[userland] Building mnttest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/mnttest" userland/mnttest/mnttest.c -lpthread
    echo "[userland] Building blkzctest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/blkzctest" userland/blkzctest/blkzctest.c -lpthread
    echo "[userland] Building blkpgtest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/blkpgtest" userland/blkpgtest/blkpgtest.c -lpthread
    echo "[userland] Building xfsrotest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/xfsrotest" userland/xfsrotest/xfsrotest.c
    echo "[userland] Building fsmodhold..."
    "$CCT" -O2 -s -Wall -o "${OUT}/fsmodhold" userland/fsmodhold/fsmodhold.c
    echo "[userland] Building fusemini..."
    "$CCT" -O2 -s -Wall -o "${OUT}/fusemini" userland/fusemini/fusemini.c
    echo "[userland] Building walktest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/walktest" userland/walktest/walktest.c
    # wdtd: the /dev/watchdog feeder init supervises; wdttest: the watchdog uapi test (lane piwdt).
    echo "[userland] Building wdtd + wdttest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/wdtd" userland/wdtd/wdtd.c
    "$CCT" -O2 -s -Wall -o "${OUT}/wdttest" userland/wdttest/wdttest.c
    echo "[userland] Building cdevtest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/cdevtest" userland/cdevtest/cdevtest.c
    echo "[userland] Building uevtest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/uevtest" userland/uevtest/uevtest.c
    echo "[userland] Building droptest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/droptest" userland/droptest/droptest.c
    echo "[userland] Building devmemtest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/devmemtest" userland/devmemtest/devmemtest.c
    echo "[userland] Building i2ctest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/i2ctest" userland/i2ctest/i2ctest.c
    echo "[userland] Building i801test..."
    "$CCT" -O2 -s -Wall -o "${OUT}/i801test" userland/i801test/i801test.c
    echo "[userland] Building captest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/captest" userland/captest/captest.c
    # bpftest: bpf(2) cgroup device programs (lane bpfsys).
    echo "[userland] Building bpftest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/bpftest" userland/bpftest/bpftest.c
    # seccomptest: prctl/seccomp(2) behaviour (lane seccore).
    echo "[userland] Building seccomptest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/seccomptest" userland/seccomptest/seccomptest.c
    # landlocktest: Landlock ABI 1 (cases only with landlock=on).
    echo "[userland] Building landlocktest..."
    "$CCT" -O2 -s -Wall -o "${OUT}/landlocktest" userland/landlocktest/landlocktest.c
    # execdev: ET_EXEC whose segments sit at the QEMU virt GIC/UART addresses (lane execfault).
    echo "[userland] Building execdev (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/execdev" userland/execdev/execdev.c
    # preadtest: 8 threads pread/pwrite one shared block-device fd (positional VFS ops).
    echo "[userland] Building preadtest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/preadtest" userland/preadtest/preadtest.c -lpthread
    # nvmebench: fio-like IOPS bench over one block device (lane nvmeq).
    echo "[userland] Building nvmebench (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/nvmebench" userland/nvmebench/nvmebench.c -lpthread
    # kexectest: kexec_file_load of /boot/kexec (load, re-load, bad flags, unload).
    echo "[userland] Building kexectest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/kexectest" userland/kexectest/kexectest.c
    # memfdtest: crun cloned-binary sequence (memfd_create, seals, sendfile, fexecve).
    echo "[userland] Building memfdtest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/memfdtest" userland/memfdtest/memfdtest.c
    # memfdbench: memfd create/ftruncate/mmap/fault and wl_shm-like timings (lane memfs2).
    echo "[userland] Building memfdbench (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/memfdbench" userland/memfdbench/memfdbench.c
    # allocbench: jemalloc giving memory back. Linked to the shared libc, which the static sysroot does not have: a stand-in
    # with the same name and the symbols the program takes serves the linker; the image's own libc is used at run time.
    echo "[userland] Building allocbench (clang $ZT)..."
    allocbench_stub=$(mktemp -d)
    for f in __libc_start_main _exit access clock_gettime execl fflush fork free getrusage malloc perror printf puts putchar setenv \
             strcmp waitpid; do echo "int $f;"; done > "$allocbench_stub/libc.c"
    "$DENIED_CC" -shared -nostdlib -fPIC -fno-builtin -w -Wl,-soname,"libc.musl-${ZT%%-*}.so.1" -o "$allocbench_stub/libc.so" "$allocbench_stub/libc.c"
    "$CCT" -O2 -s -Wall -fPIE -pie -fno-stack-protector -nodefaultlibs -Wl,-dynamic-linker,"/lib/ld-musl-${ZT%%-*}.so.1" \
        -o "${OUT}/allocbench" userland/allocbench/allocbench.c "$allocbench_stub/libc.so"
    rm -r "$allocbench_stub"
    # conmontest: syscall sequences conmon performs at start (lane conmondbg).
    echo "[userland] Building conmontest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/conmontest" userland/conmontest/conmontest.c
    # exitracetest: reaped-pid and rename visibility to a freshly exec'd process (lane exitrace).
    echo "[userland] Building exitracetest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/exitracetest" userland/exitracetest/exitracetest.c
    "$CCT" -O2 -s -Wall -o "${OUT}/exitwrap" userland/exitracetest/exitwrap.c
    # suspendtest: one freeze-only device suspend/resume cycle (kernel pm).
    "$CCT" -O2 -s -Wall -o "${OUT}/suspendtest" userland/suspendtest/suspendtest.c
    # kexec: kexec-tools style front end (-l/-u/-e) over kexec_file_load + reboot(KEXEC).
    echo "[userland] Building kexec (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/kexec" userland/kexec/kexec.c
    # kmodctl / kmodctltest: kernel module list/load/unload/info and the finit_module error-path test.
    echo "[userland] Building kmodctl, kmodctltest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/kmodctl" userland/kmodctl/kmodctl.c
    "$CCT" -O2 -s -Wall -o "${OUT}/kmodctltest" userland/kmodctltest/kmodctltest.c
    # serrx: framed, ACKed file receiver over the serial console (scripts/pi-serial-push.py).
    echo "[userland] Building nstest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/nstest" userland/nstest/nstest.c
    "$CCT" -O2 -s -Wall -o "${OUT}/leakns" userland/leakns/leakns.c
    "$CCT" -O2 -s -Wall -o "${OUT}/procdirfdtest" userland/procdirfdtest/procdirfdtest.c
    echo "[userland] Building tuntest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/tuntest" userland/tuntest/tuntest.c
    echo "[userland] Building brtest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/brtest" userland/brtest/brtest.c
    echo "[userland] Building ovltest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/ovltest" userland/ovltest/ovltest.c
    echo "[userland] Building ovlmknodtest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/ovlmknodtest" userland/ovlmknodtest/ovlmknodtest.c
    echo "[userland] Building inotifytest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/inotifytest" userland/inotifytest/inotifytest.c
    echo "[userland] Building idmaptest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/idmaptest" userland/idmaptest/idmaptest.c
    echo "[userland] Building cgtest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/cgtest" userland/cgtest/cgtest.c
    echo "[userland] Building clocktest (clang $ZT)..."
    "$CCT" -O2 -s -Wall -o "${OUT}/clocktest" userland/clocktest/clocktest.c
    echo "[userland] Building serrx (clang $ZT)..."
    "$CCT" -Os -s -Wall -o "${OUT}/serrx" userland/serrx/serrx.c
else
    echo "[userland] WARNING: clang/musl toolchain unavailable — netcheck/sndtest/chroottest/kexectest/kexec not built"
fi

echo ""
echo "[userland] Build complete in ${OUT}"

