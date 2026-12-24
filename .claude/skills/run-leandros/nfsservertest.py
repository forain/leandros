#!/usr/bin/env python3
"""nfsservertest.py -- the kernel's NFS 4.2 client against a real server: Linux's own (nfsd), in a small VM of linuxtool.py.

Needs a kernel with CONFIG_NFS_FS=y (`--kcfg nfs`) and runs in the VM of the suite `nfs`. The server's VM has a disk with ext4 on it,
exports that as the root of its NFS tree and is reached through a port of the host (10.0.2.2 in the guest, 192.168.105.1 under vmnet). It also mounts its own
export with Linux's client: the "other machine" that changes files and takes locks. What the guest writes is compared with the
server's disk, never with what the guest itself reads back.

Not covered: a restart of the server. Linux takes files back after that only with its program nfsdcld, which the small VM lacks;
/bin/nfstest does it against the server inside the test.
Usage: LEANDROS_RUN_ID=<run> python3 nfsservertest.py        (the guest is up)
"""
import os
import re
import shlex
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import linuxtool  # noqa: E402

DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MNT = "/tmp/nfsmnt"      # as in userland/nfstest
SRV, PEER = "/srv", "/mnt/peer"
# linux/nfsd/export.h: INSECURE_PORT (the host's end has any port), NOSUBTREECHECK, FSID
EXPORT = 0x2 | 0x400 | 0x2000
# What rpc.nfsd and mountd do, without them: the three tables of the kernel are filled beforehand. Each line has to arrive in one
# write, which echo does; printf of busybox sends the end of the line by itself, and the kernel refuses that (EINVAL).
# Version 4 alone, so no portmapper.
SERVER = f"""set -ex
ip link set lo up; ip addr add 10.0.2.15/24 dev eth0; ip link set eth0 up
mkfs.ext4 -q -F /dev/lt0; mkdir -p {SRV} {PEER}; mount -t ext4 /dev/lt0 {SRV}; rmdir {SRV}/lost+found
mount -t nfsd nfsd /proc/fs/nfsd
E=$(( $(date +%s) + 86400 ))
for A in 10.0.2.2 127.0.0.1; do echo "nfsd $A $E all" > /proc/net/rpc/auth.unix.ip/channel; done
echo "all {SRV} $E {EXPORT} 65534 65534 0" > /proc/net/rpc/nfsd.export/channel
echo 'all 1 \\x00000000 '"$E {SRV}" > /proc/net/rpc/nfsd.fh/channel
echo 10 > /proc/fs/nfsd/nfsv4leasetime; echo 10 > /proc/fs/nfsd/nfsv4gracetime
echo "-3 +4 +4.1 +4.2" > /proc/fs/nfsd/versions
echo "tcp 2049" > /proc/fs/nfsd/portlist
echo 4 > /proc/fs/nfsd/threads
echo Y > /proc/fs/nfsd/v4_end_grace || true
mount -t nfs4 -o vers=4.2,addr=127.0.0.1,clientaddr=127.0.0.1 127.0.0.1:/ {PEER}
"""
fails = []


def check(name, good, detail=""):
    print(f"nfsserver_{name}: {'PASS' if good else 'FAIL'}{'' if good or not detail else ' (' + str(detail)[-400:] + ')'}", flush=True)
    if not good:
        fails.append(name)
    return good


def guest(cmd, t=120):
    """(exit status, output) of a command line in the guest."""
    p = subprocess.run(DRV + ["run", f"sh -c {shlex.quote(cmd)}; echo \"@RC\"\"$?.\"", str(t)], capture_output=True, text=True, errors="replace", timeout=t + 90)
    out = p.stdout.replace("\r", "")
    m = re.search(r"@RC(\d+)\.", out)
    return (int(m.group(1)) if m else -1), out[:m.start()] if m else out + p.stderr


def hash_of(out):
    m = re.search(r"\b([0-9a-f]{64})\b", out)
    return m.group(1) if m else None


def free_port(addr):
    with socket.socket() as s:
        s.bind((addr, 0))
        return s.getsockname()[1]


def until(f, limit):
    end = time.time() + limit
    while not f():
        if time.time() > end:
            return False
        time.sleep(0.5)
    return True


def cases(linux, host, port):
    def lx(cmd, t=120):
        rc, out, err = linux.sh(cmd, t)
        return rc, out.decode(errors="replace") + err.decode(errors="replace")

    def lx_hash(cmd):
        return hash_of(lx(cmd)[1])

    rc, out = guest(f"mkdir -p {MNT}; mount -t nfs4 -o vers=4.2,port={port} {host}:/ {MNT}; R=$?; grep -q ' {MNT} nfs4 ' /proc/mounts && exit $R")
    if not check("mount", rc == 0, out):
        print(lx("dmesg | tail -n 30; cat /proc/fs/nfsd/versions /proc/fs/nfsd/portlist /proc/fs/nfsd/threads; "
                 "cat /proc/net/rpc/auth.unix.ip/content /proc/net/rpc/nfsd.export/content /proc/net/rpc/nfsd.fh/content")[1])
        return

    # Data, both ways. cp returns after close(), so the server has it then.
    t = time.time()
    rc, out = guest(f"head -c 8000001 /dev/urandom > /tmp/nfs.r; cp /tmp/nfs.r {MNT}/big; sha256sum /tmp/nfs.r", 300)
    check("write", rc == 0 and hash_of(out) is not None and hash_of(out) == lx_hash(f"sha256sum {SRV}/big"), out)
    want = lx_hash(f"head -c 8000003 /dev/urandom > {PEER}/theirs; sha256sum {SRV}/theirs")
    rc, out = guest(f"sha256sum {MNT}/theirs", 300)
    check("read", rc == 0 and want is not None and hash_of(out) == want, out)
    print(f"  8 MB written and 8 MB read in {time.time() - t:.1f} s, with the commands around them")

    # Close-to-open: a change by the other client is seen by the next open.
    lx(f"echo one > {PEER}/shared")
    a = guest(f"cat {MNT}/shared")[1]
    lx(f"echo two, longer > {PEER}/shared")
    b = guest(f"cat {MNT}/shared")[1]
    check("close_to_open", "one" in a and "two, longer" in b, (a, b))

    # Appends of both, in turns.
    for i in range(3):
        guest(f"echo guest {i} >> {MNT}/log")
        lx(f"echo peer {i} >> {PEER}/log")
    out = lx(f"cat {SRV}/log")[1]
    check("append", out.split("\n")[:6] == [f"{w} {i}" for i in range(3) for w in ("guest", "peer")], out)

    # Directories: many names, both ways.
    rc, out = guest(f"mkdir {MNT}/d && I=0; while [ $I -lt 500 ]; do : > {MNT}/d/file-$I; I=$((I + 1)); done", 300)
    n = lx(f"ls {SRV}/d | wc -l")[1].strip()
    check("create_500", rc == 0 and n == "500", (rc, n, out))
    want = lx_hash(f"mkdir {PEER}/e; I=0; while [ $I -lt 3000 ]; do echo $I > {SRV}/e/a-longer-name-of-a-file-$I; I=$((I + 1)); done; ls {SRV}/e | LC_ALL=C sort | sha256sum")
    rc, out = guest(f"ls {MNT}/e | LC_ALL=C sort | sha256sum", 300)
    check("readdir_3000", rc == 0 and want is not None and hash_of(out) == want, out)
    rc, out = guest(f"rmdir {MNT}/d")
    check("rmdir_of_a_full_directory", rc not in (0, -1) and lx(f"ls {SRV}/d | wc -l")[1].strip() == "500", (rc, out))

    # Names and attributes, as the server's disk has them.
    rc, out = guest(f"cd {MNT} && echo 12345 > f1 && ln f1 f2 && mv f1 f3 && ln -s d/file-7 sym && chmod 640 f3 && chown 1000:1001 f3 && touch -d @1577934245 f3 && mv f3 d/f4")
    out2 = lx(f"stat -c '%a %u %g %h %s %Y %n' {SRV}/f2 {SRV}/d/f4; readlink {SRV}/sym; ls {SRV}/f1 {SRV}/f3")[1]
    check("names_and_attributes", rc == 0 and out2.count("640 1000 1001 2 6 1577934245 ") == 2 and "\nd/file-7\n" in out2 and out2.count("No such file") == 2, (out, out2))
    rc, out = guest(f"truncate -s 3 {MNT}/f2 && dd if=/tmp/nfs.r of={MNT}/sparse bs=1000 count=2 seek=3000 conv=notrunc && cp {MNT}/big {MNT}/copy && rm {MNT}/big", 300)
    out2 = lx(f"cat {SRV}/f2; echo; stat -c 'size %s' {SRV}/sparse; ls {SRV}/big")[1]
    check("truncate_and_remove", rc == 0 and out2.startswith("123\n") and "size 3002000" in out2 and "No such file" in out2, (out, out2))
    same = guest("(head -c 3000000 /dev/zero; head -c 2000 /tmp/nfs.r) | sha256sum; sha256sum /tmp/nfs.r")[1]
    want = re.findall(r"\b[0-9a-f]{64}\b", same)
    got = re.findall(r"\b[0-9a-f]{64}\b", lx(f"sha256sum {SRV}/sparse {SRV}/copy")[1])
    check("sparse_and_copy", len(want) == 2 and got == want, (want, got))

    # Removed while open: still readable, and nothing stays behind.
    rc, out = guest(f"cd {MNT} && echo still here > gone && (rm gone; cat) < gone | tr a-z A-Z")
    check("removed_while_open", "STILL HERE" in out and until(lambda: ".nfs" not in lx(f"ls -A {SRV}")[1], 15), (out, lx(f"ls -A {SRV}")[1][-300:]))

    # The server decides who may read; root has read the file before, so its data is cached.
    lx(f"echo root only > {SRV}/secret; chmod 600 {SRV}/secret; echo for all > {SRV}/public; chmod 644 {SRV}/public")
    out = guest(f"cat {MNT}/secret {MNT}/public; /bin/nfstest --as 1000 /bin/cat {MNT}/public; echo US\"\"ER; /bin/nfstest --as 1000 /bin/cat {MNT}/secret; echo SECRET_RC=$?")[1]
    first, _, rest = out.partition("USER")
    check("permissions", first.count("for all") == 2 and first.count("root only") == 1 and "root only" not in rest and re.search(r"SECRET_RC=[1-9]", rest), out)

    # A directory whose entries go while it is listed, as the server's file system numbers them.
    rc, out = guest(f"rm -r {MNT}/e", 300)
    check("rm_r_3000", rc == 0 and "No such file" in lx(f"ls -d {SRV}/e")[1], out)

    # Locks between two machines. The peer's lock of the whole file becomes one on the server, as ours does. The flock of busybox opens
    # a file read-only, and Linux's client refuses an exclusive lock through that (EBADF); so the shell opens it, and flock gets the number.
    def peer_lock():
        """True: the peer got the lock (and has given it back); False: refused; None: something else went wrong."""
        out = lx(f"flock -n 9 9<> {PEER}/locked; echo RC=$?")[1]
        return {"RC=0": True, "RC=1": False}.get(out.strip())
    lx(f": > {PEER}/locked")
    check("the_peer_can_lock", peer_lock(), "without a lock of ours")
    guest("/bin/nfstest --lock > /dev/null 2>&1 & echo $! > /tmp/nfs.lock; sleep 2")
    held = (peer_lock(), lx("cat /proc/locks")[1])
    check("our_lock_holds_there", held[0] is False and re.search(r"POSIX\s+\S+\s+WRITE", held[1]), held)
    guest("kill -9 $(cat /tmp/nfs.lock)")
    check("our_lock_goes_with_its_program", until(peer_lock, 15), lx("cat /proc/locks")[1])
    lx(f"(flock 9; sleep 12) 9<> {PEER}/locked > /dev/null 2>&1 &")
    time.sleep(1)
    out = guest("/bin/nfstest --trylock")[1]
    check("their_lock_holds_here", "REFUSED errno 11" in out, out)
    rc, out = guest("/bin/nfstest --waitlock", 90)
    m = re.search(r"LOCKED after (\d+) ms", out)
    check("we_wait_for_their_lock", rc == 0 and m and int(m.group(1)) >= 1000, out)

    # The network is away for some seconds in the middle of a write.
    guest(f"rm -f /tmp/nfs.done; sh -c 'cp /tmp/nfs.r {MNT}/gap1; cp /tmp/nfs.r {MNT}/gap2; echo RC=$? > /tmp/nfs.done' > /dev/null 2>&1 &")
    lx("ip link set eth0 down; sleep 6; ip link set eth0 up")
    done = until(lambda: "RC=" in guest("cat /tmp/nfs.done")[1], 180)
    got = re.findall(r"\b[0-9a-f]{64}\b", lx(f"sha256sum {SRV}/gap1 {SRV}/gap2")[1])
    check("network_away", done and len(want) == 2 and got == [want[1]] * 2, (done, got))

    # The end: nothing of ours is left on the server.
    rc, out = guest(f"umount {MNT}; R=$?; grep -c ' {MNT} ' /proc/mounts; exit $R")
    lx(f"umount {PEER}")
    left = until(lambda: lx("ls /proc/fs/nfsd/clients | wc -l")[1].strip() == "0", 15)
    check("umount", rc == 0 and left, (out, lx("cat /proc/fs/nfsd/clients/*/info")[1]))
    out = lx(f"umount {SRV} 2>&1; echo 0 > /proc/fs/nfsd/threads; echo > /proc/net/rpc/nfsd.export/flush; umount {SRV}; dmesg | grep -E 'BUG:|WARNING:'")[1]
    check("server_has_no_complaint", not re.search(r"BUG:|WARNING:", out), out)


def main():
    linuxtool.install_infra_hook()
    if "nfs4" not in guest("cat /proc/filesystems")[1]:
        print("FAIL nfsservertest: this kernel has no NFS client; run it with --kcfg nfs")
        return 1
    # The host as the guest sees it, and the address there that the port is opened on: never one that other machines reach.
    host, addr = ("10.0.2.2", "127.0.0.1") if "10.0.2." in guest("cat /proc/net/nic")[1] else ("192.168.105.1",) * 2
    port = free_port(addr)
    with tempfile.TemporaryDirectory(prefix="nfsserver-") as d:
        img = os.path.join(d, "disk.img")
        with open(img, "wb") as f:
            f.truncate(512 << 20)
        net = ["-netdev", f"user,id=n0,hostfwd=tcp:{addr}:{port}-10.0.2.15:2049", "-device", "virtio-net-pci,netdev=n0"]
        with linuxtool.Session([img], writable=True, modules=("virtio_net", "nfsd", "nfsv4"), qemu_args=net) as linux:
            rc, out, err = linux.sh(SERVER, 120)
            if rc:
                raise linuxtool.InfraError(f"the server did not start (rc {rc}): {(out + err).decode(errors='replace')[-600:]} "
                                           + linux.sh("dmesg | tail -n 20")[1].decode(errors="replace"))
            print(f"server: Linux {linux.guest_kernel} ({linux.accel}), port {port}")
            try:
                cases(linux, host, port)
            finally:
                guest(f"kill -9 $(cat /tmp/nfs.lock) 2>/dev/null; umount -l {MNT} 2>/dev/null; rm -f /tmp/nfs.*", 60)
    print("PASS nfsservertest" if not fails else f"FAIL nfsservertest {fails}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
