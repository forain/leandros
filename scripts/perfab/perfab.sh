#!/usr/bin/env bash
# perfab: A/B perf harness. LeandrOS (L) against Linux (A) in two identical QEMU/KVM guests on this
# machine (x86_64, or aarch64 on a Pi 5), running the same static ec2bench binary, repetitions interleaved (L, A, L, A, ...).
#
#   scripts/perfab/perfab.sh [opts] prepare   build ec2bench, fetch the Alpine edge virt kernel + busybox, build the A initramfs
#                                  up        boot A and L (pinned to idle host cores), wait until both answer
#                                  run       the suite, --reps N times, interleaved -> $RUN/raw.jsonl
#                                  report    table: median (IQR), score = L vs A, EC2 score beside it
#                                  down      stop both guests
#                                  all       prepare, up, run, report, down (down also on failure)
#   opts: --reps N (5)  --groups "micro net blk fs" (default: micro net blk; fs = file systems, fuse = FUSE passthrough, fsc = copies on xfs, fsx = create, write and fsync on xfs, vnet = guest to host)  --cases "syscall clock lo_tcp ..." (all)
#         --run DIR (reuse a run dir)  --no-l / --no-a (boot only one guest)
# Env: PERFAB_DIR (/data/perfab: work dir, must be on a real disk, never tmpfs)  PERFAB_VCPUS (2)  PERFAB_MEM (4G)
#      PERFAB_DISK_GIB (4: size of each NVMe scratch image)  NETSECS DISKSECS MICROSECS (5 5 1)
#      PERFAB_ARCH (this machine's; another one only for `prepare`, to copy PERFAB_DIR to a machine without zig and cargo)
#      PERFAB_PORT_BASE (20000)  PERFAB_L_NVME (auto)  PERFAB_REPO (the checkout holding the L images)
#      PERFAB_L_CMDLINE / PERFAB_A_CMDLINE (extra kernel cmdline words)
#      PERFAB_CPUS="a0 a1 aaux l0 l1 laux"  (override the host core choice)
# Docs: docs/development/perfab.md
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="${PERFAB_REPO:-$(cd "$HERE/../.." && pwd)}"
W="${PERFAB_DIR:-/data/perfab}"
VCPUS="${PERFAB_VCPUS:-2}"; MEM="${PERFAB_MEM:-4G}"; DISK_GIB="${PERFAB_DISK_GIB:-4}"
PB="${PERFAB_PORT_BASE:-20000}"; LSSH=$((PB + 22)); ASH=$((PB + 700))
REPS=5; GROUPS_="micro net blk"; CASES=""; RUN=""; NO_L=0; NO_A=0
export NETSECS="${NETSECS:-5}" DISKSECS="${DISKSECS:-5}" MICROSECS="${MICROSECS:-1}"
die() { echo "perfab: $*" >&2; exit 1; }
say() { echo "perfab: $*" >&2; }
ORIG_ARGS=("$@")
while [[ $# -gt 0 ]]; do
    case "$1" in
        --reps) REPS="${2:?}"; shift 2 ;;
        --groups) GROUPS_="${2:?}"; shift 2 ;;
        --cases) CASES="${2:?}"; shift 2 ;;
        --run) RUN="${2:?}"; PERFAB_REUSE=1; shift 2 ;;
        --no-l) NO_L=1; shift ;;
        --no-a) NO_A=1; shift ;;
        -h|--help) sed -n 2,20p "$0"; exit 0 ;;
        *) break ;;
    esac
done
CMD="${1:-}"
HOSTARCH="$(uname -m)"; ARCH="${PERFAB_ARCH:-$HOSTARCH}"
case "$ARCH" in
    x86_64) DL="$W/dl"; INITRD="$W/initramfs"; CONSOLE=ttyS0; PCI=""
            MACHINE=q35,accel=kvm; SMP="$VCPUS,sockets=1,cores=$VCPUS,threads=1" ;;
    aarch64) DL="$W/dl-$ARCH"; INITRD="$W/initramfs-$ARCH"; CONSOLE=ttyAMA0; PCI=",disable-legacy=on"
            MACHINE=virt,gic-version=host,accel=kvm; SMP="$VCPUS" ;;   # KVM offers only the host's own GIC (a Pi 5 has a GICv2)
    *) die "unknown architecture $ARCH" ;;
esac
[[ "$ARCH" == "$HOSTARCH" || "$CMD" =~ ^(prepare|report)$ ]] || die "numbers need KVM: $ARCH guests run on an $ARCH machine only"
# Timing runs need a quiet host: FleetCI places nothing here meanwhile (fleet-hold.sh), its running tasks finish first.
# PERFAB_QUIET=0 (or empty) turns that off. QUIET_HELD=1 = already held.
case "$CMD" in up|run|all)
    if [[ -z "${QUIET_HELD:-}" && -n "${PERFAB_QUIET-1}" && "${PERFAB_QUIET-1}" != 0 ]]; then
        exec "$HERE/fleet-hold.sh" perfab "$0" "${ORIG_ARGS[@]}"
    fi ;;
esac
[[ "$W" == /tmp* ]] && die "PERFAB_DIR=$W is on tmpfs; the NVMe scratch images need a real disk"
[[ -n "$RUN" ]] || RUN="$(cat "$W/current" 2>/dev/null || true)"
HOSTPY=(python3 -I "$HERE/perfab-host.py")
QEMU="qemu-system-$ARCH"
BIN="$W/bin/ec2bench-$ARCH"; PASSFS="$W/bin/passfs-$ARCH"
SSHK="${LEANDROS_REMOTE_KEY:-$HOME/.ssh/leandros_remote}"
lssh() { ssh -q -i "$SSHK" -p "$LSSH" -o BatchMode=yes -o ConnectTimeout=5 -o StrictHostKeyChecking=accept-new \
    -o UserKnownHostsFile="$RUN/known_hosts" root@127.0.0.1 "$@"; }
arun() {  # run one command line in the Linux guest (busybox nc -e shell behind hostfwd), print its output
    exec 3<>"/dev/tcp/127.0.0.1/$ASH" || return 1
    printf '%s\nexit\n' "$1" >&3
    cat <&3
    exec 3>&- 3<&-
}

do_prepare() {
    mkdir -p "$W/bin" "$DL" "$INITRD"
    if [[ ! -x "$BIN" || "$REPO/scripts/ec2bench/ec2bench.c" -nt "$BIN" ]]; then
        zig cc -target $ARCH-linux-musl -O2 -static -o "$BIN" "$REPO/scripts/ec2bench/ec2bench.c" -lpthread || die "ec2bench build failed"
    fi
    # fork/exec helpers (forkx row group): a dynamically linked build and a static 2 MiB-image build of ec2bench
    if [[ ! -x "$BIN-dyn" || ! -x "$BIN-big" || "$REPO/scripts/ec2bench/ec2bench.c" -nt "$BIN-big" ]]; then
        zig cc -target $ARCH-linux-musl -O2 -dynamic -o "$BIN-dyn" "$REPO/scripts/ec2bench/ec2bench.c" -lpthread || die "ec2bench-dyn build failed"
        zig cc -target $ARCH-linux-musl -O2 -static -DBIGIMG -o "$BIN-big" "$REPO/scripts/ec2bench/ec2bench.c" -lpthread || die "ec2bench-big build failed"
    fi
    local mirror="${PERFAB_ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine/edge/main/$ARCH}"
    if [[ ! -f "$DL/vmlinuz-virt" ]]; then
        local idx kv bb
        idx="$(curl -fsS "$mirror/")" || die "cannot list $mirror"
        kv="$(grep -oE 'linux-virt-[0-9][^"]*\.apk' <<<"$idx" | head -1)"; bb="$(grep -oE 'busybox-static-[^"]*\.apk' <<<"$idx" | head -1)"
        [[ -n "$kv" && -n "$bb" ]] || die "linux-virt / busybox-static not found in $mirror"
        mkdir -p "$DL/kv" "$DL/bb"
        curl -fsS -o "$DL/$kv" "$mirror/$kv" && curl -fsS -o "$DL/$bb" "$mirror/$bb" || die "download failed"
        tar xzf "$DL/$kv" -C "$DL/kv" 2>/dev/null; tar xzf "$DL/$bb" -C "$DL/bb" 2>/dev/null
        cp "$DL/kv/boot/vmlinuz-virt" "$DL/vmlinuz-virt"
        echo "$kv $bb" > "$DL/versions.txt"
    fi
    if [[ ! -f "$DL/ld-musl-$ARCH.so.1" ]]; then   # the dynamic loader for the forkx dyn helper (A guest has no libc)
        local mu; mu="$(curl -fsS "$mirror/" | grep -oE 'musl-[0-9][^"]*\.apk' | grep -v dbg | head -1)"
        [[ -n "$mu" ]] || die "musl apk not found in $mirror"
        mkdir -p "$DL/musl"; curl -fsS -o "$DL/$mu" "$mirror/$mu" && tar xzf "$DL/$mu" -C "$DL/musl" 2>/dev/null
        cp "$DL/musl/lib/ld-musl-$ARCH.so.1" "$DL/ld-musl-$ARCH.so.1" || die "ld-musl extract failed"
    fi
    if [[ ! -x "$PASSFS" || "$HERE/passfs/src/main.rs" -nt "$PASSFS" ]]; then   # the FUSE server of the fuse group
        CARGO_TARGET_DIR="$W/passfs-target" cargo build --release --locked --manifest-path "$HERE/passfs/Cargo.toml" --target "$ARCH-unknown-linux-musl" \
            && cp "$W/passfs-target/$ARCH-unknown-linux-musl/release/passfs" "$PASSFS" || die "passfs build failed"
    fi
    # untar_tar (fs group): a real source archive. Made once and kept, so that two builds are compared with the same one.
    [[ -s "$W/src.tar" ]] || { git -C "$REPO" archive --format=tar -o "$W/src.tar.new" HEAD kernel servers && mv "$W/src.tar.new" "$W/src.tar"; } || die "cannot make $W/src.tar"
    local r="$INITRD" kdir; rm -rf "$r"; mkdir -p "$r/bin" "$r/lib/modules" "$r/proc" "$r/sys" "$r/dev" "$r/tmp"
    kdir="$(echo "$DL"/kv/lib/modules/*/)"
    cp "$DL/bb/bin/busybox.static" "$r/bin/busybox"; cp "$BIN" "$r/ec2bench"; cp "$BIN-dyn" "$r/ec2bench-dyn"; cp "$BIN-big" "$r/ec2bench-big"; mkdir -p "$r/lib"; cp "$DL/ld-musl-$ARCH.so.1" "$r/lib/"; cp "$HERE/perfab-guest.sh" "$r/perfab-guest.sh"
    cp "$DL/bb/bin/busybox.static" "$r/pfb-busybox"; cp "$W/src.tar" "$r/pfb-src.tar"; cp "$PASSFS" "$r/pfb-passfs"
    local i=0 m
    for m in failover net_failover virtio_net nvme-core nvme; do   # load order (modules.dep)
        local f; f="$(find "$kdir" -name "$m.ko.gz" | head -1)"; [[ -n "$f" ]] || die "module $m missing"
        i=$((i + 1)); gzip -dc "$f" > "$r/lib/modules/$(printf %02d $i)-$m.ko"
    done
    local mn dep line deps lst
    for mn in f2fs xfs fuse; do   # the file systems of the groups fs, fsc and fuse; modules.dep lists the dependencies nearest-first, so load them reversed
        line="$(grep -E "^kernel/.*/$mn\.ko\.gz:" "$kdir/modules.dep" | head -1)"; [[ -n "$line" ]] || continue
        deps=(${line#*:}); lst=(); for ((k = ${#deps[@]} - 1; k >= 0; k--)); do lst+=("${deps[k]}"); done; lst+=("${line%%:*}")
        for dep in "${lst[@]}"; do
            [[ -f "$kdir/$dep" ]] || die "module file $dep missing"
            i=$((i + 1)); gzip -dc "$kdir/$dep" > "$r/lib/modules/$(printf %02d $i)-$(basename "${dep%.ko.gz}").ko"
        done
    done
    cat > "$r/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
export PATH=/bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev; mount -t tmpfs tmp /tmp; mkdir -p /mnt
for m in /lib/modules/*.ko; do insmod "$m" 2>/dev/null || echo "perfab: insmod $m failed" > /dev/console; done
ifconfig lo 127.0.0.1 up
ifconfig eth0 10.0.2.15 netmask 255.255.255.0 up; route add default gw 10.0.2.2
(while true; do nc -ll -p 7000 -e /bin/sh; done) &
echo "PERFAB-A-READY $(uname -r) $(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)" > /dev/console
while true; do sleep 3600; done
INIT
    chmod +x "$r/init"
    (cd "$r" && find . | cpio -o -H newc --quiet | gzip -1 > "$INITRD.gz") || die "initramfs failed"
    say "prepared: $(cat "$DL/versions.txt"), initramfs $(du -h "$INITRD.gz" | cut -f1), ec2bench $(sha256sum "$BIN" | cut -c1-12)"
}

XFS_UUID=70666278-6673-4000-8000-000000000001   # fixed: LeandrOS writes only to volumes that its command line names
fs_groups() { [[ " $GROUPS_ " =~ \ (fs|fsw|fsc|fsx)\  ]]; }
do_fsimg() {  # the two Linux-mkfs'd images both guests mount (f2fs rw, xfs ro on LeandrOS): built once per ec2bench change
    local f2="$W/fs-f2fs.img" xf="$W/fs-xfs-np.img" mnt
    [[ -f "$f2" && -f "$xf" && "$f2" -nt "$BIN" && "$xf" -nt "$BIN" ]] && return 0
    command -v mkfs.f2fs >/dev/null && command -v mkfs.xfs >/dev/null || die "fs group needs mkfs.f2fs and mkfs.xfs on the host"
    mnt="$(mktemp -d "$W/fsmnt.XXXXXX")"
    rm -f "$f2" "$xf"; truncate -s 2G "$f2"; truncate -s 2G "$xf"
    mkfs.f2fs -q -f -l pfbf2fs "$f2" || die "mkfs.f2fs failed"
    # the xfs feature set of the real /data volume (tests/xfs/mkimg.sh), but without parent pointers: LeandrOS mounts a volume with them
    # read-only, and the fsc and fsx groups write (hence the image's name: an older fs-xfs.img has them)
    mkfs.xfs -q -f -L pfbxfs -m uuid=$XFS_UUID,crc=1,finobt=1,rmapbt=1,reflink=1,bigtime=1,inobtcount=1,metadir=0 -i sparse=1,nrext64=1,exchange=1 -n parent=0,ftype=1 -d agcount=4 "$xf" || die "mkfs.xfs failed"
    # explicit fs type + our own loop device: `mount -o loop` autodetect (libblkid) sometimes fails on a fresh image and falls back to
    # probing f2fs first ("wrong fs type"), and a failed mount leaked the loop device. The device is always detached again.
    local img ty=f2fs lo rc
    sync
    for img in "$f2" "$xf"; do
        [[ "$img" == "$f2" ]] || ty=xfs
        lo="$(sudo losetup -f --show "$img")" || die "losetup of $img failed"
        if ! sudo mount -t "$ty" "$lo" "$mnt"; then sudo losetup -d "$lo"; die "loop mount of $img failed"; fi
        sudo "$BIN" fsmkdata "$mnt" >/dev/null; rc=$?
        sudo umount "$mnt"; sudo losetup -d "$lo"
        [[ $rc == 0 ]] || die "fsmkdata on $img failed"
    done
    rmdir "$mnt"; say "fs images built: $(du -h --apparent-size "$f2" | cut -f1) f2fs, xfs, $(du -h "$f2" | cut -f1) used"
}
fw_paths() {
    FW=""; VARS=""
    local f codes vars
    if [[ $ARCH == x86_64 ]]; then
        codes=(/usr/share/edk2/x64/OVMF_CODE.4m.fd /usr/share/edk2/x64/OVMF_CODE.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2-ovmf/x64/OVMF_CODE.fd)
        vars=(/usr/share/edk2/x64/OVMF_VARS.4m.fd /usr/share/edk2/x64/OVMF_VARS.fd /usr/share/OVMF/OVMF_VARS.fd /usr/share/edk2-ovmf/x64/OVMF_VARS.fd)
    else   # the same places as driver.py
        codes=(/usr/share/AAVMF/AAVMF_CODE.fd /usr/share/edk2-armvirt/aarch64/QEMU_EFI-pflash.raw /usr/share/edk2/aarch64/QEMU_CODE.4m.fd /usr/share/edk2/aarch64/QEMU_CODE.fd /usr/share/edk2/aarch64/QEMU_EFI.fd)
        vars=(/usr/share/AAVMF/AAVMF_VARS.fd /usr/share/edk2-armvirt/aarch64/vars-template-pflash.raw /usr/share/edk2/aarch64/QEMU_VARS.4m.fd /usr/share/edk2/aarch64/QEMU_VARS.fd)
    fi
    for f in "${codes[@]}"; do [[ -f $f ]] && { FW=$f; break; }; done
    for f in "${vars[@]}"; do [[ -f $f ]] && { VARS=$f; break; }; done
    [[ -n "$FW" && -n "$VARS" ]] || die "no UEFI firmware (CODE and VARS) for $ARCH found"
}
common_args() {  # shape shared by A and L: machine, cpu, RAM, NVMe scratch, virtio-net
    local tag="$1" sshfwd="$2" scr="$W/scratch-$1.img"
    [[ -f "$scr" ]] || fallocate -l "${DISK_GIB}G" "$scr" || die "cannot create $scr"
    ARGS=(-machine "$MACHINE" -cpu host -smp "$SMP" -m "$MEM" -display none -parallel none -monitor none
          -serial "file:$RUN/$tag-serial.log" -qmp "unix:$RUN/$tag.qmp,server,nowait" -pidfile "$RUN/$tag.pid"
          -drive "if=none,id=scr,file=$scr,format=raw,cache=none,aio=native" -device nvme,drive=scr,serial=perfab
          -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:$sshfwd" -device "virtio-net-pci,netdev=net0$PCI"
          -device "virtio-rng-pci$PCI")
    if fs_groups; then   # same two images on both guests, as NVMe: f2fs (rw) and xfs
        cp --reflink=auto "$W/fs-f2fs.img" "$RUN/$tag-fs-f2fs.img"; cp --reflink=auto "$W/fs-xfs-np.img" "$RUN/$tag-fs-xfs.img"
        ARGS+=(-drive "if=none,id=fsf,file=$RUN/$tag-fs-f2fs.img,format=raw,cache=none,aio=native" -device nvme,drive=fsf,serial=perfabf2
               -drive "if=none,id=fsx,file=$RUN/$tag-fs-xfs.img,format=raw,cache=none,aio=native" -device nvme,drive=fsx,serial=perfabxf)
    fi
}
start_l() {
    local img="$REPO/leandros-limine-$ARCH.img"; [[ -f "$img" ]] || die "no $img: build the tree first (scripts/build-all.sh --arch $ARCH)"
    fw_paths
    cp --reflink=auto "$img" "$RUN/L-boot.img"; cp --reflink=auto "$REPO/f2fs-data0-$ARCH.img" "$RUN/L-data0.img"; cp --reflink=auto "$REPO/f2fs-data1-$ARCH.img" "$RUN/L-data1.img"
    cp "$VARS" "$RUN/L-vars.fd"
    # NVMe is read-only by default in LeandrOS: nvme.rw=1 (as the EC2 images). PERFAB_L_CMDLINE adds more (e.g. nvme.msix=1).
    # The writes of the fsc and fsx groups go to the xfs image, which LeandrOS mounts read-only without these words.
    local more="${PERFAB_L_CMDLINE:-}"; [[ ! " $GROUPS_ " =~ \ (fsc|fsx)\  ]] || more="xfs.rw=1 xfs.rw_data=1 xfs.rw_uuid=$XFS_UUID $more"
    local conf="$RUN/limine.conf" off="$RUN/L-boot.img@@1M"
    mtype -i "$off" ::/limine.conf | sed "s|^\([ \t]*cmdline: .*\)\r\?\$|\1 nvme.rw=1 $more|" > "$conf"
    grep -q 'nvme.rw=1' "$conf" || die "could not set nvme.rw=1 in the L boot image limine.conf"
    mcopy -o -i "$off" "$conf" ::/limine.conf || die "mcopy limine.conf failed"
    common_args L "$LSSH-:22"
    "$QEMU" "${ARGS[@]}" -daemonize \
        -drive if=pflash,unit=0,format=raw,readonly=on,file="$FW" -drive if=pflash,unit=1,format=raw,file="$RUN/L-vars.fd" \
        -drive if=none,id=drive0,format=raw,file="$RUN/L-boot.img" -device "virtio-blk-pci,drive=drive0,bootindex=0$PCI" \
        -drive if=none,id=data0,format=raw,file="$RUN/L-data0.img" -device "virtio-blk-pci,drive=data0$PCI" \
        -drive if=none,id=data1,format=raw,file="$RUN/L-data1.img" -device "virtio-blk-pci,drive=data1$PCI" || die "L qemu failed"
}
start_a() {
    [[ -f "$INITRD.gz" ]] || die "run prepare first"
    common_args A "$ASH-:7000"
    local clock=""; [[ $ARCH != x86_64 ]] || clock="clocksource=tsc tsc=reliable"   # docs: "Clock"
    "$QEMU" "${ARGS[@]}" -daemonize -no-reboot -kernel "$DL/vmlinuz-virt" -initrd "$INITRD.gz" \
        -append "console=$CONSOLE panic=-1 loglevel=4 $clock ${PERFAB_A_CMDLINE:-}" || die "A qemu failed"
}
do_up() {
    [[ -n "$RUN" && -d "$RUN" && "${PERFAB_REUSE:-0}" == 1 ]] || { RUN="$W/runs/$(date +%Y%m%d-%H%M%S)"; mkdir -p "$RUN"; echo "$RUN" > "$W/current"; }
    fs_groups && do_fsimg
    local V=$VCPUS cpus=(${PERFAB_CPUS:-$("${HOSTPY[@]}" pick $((2 * VCPUS + 2)))}); [[ ${#cpus[@]} == $((2 * V + 2)) ]] || die "core choice failed"
    echo "${cpus[*]}" > "$RUN/cpus.txt"; say "run dir $RUN; host cores A=${cpus[*]:0:V} (aux ${cpus[V]}) L=${cpus[*]:V+1:V} (aux ${cpus[2*V+1]})"
    (( NO_L )) || start_l
    (( NO_A )) || start_a
    sleep 1
    (( NO_L )) || "${HOSTPY[@]}" pin "$RUN/L.qmp" "$(cat "$RUN/L.pid")" "${cpus[@]:V+1:V}" "${cpus[2*V+1]}"
    (( NO_A )) || "${HOSTPY[@]}" pin "$RUN/A.qmp" "$(cat "$RUN/A.pid")" "${cpus[@]:0:V}" "${cpus[V]}"
    local t
    if (( ! NO_A )); then
        for ((t = 0; t < 60; t++)); do grep -q PERFAB-A-READY "$RUN/A-serial.log" 2>/dev/null && break; sleep 1; done
        grep -q PERFAB-A-READY "$RUN/A-serial.log" || die "A did not come up (see $RUN/A-serial.log)"
        say "A up: $(grep PERFAB-A-READY "$RUN/A-serial.log" | tr -d '\r')"
    fi
    if (( ! NO_L )); then
        for ((t = 0; t < 300; t++)); do lssh true 2>/dev/null && break; sleep 1; done
        lssh true 2>/dev/null || die "L did not answer ssh in 300 s (see $RUN/L-serial.log)"
        say "L up after ${t}s"
        lssh "cat > /tmp/ec2bench && chmod +x /tmp/ec2bench" < "$BIN" || die "push ec2bench to L failed"
        lssh "cat > /tmp/ec2bench-dyn && chmod +x /tmp/ec2bench-dyn" < "$BIN-dyn" || die "push ec2bench-dyn to L failed"
        lssh "cat > /tmp/ec2bench-big && chmod +x /tmp/ec2bench-big" < "$BIN-big" || die "push ec2bench-big to L failed"
        lssh "cat > /tmp/pfb-busybox && chmod +x /tmp/pfb-busybox" < "$DL/bb/bin/busybox.static" || die "push busybox to L failed"
        lssh "cat > /tmp/pfb-src.tar" < "$W/src.tar" || die "push src.tar to L failed"
        lssh "cat > /tmp/pfb-passfs && chmod +x /tmp/pfb-passfs" < "$PASSFS" || die "push passfs to L failed"
        lssh "cat > /tmp/perfab-guest.sh" < "$HERE/perfab-guest.sh" || die "push guest script to L failed"
    fi
    meta
}
meta() {
    {
        echo "# perfab meta $(date -Is) host $(uname -srm) $(nproc) cpus; repo $(git -C "$REPO" rev-parse --short=8 HEAD 2>/dev/null)"
        echo "# qemu $("$QEMU" --version | head -1)"
        echo "## A (Linux)"; (( NO_A )) || arun 'uname -srm; nproc; cat /sys/devices/system/clocksource/clocksource0/current_clocksource; ls /dev/nvme*; head -3 /proc/meminfo' 2>&1
        echo "## L (LeandrOS)"; (( NO_L )) || lssh 'uname -srm; nproc; cat /sys/devices/system/clocksource/clocksource0/current_clocksource; cat /proc/clocksource; ls /dev | grep nvme; head -3 /proc/meminfo' 2>&1
        echo "## host cores $(cat "$RUN/cpus.txt")"; cat "$HERE/../../docs/development/perfab.md" >/dev/null 2>&1
    } > "$RUN/meta.txt" 2>&1
}
l_nvme() {
    [[ -n "${PERFAB_L_NVME:-}" ]] && { echo "$PERFAB_L_NVME"; return; }
    local d; for d in /dev/nvme0n1 /dev/nvme1n1 /dev/nvme2n1; do lssh "test -b $d" 2>/dev/null && { echo "$d"; return; }; done
    echo -
}
one_rep() {  # one_rep <rep> <L|A>
    local rep="$1" who="$2" os cmd out c0 c1 sib
    local cpus; read -ra cpus < "$RUN/cpus.txt"
    local pre="NETSECS=$NETSECS DISKSECS=$DISKSECS MICROSECS=$MICROSECS PERFAB_DISK_MIB=$((DISK_GIB * 1024)) CASES='$CASES' IDLE_SOCKS=${IDLE_SOCKS:-0} STATS=${STATS:-} FSSECS=${FSSECS:-2} FSROWS='${FSROWS:-}' VNETPORT=${VNETPORT:-}"
    if [[ $who == L ]]; then os=leandros; sib="$(cat /sys/devices/system/cpu/cpu${cpus[VCPUS+1]}/topology/thread_siblings_list)"
        cmd="$pre sh /tmp/perfab-guest.sh $os $rep /tmp/ec2bench $(l_nvme) $GROUPS_"
    else os=linux; sib="$(cat /sys/devices/system/cpu/cpu${cpus[0]}/topology/thread_siblings_list)"
        cmd="$pre sh /perfab-guest.sh $os $rep /ec2bench /dev/nvme0n1 $GROUPS_"; fi
    local cpulist; cpulist="$(python3 -I -c "
import sys
out=[]
for p in sys.argv[1].split(','):
    a,_,b=p.partition('-'); out+=range(int(a),int(b or a)+1)
print(*out)" "$sib")"
    c0="$("${HOSTPY[@]}" snap $cpulist)"
    echo "rep $rep $who start $(date +%T) load $(cut -d' ' -f1-3 /proc/loadavg) qemus $(pgrep -c qemu-system || true) cores $cpulist" >> "$RUN/load.log"
    if [[ $who == L ]]; then out="$(timeout 1800 ssh -q -i "$SSHK" -p "$LSSH" -o BatchMode=yes -o UserKnownHostsFile="$RUN/known_hosts" root@127.0.0.1 "$cmd" 2>&1)"
    else out="$(timeout 1800 bash -c "$(declare -f arun); ASH=$ASH; arun \"\$1\"" _ "$cmd" 2>&1)"; fi
    c1="$("${HOSTPY[@]}" snap $cpulist)"
    echo "rep $rep $who end   $(date +%T) load $(cut -d' ' -f1-3 /proc/loadavg) qemus $(pgrep -c qemu-system || true) busy% of core+sibling $("${HOSTPY[@]}" busy "$c0" "$c1")" >> "$RUN/load.log"
    grep '^{' <<<"$out" >> "$RUN/raw.jsonl"
    grep -v '^{' <<<"$out" >> "$RUN/guest-$who.log"
    say "rep $rep $who: $(grep -c '^{' <<<"$out") results"
}
VNET_PIDS=()
vnet_up() {  # the vnet group's servers on the host, on loopback only: QEMU's user network maps 10.0.2.2 to it
    [[ " $GROUPS_ " == *" vnet "* ]] || return 0
    VNETPORT=$((PB + 800)); local c i=0
    for c in tcpsrv udprr-server tcprr-server; do
        EC2BENCH_BIND=127.0.0.1 "$BIN" "$c" $((VNETPORT + i)) >/dev/null 2>"$RUN/vnet-$c.log" & VNET_PIDS+=($!); i=$((i + 1))
    done
    sleep 0.5
    for c in "${VNET_PIDS[@]}"; do kill -0 "$c" 2>/dev/null || { vnet_down; die "a vnet server did not start (see $RUN/vnet-*.log)"; }; done
}
vnet_down() { (( ${#VNET_PIDS[@]} )) && kill "${VNET_PIDS[@]}" 2>/dev/null; VNET_PIDS=(); }
do_run() {
    [[ -n "$RUN" && -d "$RUN" ]] || die "no run: call up first"
    local rep
    vnet_up
    for ((rep = 1; rep <= REPS; rep++)); do
        (( NO_L )) || one_rep "$rep" L
        (( NO_A )) || one_rep "$rep" A
    done
    vnet_down
}
do_report() {
    [[ -f "$RUN/raw.jsonl" ]] || die "no $RUN/raw.jsonl"
    { echo "run $RUN (host load: see load.log)"; echo; python3 -I "$HERE/perfab-report.py" "$RUN/raw.jsonl" "$REPO/docs/hardware/aws-ec2.md" "$([[ $ARCH == x86_64 ]] && echo 't3a\.micro' || echo 't4g\.micro')"; } | tee "$RUN/report.md"
}
do_down() {
    local t p
    for t in A L; do p="$(cat "$RUN/$t.pid" 2>/dev/null || true)"; [[ -n "$p" ]] && kill "$p" 2>/dev/null; done
    vnet_down
    say "guests stopped"
}
case "$CMD" in
    prepare) do_prepare ;;
    up) do_up ;;
    run) do_run ;;
    report) do_report ;;
    down) do_down ;;
    all) do_prepare; trap do_down EXIT; do_up; do_run; do_report ;;
    *) die "usage: $0 [opts] <prepare|up|run|report|down|all>" ;;
esac
