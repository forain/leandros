#!/usr/bin/env bash
# EC2 benchmark harness (ec2perf design, lane L0): LeandrOS vs Amazon Linux 2023
# on the SAME instance type, interleaved repetitions, same session.
#
#   scripts/ec2bench/ec2-bench.sh [--dry-run] [--arch x86_64|aarch64] [--type T] [--spot]
#                                 [--reps N] [--only GROUPS] [--out DIR] <build|up|run|down|all|report>
#
#   build   static musl ec2bench for both arches (zig cc) -> $OUT/bin
#   up      upload+register the LeandrOS AMI (ec2-ami.sh), create a tagged cluster
#           placement group, launch 3 instances (LeandrOS SUT, AL2023 SUT, AL2023 peer),
#           measure boot (B1), push the binary, start the peer servers
#   run     the suite, N reps, LeandrOS and AL2023 interleaved (B2-B8) -> $OUT/raw.jsonl
#   down    terminate everything tagged Name=ec2bench-<arch>-*, delete the placement
#           group, AMI and snapshot, then list what is left (must be empty)
#   all     up, run, report, down (down also runs on failure or Ctrl-C)
#
# --only takes a comma list of micro, mem, net, blk (default: all four), or boot for no rows
# at all. Besides the rows, $OUT holds: ssh-<role>.txt (every attempt of the first ssh command,
# with its error), boot-<role>.txt (the start-up logs) and diag-<role>.txt (/proc/interrupts,
# /proc/nvme and /proc/net/nic before and after the disk rows of each repetition).
#   report  aggregate $OUT/raw.jsonl + boot.jsonl into a markdown table
#
# --dry-run prints every aws/ssh command and runs none (no credentials needed).
# A real run needs LEANDROS_EC2_REAL=1, AWS profile leandros-ec2 (the only profile
# this script uses), EC2_KEY_NAME, EC2_KEY_FILE, EC2_SG_ID, EC2_IMAGE (LeandrOS
# disk image) and EC2_MAX_MINUTES. Every resource is tagged Project=leandros-test.
# Env: NETSECS (8) DISKSECS (6) MICROSECS (1) WAIT_BOOT (240) LEANDROS_SSH_USER (root)
#      LEANDROS_EBS_DEV / LEANDROS_NVME_DEV override the disk discovery on LeandrOS.
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$SCRIPT_DIR/../.."
die() { echo "ec2-bench: $*" >&2; exit 1; }

DRY=0; ARCH=x86_64; TYPE=""; SPOT=0; REPS=3; OUT=""; NOPEER=0; ONLY="micro,mem,net,blk"; PG_OK=1; ROLES="L A"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run) DRY=1; shift ;;
        --arch) ARCH="${2:?}"; shift 2 ;;
        --type) TYPE="${2:?}"; shift 2 ;;
        --spot) SPOT=1; shift ;;
        --roles) ROLES="${2:?}"; shift 2 ;;   # e.g. "A" to run only the AL2023 SUT
        --no-peer) NOPEER=1; shift ;;   # loopback network cases on the SUT, no peer instance, no placement group
        --reps) REPS="${2:?}"; shift 2 ;;
        --only) ONLY="${2:?}"; shift 2 ;;
        --out) OUT="${2:?}"; shift 2 ;;
        -h|--help) sed -n 2,26p "$0"; exit 0 ;;
        *) break ;;
    esac
done
for g in ${ONLY//,/ }; do case "$g" in micro|mem|net|blk|boot) ;; *) die "--only takes micro, mem, net, blk, boot, not '$g'" ;; esac; done
want() { [[ ",$ONLY," == *",$1,"* ]]; }
CMD="${1:-}"
case "$CMD" in build|up|run|down|all|report) ;; *) die "usage: $0 [opts] <build|up|run|down|all|report>" ;; esac
case "$ARCH" in
    x86_64)  SSMARCH=x86_64; : "${TYPE:=c6id.large}" ;;
    aarch64) SSMARCH=arm64;  : "${TYPE:=c7gd.large}" ;;
    *) die "arch must be x86_64 or aarch64" ;;
esac
case "$TYPE" in t3a.nano|t3a.micro|t4g.nano|t4g.micro|c6id.large|c6id.xlarge|c7gd.large|c7gd.xlarge) ;; *) die "type $TYPE is outside the IAM policy" ;; esac
[[ -n "$OUT" ]] || OUT="$ROOT/artifacts/ec2perf/$(date +%Y%m%d)-$TYPE"
NETSECS="${NETSECS:-8}"; DISKSECS="${DISKSECS:-6}"; MICROSECS="${MICROSECS:-1}"; WAIT_BOOT="${WAIT_BOOT:-240}"
LUSER="${LEANDROS_SSH_USER:-root}"; AUSER=ec2-user
REGION=us-east-1; PROFILE=leandros-ec2
TAGK=Project; TAGV=leandros-test
NAMEP="ec2bench-$ARCH"
PG="$NAMEP"
B=/tmp/ec2bench
SSHO=(-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=5 -o ServerAliveInterval=15 -o BatchMode=yes)
STATE="$OUT/state.env"

if (( ! DRY )); then
    [[ "${LEANDROS_EC2_REAL:-}" == 1 ]] || die "refusing a real AWS call without LEANDROS_EC2_REAL=1 (use --dry-run)"
    [[ "$CMD" == build || "$CMD" == report ]] || { : "${EC2_KEY_NAME:?}" "${EC2_KEY_FILE:?}" "${EC2_SG_ID:?}" "${EC2_MAX_MINUTES:?}"
        [[ "$EC2_MAX_MINUTES" =~ ^[1-9][0-9]*$ ]] || die "EC2_MAX_MINUTES must be a positive whole number of minutes, not '$EC2_MAX_MINUTES'"; }
    mkdir -p "$OUT"
else
    EC2_KEY_NAME=KEY; EC2_KEY_FILE=KEYFILE; EC2_SG_ID=sg-DRY; EC2_MAX_MINUTES=45; EC2_IMAGE="${EC2_IMAGE:-build/ec2-$ARCH.img}"
fi
export AWS_PROFILE=$PROFILE AWS_DEFAULT_REGION=$REGION

# ---- command plumbing ---------------------------------------------------------
say() { printf '%s\n' "$*" >&2; }
aws_() {  # aws_ <args>: always the leandros-ec2 profile, us-east-1
    if (( DRY )); then { printf '+ aws'; printf ' %q' "$@"; printf '\n'; } >&2; return 0; fi
    aws --profile "$PROFILE" --region "$REGION" "$@"
}
awsq() {  # awsq <placeholder> <args>: capture output; dry-run yields the placeholder
    local ph="$1"; shift
    if (( DRY )); then { printf '+ aws'; printf ' %q' "$@"; printf '\n'; } >&2; echo "$ph"; return 0; fi
    aws --profile "$PROFILE" --region "$REGION" "$@"
}
# ssh to <role>: L (LeandrOS SUT) / A (AL2023 SUT) / P (AL2023 peer)
addr_of() { case "$1" in L) echo "${L_PUB:-}";; A) echo "${A_PUB:-}";; P) echo "${P_PUB:-}";; esac; }
user_of() { [[ "$1" == L ]] && echo "$LUSER" || echo "$AUSER"; }
sudo_of() { [[ "$1" == L ]] && echo "" || echo "sudo"; }
rssh() {  # rssh <role> <remote command...>
    local r="$1"; shift
    if (( DRY )); then echo "+ ssh $r: $*" >&2; return 0; fi
    ssh -n "${SSHO[@]}" -i "$EC2_KEY_FILE" "$(user_of "$r")@$(addr_of "$r")" "$@"
}
now() { date +%s.%N; }

save_state() { (( DRY )) && return; { for v in L_ID A_ID P_ID L_PUB A_PUB P_PUB L_PRIV A_PRIV P_PRIV LAMI AAMI EBS_DEV_A NVME_DEV_A EBS_DEV_L NVME_DEV_L; do printf '%s=%q\n' "$v" "${!v:-}"; done; } > "$STATE"; }
load_state() { [[ -f "$STATE" ]] && source "$STATE"; }

# ---- build --------------------------------------------------------------------
do_build() {
    (( DRY )) || mkdir -p "$OUT/bin"
    for a in x86_64 aarch64; do
        if (( DRY )); then echo "+ zig cc -target $a-linux-musl -O2 -static -o $OUT/bin/ec2bench-$a $SCRIPT_DIR/ec2bench.c -lpthread"; continue; fi
        zig cc -target "$a-linux-musl" -O2 -static -o "$OUT/bin/ec2bench-$a" "$SCRIPT_DIR/ec2bench.c" -lpthread || die "build $a failed"
    done
}

# ---- up -----------------------------------------------------------------------
launch() {  # launch <role> <ami> <extra volume 0|1> <userdata-file|""> -> instance id
    local role="$1" ami="$2" vol="$3" ud="$4"
    local ts=("ResourceType=instance,Tags=[{Key=$TAGK,Value=$TAGV},{Key=Name,Value=$NAMEP-$role}]"
        "ResourceType=volume,Tags=[{Key=$TAGK,Value=$TAGV},{Key=Name,Value=$NAMEP-$role}]")
    (( SPOT )) && ts+=("ResourceType=spot-instances-request,Tags=[{Key=$TAGK,Value=$TAGV}]")
    local args=(ec2 run-instances --image-id "$ami" --instance-type "$TYPE" --count 1 --key-name "$EC2_KEY_NAME"
        --security-group-ids "$EC2_SG_ID"
        --instance-initiated-shutdown-behavior terminate --metadata-options HttpTokens=required,HttpPutResponseHopLimit=2
        --tag-specifications "${ts[@]}")
    (( PG_OK && ! NOPEER )) && args+=(--placement "GroupName=$PG")
    (( vol )) && args+=(--block-device-mappings "DeviceName=/dev/sdf,Ebs={VolumeSize=8,VolumeType=gp3,DeleteOnTermination=true}")
    (( SPOT )) && args+=(--instance-market-options "MarketType=spot,SpotOptions={SpotInstanceType=one-time}")
    [[ -n "$ud" ]] && args+=(--user-data "file://$ud")
    awsq "i-$role" "${args[@]}" --query 'Instances[0].InstanceId' --output text
}
desc() {  # desc <id> <jq-ish query>
    awsq "DRY" ec2 describe-instances --instance-ids "$1" --query "Reservations[0].Instances[0].$2" --output text
}
boot_probe() {  # boot_probe <role> <t0> -> JSON line on stdout
    local role="$1" t0="$2" id pub t_run="" t_banner="" t_ssh="" deadline
    id="$(eval echo \${${role}_ID})"
    deadline=$(( $(date +%s) + WAIT_BOOT ))
    while (( $(date +%s) < deadline )); do
        local st; st="$(desc "$id" State.Name)"
        [[ "$st" == running ]] && { t_run="$(now)"; break; }
        sleep 1
    done
    pub="$(desc "$id" PublicIpAddress)"; printf -v "${role}_PUB" %s "$pub"; echo "$pub" > "$OUT/.pub-$role"
    echo "$(desc "$id" PrivateIpAddress)" > "$OUT/.priv-$role"
    local tries=0 err
    : > "$OUT/ssh-$role.txt"
    while (( $(date +%s) < deadline )); do
        if [[ -z "$t_banner" ]] && timeout 2 bash -c "exec 3<>/dev/tcp/$pub/22 && head -c 4 <&3 | grep -q SSH" 2>/dev/null; then t_banner="$(now)"; fi
        if [[ -n "$t_banner" ]]; then
            tries=$((tries + 1))
            if err="$(ssh "${SSHO[@]}" -i "$EC2_KEY_FILE" "$(user_of "$role")@$pub" true 2>&1)"; then t_ssh="$(now)"; err=ok; fi
            awk -v t0="$t0" -v t="$(now)" -v n="$tries" -v e="$(echo "$err" | tail -1 | sed 's/^[^ ]*@[^ ]*: //; s/ to host [^ ]*//' | tr -d '\r')" 'BEGIN{printf "%.1f s, try %d: %s\n", t-t0, n, e}' >> "$OUT/ssh-$role.txt"
            [[ -n "$t_ssh" ]] && break
        fi
        sleep 0.5
    done
    local os=al2023; [[ $role == L ]] && os=leandros
    awk -v t0="$t0" -v r="${t_run:-0}" -v b="${t_banner:-0}" -v s="${t_ssh:-0}" -v os="$os" -v role="$role" -v ty="$TYPE" -v n="$tries" \
        'BEGIN{printf "{\"bench\":\"boot\",\"os\":\"%s\",\"role\":\"%s\",\"type\":\"%s\",\"s_to_running\":%.1f,\"s_to_ssh_banner\":%.1f,\"s_to_ssh_command\":%.1f,\"ssh_tries\":%d}\n", os, role, ty, r?r-t0:-1, b?b-t0:-1, s?s-t0:-1, n}'
}

do_up() {
    (( DRY )) || [[ -n "${EC2_LEANDROS_AMI:-}" ]] || [[ -f "$EC2_IMAGE" ]] || die "EC2_IMAGE ($EC2_IMAGE) missing: scripts/ec2-image.sh $ARCH"
    AAMI="$(awsq ami-AL2023 ssm get-parameter --name "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-$SSMARCH" --query Parameter.Value --output text)"
    say "== LeandrOS AMI"
    if [[ -n "${EC2_LEANDROS_AMI:-}" ]]; then
        LAMI="$EC2_LEANDROS_AMI"   # reuse an AMI registered by an earlier session (skips the upload)
    elif (( DRY )); then
        "$SCRIPT_DIR/../ec2-ami.sh" --dry-run --image "$EC2_IMAGE" --name "$NAMEP-leandros" all "$ARCH" >&2 || true
        LAMI=ami-LEANDROS
    else
        LAMI="$(LEANDROS_EC2_REAL=1 "$SCRIPT_DIR/../ec2-ami.sh" --image "$EC2_IMAGE" --name "$NAMEP-$(git -C "$ROOT" rev-parse --short HEAD)-$$" all "$ARCH" | sed -n 's/^ami: //p')"
        [[ -n "$LAMI" ]] || die "AMI registration failed"
    fi
    if (( ! NOPEER )); then
        aws_ ec2 create-placement-group --group-name "$PG" --strategy cluster \
            --tag-specifications "ResourceType=placement-group,Tags=[{Key=$TAGK,Value=$TAGV}]" || { say "WARN: placement group refused (IAM)"; PG_OK=0; }
        aws_ ec2 authorize-security-group-ingress --group-id "$EC2_SG_ID" --protocol=-1 --source-group "$EC2_SG_ID" \
            --tag-specifications "ResourceType=security-group-rule,Tags=[{Key=$TAGK,Value=$TAGV}]" || say "WARN: security group self rule refused (IAM): peer traffic will not flow"
    fi
    local ud="$OUT/al2023-userdata.sh"
    if (( ! DRY )); then printf '#!/bin/sh\nshutdown -P +%s\n' "$EC2_MAX_MINUTES" > "$ud"; else ud=al2023-userdata.sh; fi
    local t0L t0A t0P
    t0L="$(now)"; L_ID="$(launch L "$LAMI" 1 "")"; t0A="$(now)"; A_ID="$(launch A "$AAMI" 1 "$ud")"; t0P="$(now)"; (( NOPEER )) || P_ID="$(launch P "$AAMI" 0 "$ud")"
    save_state
    # EC2_MAX_MINUTES is kept by a process that outlives this script (the LeandrOS instance has no user data to end itself).
    local ids="$L_ID $A_ID"; (( NOPEER )) || ids="$ids $P_ID"
    if (( DRY )); then say "+ ec2-watchdog.sh start $EC2_MAX_MINUTES $REGION $PROFILE $ids"; else
        "$SCRIPT_DIR/../ec2-watchdog.sh" start "$EC2_MAX_MINUTES" "$REGION" "$PROFILE" $ids >/dev/null \
            || { aws_ ec2 terminate-instances --instance-ids $ids >/dev/null; die "the watchdog did not start: $ids were ended"; }; fi
    if (( DRY )); then say "+ boot probes for L A P (running, ssh banner, ssh command)"; else
        boot_probe L "$t0L" > "$OUT/.boot-L" & boot_probe A "$t0A" > "$OUT/.boot-A" & { (( NOPEER )) || boot_probe P "$t0P" > "$OUT/.boot-P"; } & wait
        cat "$OUT"/.boot-? > "$OUT/boot.jsonl" 2>/dev/null; cat "$OUT/boot.jsonl"
        for r in L A P; do [[ -f "$OUT/.pub-$r" ]] || continue; printf -v "${r}_PUB" %s "$(<"$OUT/.pub-$r")"; printf -v "${r}_PRIV" %s "$(<"$OUT/.priv-$r")"; done
        save_state
    fi
    boot_logs
    say "== push the benchmark binary"
    for r in L A P; do
        (( NOPEER )) && [[ $r == P ]] && continue
        if (( DRY )); then echo "+ ssh $r: cat > $B  <  $OUT/bin/ec2bench-$ARCH" >&2; else
            ssh "${SSHO[@]}" -i "$EC2_KEY_FILE" "$(user_of "$r")@$(addr_of "$r")" "cat > $B && chmod +x $B" < "$OUT/bin/ec2bench-$ARCH" || die "push to $r failed"; fi
    done
    say "== peer servers"
    (( NOPEER )) || rssh P "nohup $B tcpsrv 5201 >/dev/null 2>&1 </dev/null & nohup $B udprr-server 5202 >/dev/null 2>&1 </dev/null & nohup $B tcprr-server 5203 >/dev/null 2>&1 </dev/null & sleep 1"
    discover_disks
    save_state
}

# Find the scratch EBS volume (8 GiB, no partitions, not the root) and the instance-store
# NVMe on each SUT. Never the root device: write tests are only run against these two.
DISCOVER='for d in /sys/block/nvme*n1; do n=$(basename $d); m=$(cat $d/device/model 2>/dev/null | tr -d " "); s=$(( $(cat $d/size) / 2097152 ));
 parts=$(ls $d 2>/dev/null | grep -c "^${n}p"); echo "$n model=$m gib=$s parts=$parts"; done'
discover_disks() {
    if (( DRY )); then echo "+ ssh L/A: discover EBS data volume and instance-store NVMe" >&2; return; fi
    for r in $ROLES; do
        local out; out="$(rssh "$r" "$DISCOVER" 2>/dev/null)"
        echo "$out" | sed "s/^/disks $r: /" >&2
        local ebs nvme
        ebs="$(echo "$out" | awk '/model=AmazonElasticBlockStore/ && /gib=8 / && /parts=0/ {print "/dev/"$1; exit}')"
        nvme="$(echo "$out" | awk '/model=AmazonEC2NVMeInstanceStorage/ {print "/dev/"$1; exit}')"
        if [[ $r == A ]]; then EBS_DEV_A="$ebs"; NVME_DEV_A="$nvme"; else EBS_DEV_L="${LEANDROS_EBS_DEV:-/dev/nvme1n1}"; NVME_DEV_L="${LEANDROS_NVME_DEV:-/dev/nvme2n1}"; fi
    done
}

# The start-up logs, taken right after the first command answered. LeandrOS: `ec2init` writes its own times since
# boot into the kernel log. AL2023: what systemd and cloud-init say about the same span.
boot_logs() {
    local r cmd
    for r in $ROLES; do
        if [[ $r == L ]]; then cmd='cat /proc/uptime; dmesg; cat /var/log/sshd.log'
        else cmd='cat /proc/uptime; systemd-analyze; sudo journalctl -b -o short-monotonic --no-pager -u sshd -u cloud-init-local -u cloud-init'; fi
        if (( DRY )); then echo "+ ssh $r: $cmd > OUT/boot-$r.txt" >&2; continue; fi
        rssh "$r" "$cmd" > "$OUT/boot-$r.txt" 2>&1
    done
}
diag() {  # diag <role> <label>: interrupt, disk queue and network card counters, appended to diag-<role>.txt
    local cmd='cat /proc/uptime /proc/interrupts /proc/nvme /proc/net/nic'
    [[ $1 == L ]] || cmd='cat /proc/uptime /proc/interrupts'
    if (( DRY )); then echo "+ ssh $1: $cmd  [$2]" >&2; return; fi
    { echo "=== $2"; rssh "$1" "$cmd"; } >> "$OUT/diag-$1.txt" 2>&1
}

# ---- run ----------------------------------------------------------------------
emit_cases() {  # emit_cases <role> <rep> : runs the suite on SUT <role>, one JSON line per result
    local r="$1" rep="$2" os=al2023 su peer sut ebs nvme
    [[ $r == L ]] && os=leandros
    su="$(sudo_of "$r")"; peer="${P_PRIV:-PEER}"; sut="${r}_PRIV"; sut="${!sut:-SUT}"
    if [[ $r == L ]]; then ebs="${EBS_DEV_L:-}"; nvme="${NVME_DEV_L:-}"; else ebs="${EBS_DEV_A:-}"; nvme="${NVME_DEV_A:-}"; fi
    local name cmd
    run1() {  # run1 <case-name> <role> <command>
        local line
        if (( DRY )); then echo "+ ssh $2: $3  [case $1 rep $rep os $os]" >&2; return; fi
        while IFS= read -r line; do
            [[ "$line" == \{* ]] && printf '%s\n' "${line/\{/{\"rep\":$rep,\"os\":\"$os\",\"case\":\"$1\",}"
        done < <(timeout 180 ssh -n "${SSHO[@]}" -i "$EC2_KEY_FILE" "$(user_of "$2")@$(addr_of "$2")" "$3" 2>&1) >> "$OUT/raw.jsonl"
    }
    local m="$MICROSECS" n="$NETSECS" d="$DISKSECS"
    # B6, B7, B8
    if want micro; then
        for c in syscall ctxsw futex fork mmap clock; do run1 "$c" "$r" "$su $B $c $m"; done
        run1 fault "$r" "$su $B fault"; run1 sleepjitter "$r" "$su $B sleepjitter"
    fi
    if want mem; then
        run1 memcpy "$r" "$su $B memcpy"; run1 stream1 "$r" "$su $B stream 1"; run1 stream2 "$r" "$su $B stream 2"
        # AL2023 once more without transparent huge pages, which LeandrOS does not have; then back on.
        if [[ $r == A ]]; then
            local thp=/sys/kernel/mm/transparent_hugepage/enabled
            run1 nothp_memcpy "$r" "o=\$(sed 's/.*\[\(.*\)\].*/\1/' $thp); echo never | sudo tee $thp >/dev/null; sudo $B memcpy; echo \$o | sudo tee $thp >/dev/null"
        fi
    fi
    if want net; then emit_net "$r" "$os"; fi
    if want blk; then diag "$r" "rep $rep before the disk rows"; emit_blk "$r"; diag "$r" "rep $rep after the disk rows"; fi
}
emit_net() {  # uses r, su, peer, sut, n, rep and run1 of emit_cases
    local r="$1" os="$2"
    # B2-B4 network. Peer mode: SUT is the client, the AL2023 peer the server. Loopback mode
    # (--no-peer): server and client both on the SUT, so only the stack is measured, not the NIC.
    local pf=""
    if (( NOPEER )); then
        peer=127.0.0.1; pf=lo_
        rssh "$r" "$su nohup $B tcpsrv 5201 >/dev/null 2>&1 </dev/null & $su nohup $B udprr-server 5202 >/dev/null 2>&1 </dev/null & $su nohup $B tcprr-server 5203 >/dev/null 2>&1 </dev/null & sleep 1"
    fi
    run1 ${pf}tcp "$r" "$su $B tcp $peer 5201 $n 1 S"; run1 ${pf}tcp "$r" "$su $B tcp $peer 5201 $n 1 R"
    run1 ${pf}tcp "$r" "$su $B tcp $peer 5201 $n 4 S"; run1 ${pf}tcp "$r" "$su $B tcp $peer 5201 $n 4 R"
    run1 ${pf}udprr "$r" "$su $B udprr $peer 5202 64 $n"; run1 ${pf}udprr "$r" "$su $B udprr $peer 5202 1400 $n"
    run1 ${pf}tcprr "$r" "$su $B tcprr $peer 5203 64 $n"; run1 ${pf}tcprr "$r" "$su $B tcprr $peer 5203 1400 $n"
    if (( NOPEER )); then
        rssh "$r" "$su nohup $B udpsink 5204 $n > /tmp/sink.out 2>&1 </dev/null &"; sleep 1
        run1 udp_lo_tx "$r" "$su $B udpblast 127.0.0.1 5204 64 $n"; sleep 3
        run1 udp_lo_rx "$r" "cat /tmp/sink.out"
    else
        rssh P "nohup $B udpsink 5204 $n > /tmp/sink.out 2>&1 </dev/null &"; sleep 1
        run1 udp_tx "$r" "$su $B udpblast $peer 5204 64 $n"; sleep 3
        run_peer_sink "$os"
        rssh "$r" "$su nohup $B udpsink 5205 $n > /tmp/sink.out 2>&1 </dev/null &"; sleep 1
        rssh P "$B udpblast $sut 5205 64 $n" >/dev/null; sleep 3
        run1 udp_rx "$r" "cat /tmp/sink.out"
    fi
}
emit_blk() {  # uses su, ebs, nvme, d, rep, os and run1 of emit_cases
    local r="$1"
    # B5: storage (raw scratch devices only)
    local dev label
    for pair in "ebs:$ebs" "nvme:$nvme"; do
        label="${pair%%:*}"; dev="${pair#*:}"
        [[ -n "$dev" || $DRY == 1 ]] || { say "no $label device on $os, skipping"; continue; }
        if (( ! DRY )); then   # write tests only on the 8 GiB scratch volume / the large instance-store disk
            local sz; sz="$(rssh "$r" "$su $B blk $dev randread 4096 1 0.2 1" 2>/dev/null | sed -n 's/.*"size_mib":\([0-9]*\).*/\1/p' | head -1)"
            if [[ "$label" == ebs && "$sz" != 8192 ]] || [[ "$label" == nvme && "${sz:-0}" -lt 51200 ]]; then say "$label $dev on $os has size '${sz:-?}' MiB, not the scratch device: skipped"; continue; fi
        fi
        local w="env EC2BENCH_ALLOW_WRITE=1"
        run1 "blk_$label" "$r" "$su $B blk $dev randread 4096 1 $d 1"
        run1 "blk_$label" "$r" "$su $B blk $dev randread 4096 16 $d 1"
        run1 "blk_$label" "$r" "$su $w $B blk $dev randwrite 4096 1 $d 1"
        run1 "blk_$label" "$r" "$su $w $B blk $dev randwrite 4096 16 $d 1"
        run1 "blk_$label" "$r" "$su $B blk $dev seqread 131072 4 $d 1"
        run1 "blk_$label" "$r" "$su $w $B blk $dev seqwrite 131072 4 $d 1"
    done
}
run_peer_sink() {  # fetch the peer-side sink result of the tx test (the receive side of SUT tx)
    local os="$1"
    (( DRY )) && { echo "+ ssh P: cat /tmp/sink.out  [case udp_tx_rx_at_peer]" >&2; return; }
    rssh P "cat /tmp/sink.out" 2>/dev/null | grep '^{' | sed "s/^{/{\"rep\":$rep,\"os\":\"$os\",\"case\":\"udp_tx_peer_rx\",/" >> "$OUT/raw.jsonl"
}
collect_meta() {
    say "== metadata"
    for r in $ROLES P; do
        (( NOPEER )) && [[ $r == P ]] && continue
        if (( DRY )); then echo "+ ssh $r: uname -srm; clocksource; ena version; nproc" >&2; continue; fi
        { echo "## $r"; rssh "$r" 'uname -srm; nproc; cat /sys/devices/system/clocksource/clocksource0/current_clocksource 2>&1; cat /sys/module/ena/version 2>&1; cat /proc/net/nic 2>&1 | head -20'; } >> "$OUT/meta.txt"
    done
}
ensure_binary() {  # push the binary to the SUTs that lack it (idempotent)
    (( DRY )) && return
    for r in $ROLES; do
        rssh "$r" "test -x $B" 2>/dev/null || ssh "${SSHO[@]}" -i "$EC2_KEY_FILE" "$(user_of "$r")@$(addr_of "$r")" "cat > $B && chmod +x $B" < "$OUT/bin/ec2bench-$ARCH" || die "push to $r failed"
    done
}
do_run() {
    load_state
    ensure_binary
    [[ -n "${EBS_DEV_A:-}${EBS_DEV_L:-}" ]] || discover_disks
    collect_meta
    local rep
    for ((rep = 1; rep <= REPS; rep++)); do
        for r in $ROLES; do say "== rep $rep/$REPS: $r"; emit_cases "$r" "$rep"; done
    done
}

# ---- down ---------------------------------------------------------------------
do_down() {
    load_state
    say "== teardown ($NAMEP-*)"
    local ids; ids="$(awsq "i-DRY" ec2 describe-instances --filters "Name=tag:$TAGK,Values=$TAGV" "Name=tag:Name,Values=$NAMEP-*" \
        "Name=instance-state-name,Values=pending,running,stopping,stopped" --query 'Reservations[].Instances[].InstanceId' --output text)"
    if [[ -n "$ids" ]]; then
        aws_ ec2 terminate-instances --instance-ids $ids >/dev/null; aws_ ec2 wait instance-terminated --instance-ids $ids
        if (( DRY )); then say "+ ec2-watchdog.sh stop $ids"; else "$SCRIPT_DIR/../ec2-watchdog.sh" stop $ids; fi
    fi
    local amis; amis="$(awsq "ami-DRY" ec2 describe-images --owners self --filters "Name=tag:$TAGK,Values=$TAGV" "Name=name,Values=$NAMEP-*" --query 'Images[].ImageId' --output text)"
    for ami in $amis; do
        local snap; snap="$(awsq snap-DRY ec2 describe-images --image-ids "$ami" --query 'Images[0].BlockDeviceMappings[0].Ebs.SnapshotId' --output text)"
        LEANDROS_EC2_REAL=1 EC2_AMI_ID="$ami" EC2_SNAPSHOT_ID="$snap" "$SCRIPT_DIR/../ec2-ami.sh" $( ((DRY)) && echo --dry-run ) teardown "$ARCH" >&2
    done
    if (( ! NOPEER )); then
        aws_ ec2 delete-placement-group --group-name "$PG"
        aws_ ec2 revoke-security-group-ingress --group-id "$EC2_SG_ID" --protocol=-1 --source-group "$EC2_SG_ID" >/dev/null
    fi
    verify_clean
}
verify_clean() {
    say "== verify: tagged leftovers (all must be empty)"
    local f="Name=tag:$TAGK,Values=$TAGV"
    aws_ ec2 describe-instances --filters "$f" "Name=instance-state-name,Values=pending,running,stopping,stopped,shutting-down" --query 'Reservations[].Instances[].InstanceId' --output text
    aws_ ec2 describe-volumes --filters "$f" --query 'Volumes[].VolumeId' --output text
    aws_ ec2 describe-snapshots --owner-ids self --filters "$f" --query 'Snapshots[].SnapshotId' --output text
    aws_ ec2 describe-images --owners self --filters "$f" --query 'Images[].ImageId' --output text
    aws_ ec2 describe-spot-instance-requests --filters "$f" "Name=state,Values=open,active" --query 'SpotInstanceRequests[].SpotInstanceRequestId' --output text
    aws_ ec2 describe-placement-groups --filters "$f" --query 'PlacementGroups[].GroupName' --output text
}

do_report() { python3 -I "$SCRIPT_DIR/aggregate.py" "$OUT/raw.jsonl" "$OUT/boot.jsonl" "$ARCH" "$TYPE"; }

case "$CMD" in
    build)  do_build ;;
    up)     do_build; do_up ;;
    run)    do_run ;;
    down)   do_down ;;
    report) do_report ;;
    all)    do_build
            trap 'do_down' EXIT INT TERM
            do_up && do_run && do_report ;;
esac
