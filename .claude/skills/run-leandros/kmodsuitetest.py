#!/usr/bin/env python3
"""kmodsuitetest - real kmodctl load/unload of the drivers that build as modules (lane kmodsuite).

The default image has every driver built in, so this test first makes a private variant of the tree
(reflink copy next to it), writes CONFIG_MODULES=y + VIRTIO_NET/NVME/IWLWIFI/BRCMF=m into the copy's .config and
builds it (CONFIG_ENA/R8169=m too; QEMU has neither NIC, so they get the load-only smoke) (aarch64: KMOD_EXTRA adds the Raspberry Pi modules). The default build and the
images of the tree under test are never touched. Then, in a QEMU guest with an extra NVMe disk:
  virtio_net  3 unload/load cycles: eth0 gone after rmmod, back after load, DHCP + ping of the gateway each time
  nvme        load, read a known block of the QEMU nvme disk, rmmod refused (EBUSY) while an fd is open,
              rmmod after close, 3 cycles
  Pi modules  aarch64: sdhci, v3d, rpi_hevc, bcm2711_thermal, macb, hdmi_audio on this non-Pi machine, with 4 GiB (the
              Pi 4 registers are RAM) and in a second boot with 1 GiB (they are nothing): ENODEV and no access
  iwlwifi / brcmf / ena / r8169 / nvidia   load-only smoke without a device: load, listed with refcount 0, rmmod, gone (x2)
              (nvidia: x86_64 with libnvrm.a only, CONFIG_NVIDIA=m; ENODEV without a GPU; "skipped" line otherwise)
  thermal / thermal_sim   provider unloaded and loaded again while a reader has its files open; the core stays
  modprobe helper   a boot of its own with kmod.helper=1: the kernel's own loading obeys /etc/modprobe.d
  whole run   no panic / oops / data abort / Zombie in the console log
Usage: kmodsuitetest.py [arch]   (default $LEANDROS_TEST_ARCH)
"""
import glob
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "x86_64")
rid = os.environ.get("LEANDROS_RUN_ID", "x").replace("/", "_")
VAR = f"{REPO}-kmodvar-{arch}-{os.getpid()}"
import vartree  # noqa: E402
vartree.guard(VAR, REPO, arch, keep=False)
MAGIC = b"KMODSUITE-NVME-BLOCK1-OK"
fails = []
# Modules for the Raspberry Pi's fixed register blocks (sdhci as its Pi 4 variant, whose registers are at 0xFE300000).
# The guest is QEMU `virt`: each has to refuse to load before it touches an address.
PI_MODS = ("sdhci", "v3d", "rpi_hevc", "bcm2711_thermal", "macb", "hdmi_audio")
SDHCI_PI4 = 0xFE300000
# The ones that check the board themselves (macb and hdmi_audio wait for a device the kernel announces). Their ENODEV alone
# proves nothing: a read of an address with no device can return 0 (HVF, KVM), and the driver then gives up with ENODEV too.
PI_CHECKED = ("sdhci", "v3d", "rpi_hevc", "bcm2711_thermal")


def openrm_lib():
    """libnvrm.a for the nvidia module (NVRM_LIB_DIR, else the OpenRM cache), or None: the nvidia smoke is skipped then."""
    for dd in (os.environ.get("NVRM_LIB_DIR", ""),
               os.path.join(os.environ.get("OPENRM_CACHE") or os.path.expanduser("~/.cache/leandros/openrm"), "build-x86_64")):
        if dd and os.path.isfile(os.path.join(dd, "libnvrm.a")):
            return os.path.join(dd, "libnvrm.a")
    return None


NVIDIA_MOD = arch == "x86_64" and openrm_lib() is not None


def check(name, ok, detail=""):
    print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
    if not ok:
        try:
            with open("/tmp/kmodsuite-diag.txt", "a") as fh:
                fh.write(f"FAIL {name}\n{detail}\n")
        except OSError:
            pass
    if not ok:
        fails.append(name)


def build_id(path):
    """GNU build-id (hex) of an ELF, or None."""
    r = subprocess.run(["readelf", "-n", path], capture_output=True, text=True, errors="replace")
    m = re.search(r"Build ID:\s*([0-9a-f]+)", r.stdout)
    return m.group(1) if m else None


def build():
    # In a runtests shard REPO is a view of symlinks into the real checkout; copying it with cp -a would copy
    # the symlinks, so the variant build would write (and the stale-kernel delete would hit) the base tree.
    # Copy the real checkout instead.
    src = os.path.dirname(os.path.realpath(os.path.join(REPO, "scripts")))
    # The farm's rw tree also holds logs/ (with every shard's tree and this variant's own directory): skip it.
    os.makedirs(VAR, exist_ok=True)
    ents = [os.path.join(src, n) for n in sorted(os.listdir(src)) if n != "logs" and not n.startswith(".busy")]
    r = subprocess.run(["cp", "-a", "--reflink=auto", *ents, VAR + "/"], capture_output=True, text=True, errors="replace")
    if r.returncode:
        print("FAIL: cp of tree: " + r.stderr[-300:])
        return False
    # A copied final kernel must never survive a failed rebuild and masquerade as the variant's.
    if os.path.realpath(os.path.join(VAR, "target")) != os.path.join(VAR, "target"):
        print("FAIL: variant tree shares its target dir with another tree")
        return False
    for stale in glob.glob(os.path.join(VAR, "target", f"final-{arch}", "kernel*")):
        os.unlink(stale)
    with open(os.path.join(VAR, ".config"), "w") as f:
        f.write("CONFIG_MODULES=y\nCONFIG_VIRTIO_NET=m\nCONFIG_NVME=m\nCONFIG_IWLWIFI=m\nCONFIG_BRCMF=m\nCONFIG_ENA=m\nCONFIG_R8169=m\nCONFIG_THERMAL=m\nCONFIG_THERMAL_SIM=m\n" + ("CONFIG_NVIDIA=m\n" if NVIDIA_MOD else ""))
    env = dict(os.environ, KMOD_ONLY="1", KMOD_EXTRA=" ".join(("hellofs",) + (PI_MODS if arch == "aarch64" else ())), KMOD_BOARD="raspi4b" if arch == "aarch64" else "", LEANDROS_RUN_ID=f"{rid}-var")
    env.pop("KMOD_TEST", None)
    with open(os.path.join(VAR, "kmodsuite-build.log"), "w") as lg:
        r = subprocess.run(["./scripts/build-all.sh", "--arch", arch], cwd=VAR, env=env, stdout=lg,
                           stderr=subprocess.STDOUT)
    if r.returncode:
        print(f"FAIL: variant build rc={r.returncode}")
        print(subprocess.run(["tail", "-n", "25", os.path.join(VAR, "kmodsuite-build.log")],
                             capture_output=True, text=True, errors="replace").stdout)
        return False
    return True


def main():
    if not build():
        return 1
    nv = os.path.join(VAR, "kmodsuite-nvme.img")
    with open(nv, "wb") as f:
        f.truncate(4 << 20)
        f.seek(512)
        f.write(MAGIC)
    # A second disk with an f2fs volume, for a mount that is detached and still used.
    nv2 = os.path.join(VAR, "kmodsuite-nvme2.img")
    subprocess.run([sys.executable, os.path.join(REPO, "scripts", "mkfs-f2fs-home.py"), "create", nv2, "--size", "64M"],
                   check=True, stdout=subprocess.DEVNULL)
    label = "kmodsuite".encode("utf-16-le")  # not the label the system mounts by itself
    with open(nv2, "r+b") as f:
        for base in (0, 4096):
            f.seek(base + 1024 + 124)
            f.write(label + bytes(1024 - len(label)))
    # The farm points the driver at the images of the tree under test through env: boot the variant's own instead.
    env = dict(os.environ, LEANDROS_RUN_ID=f"{rid}-var",
               LEANDROS_DISK_IMAGE=os.path.join(VAR, f"leandros-limine-{arch}.img"),
               LEANDROS_ROOT_IMAGE=os.path.join(VAR, f"f2fs-data0-{arch}.img"),
               LEANDROS_VARS_FD=os.path.join(VAR, f"{arch}_vars.fd"),
               LEANDROS_QEMU_EXTRA=f"-drive if=none,id=kmnv,format=raw,file={nv} -device nvme,drive=kmnv,serial=kmodsuite"
                                    f" -drive if=none,id=kmnw,format=raw,file={nv2} -device nvme,drive=kmnw,serial=kmodsuite2")
    drv = [sys.executable, os.path.join(VAR, ".claude/skills/run-leandros/driver.py")]

    def d(*a, timeout=300):
        p = subprocess.run(drv + list(a), capture_output=True, text=True, errors="replace", timeout=timeout, env=env, cwd=VAR)
        return p.returncode, p.stdout + p.stderr

    def run(cmd, to=120):
        o = d("run", cmd, str(to), timeout=to + 60)[1]
        # kernel [FORK]/diag lines land in the middle of the serial capture and glue onto the next echo: drop them
        # before matching, and keep the cleaned text in the log so a failure can be read.
        # One that is printed between a command's text and its newline ("1[   62.347416] [kmod nvme] ...\n\n") goes with its own newline.
        o = re.sub(r"(?<=[^\n])\[ *\d+\.\d{6}\] \[[^\n]*\n", "", o)
        o = "\n".join(l for l in o.splitlines() if not re.match(r"^\[\s*\d+\.\d+\]", l))
        o = re.sub(r"(?<=\d)(?=(RM_RC|LD_RC|BUSY_RC)=)", "\n", o)
        print("    | " + o.strip().replace("\n", " / ")[-400:], flush=True)
        return o

    def phys(addr, words):
        """Guest physical memory through the QEMU monitor, or None where the machine has nothing at `addr`."""
        o = d("qmp", "human-monitor-command", '{"command-line": "xp /%dwx 0x%x"}' % (words, addr), timeout=60)[1]
        w = [int(x, 16) for x in re.findall(r"\b0x([0-9a-f]{8})\b", o)]
        return w if len(w) == words else None

    def pi4_untouched(what):
        """4G: RAM at the Pi 4 SD host's registers without the driver's bring-up values. An ENODEV alone proves nothing: the
        driver also gave up with ENODEV after it had written reset 0x01 (+0x2F) and clock divider 0xFF (+0x2D) there."""
        w = phys(SDHCI_PI4, 16)
        check(f"4G: no SD host register write in the RAM at 0x{SDHCI_PI4:x} {what}", w is not None and w[11] & 0xFF00FF00 != 0x0100FF00,
              " ".join(f"{x:08x}" for x in w[8:]) if w else "no memory there")

    def pi_mods(mem):
        """Load every Pi module twice. sdhci reaches the Pi 4 registers through the kernel's RAM mapping: with 1G there is no
        RAM and an access faults, with 4G it is ordinary RAM and a write goes unnoticed. It is in modules/BOOT, so the boot
        has already loaded it once. The Pi 5 addresses of the others are never RAM here and an access need not fault: the
        proof for them is the board check's log line, which it writes before the driver maps anything."""
        if mem == "4G":
            pi4_untouched("after the boot-time load")
        else:
            check(f"{mem}: nothing at 0x{SDHCI_PI4:x}", phys(SDHCI_PI4, 16) is None)
        for mod in PI_MODS:
            for i in (1, 2):
                refused = f"dmesg | grep -c '.kmod {mod}. .*wrong board: .*no register touched'"
                o = run(f"a=$({refused}); kmodctl load {mod}; echo LD_RC=$?; n=$(grep '^{mod} ' /proc/modules | wc -l); b=$({refused}); "
                        "echo REFUSED=$((b-a)); echo LISTED=$((n)); echo SM_END")
                check(f"{mem}: {mod} #{i} on a machine that is no Pi: ENODEV, not listed",
                      "No such device" in o and "LISTED=0" in o, o.strip()[-300:])
                if "LISTED=" not in o:
                    return   # the guest died in the load: do not wait out the timeouts of the rest
                if mod in PI_CHECKED:
                    check(f"{mem}: {mod} #{i} refused by its board check", re.search(r"REFUSED=1\b", o) is not None, o.strip()[-120:])
                if mod == "sdhci" and mem == "4G":
                    pi4_untouched(f"after load #{i}")
        o = run("cat /proc/uptime; echo ALIVE_END")
        check(f"{mem}: guest alive after the Pi modules", re.search(r"^\d+\.\d+ ", o, re.M) is not None, o.strip()[-120:])

    def cmdline(line):
        r = subprocess.run([os.path.join(VAR, "scripts", "set-image-cmdline.sh"), os.path.join(VAR, f"leandros-limine-{arch}.img"), line],
                           capture_output=True, text=True, errors="replace")
        check(f"set the command line '{line}'", r.returncode == 0, r.stderr[-200:])
        return r.returncode == 0

    def helper_boot():
        """kmod.helper=1: what the kernel loads by itself goes through modprobe, so /etc/modprobe.d counts."""
        def has(o, *want):
            lines = [l.strip() for l in o.replace("\r", "").splitlines()]
            return all(w in lines for w in want)
        # The kernel log also holds what the console shows, this command line too: [x]y does not match itself.
        conf = "/etc/modprobe.d/kh.conf"
        mnt = "mount -t %s -o ro none /mnt/kh 2>/dev/null"
        o = run("mkdir -p /mnt/kh /root/kh /etc/modprobe.d; echo PATH=$(cat /proc/sys/kernel/modprobe); echo ON=$(dmesg | grep -a -c '[r]equested from modprobe from here'); echo H1_END")
        check("helper: the path in /proc/sys/kernel/modprobe, on after the real root is mounted", has(o, "PATH=/usr/sbin/modprobe", "ON=1"), o.strip()[-200:])
        # Without the option the kernel loads hellofs here: it does not read modprobe.d.
        o = run(f"echo 'blacklist hellofs' > {conf}; {mnt % 'hellofs'}; echo M_RC=$?; echo LISTED=$(grep -c '^hellofs ' /proc/modules); "
                f"rm {conf}; {mnt % 'hellofs'}; echo M2_RC=$?; echo LISTED2=$(grep -c '^hellofs ' /proc/modules); umount /mnt/kh; kmodctl rmmod hellofs; echo RM2_RC=$?; echo H2_END")
        check("helper: a blacklist line stops the load for mount; without it the module is loaded",
              has(o, "LISTED=0", "M2_RC=0", "LISTED2=1", "RM2_RC=0") and not has(o, "M_RC=0"), o.strip()[-250:])
        o = run("i=0; while grep -q '^nvme ' /proc/modules && [ $i -lt 100 ]; do modprobe -r nvme 2>/dev/null || sleep 0.1; i=$((i+1)); done; echo GONE=$(grep -c '^nvme ' /proc/modules); "
                f"echo 'alias fs-khnv nvme' > {conf}; echo 'options nvme spin=5 io_timeout=60' >> {conf}; {mnt % 'khnv'}; echo M_RC=$?; "
                "echo P=$(cat /sys/module/nvme/parameters/spin)-$(cat /sys/module/nvme/parameters/io_timeout); echo H3_END")
        check("helper: alias and options lines count", has(o, "GONE=0", "P=5-60") and not has(o, "M_RC=0"), o.strip()[-250:])
        # An open of a node without a driver, also by a user who may open the node; not by one who may not.
        o = run("modprobe -r virtio_net; mknod /dev/kh7 c 241 7; chmod 666 /dev/kh7; mknod /dev/kh8 c 241 8; chmod 600 /dev/kh8; "
                f"echo 'alias char-major-241-* virtio_net' > {conf}; su leandro -c 'cat /dev/kh8' 2>/dev/null; echo DENIED=$(grep -c '^virtio_net ' /proc/modules); "
                "su leandro -c 'cat /dev/kh7' 2>/dev/null; echo OPENED=$(grep -c '^virtio_net ' /proc/modules); rm /dev/kh7 /dev/kh8; echo H4_END")
        check("helper: char-major alias on open, only for who may open the node", has(o, "DENIED=0", "OPENED=1"), o.strip()[-250:])
        # What the helper runs as. The caller has a file open, a variable, a limit and another directory.
        o = run("echo secret > /root/kh/secret; { echo 'id -u > /root/kh/out'; echo 'env >> /root/kh/out'; echo 'pwd >> /root/kh/out'; "
                "echo 'grep -E \"^(CapEff|Uid)\" /proc/self/status >> /root/kh/out'; echo 'grep \"open files\" /proc/self/limits >> /root/kh/out'; "
                "echo 'for f in /proc/$$/fd/*; do readlink $f; done >> /root/kh/out'; } > /root/kh/x.sh; "
                f"echo 'alias fs-khinst khinst' > {conf}; echo 'install khinst /bin/sh /root/kh/x.sh' >> {conf}; "
                f"su leandro -c '{mnt % 'khinst'}'; echo USER_RAN=$(ls /root/kh | grep -c '^out$'); "
                f"sh -c 'cd /tmp; ulimit -n 77; export KHLEAK=1; exec 9</root/kh/secret; {mnt % 'khinst'}'; "
                "echo RAN=$(ls /root/kh | grep -c '^out$'); echo UID0=$(head -n 1 /root/kh/out); echo HOME_OK=$(grep -c '^HOME=/$' /root/kh/out); echo CWD_OK=$(grep -c '^/$' /root/kh/out); "
                "echo LEAKS=$(grep -c -e KHLEAK -e kh/secret -e ' 77 ' /root/kh/out); cat /root/kh/out; echo H5_END")
        check("helper: an install line runs; not for a user who may not mount", has(o, "USER_RAN=0", "RAN=1"), o.strip()[-250:])
        check("helper: root, a clean environment, cwd /, nothing of the caller", has(o, "UID0=0", "HOME_OK=1", "CWD_OK=1", "LEAKS=0"), o.strip()[-600:])
        o = run("su leandro -c 'echo /tmp/evil > /proc/sys/kernel/modprobe' 2>/dev/null; echo W_RC=$?; echo PATH=$(cat /proc/sys/kernel/modprobe); echo H6_END")
        check("helper: only root sets the path", has(o, "PATH=/usr/sbin/modprobe") and not has(o, "W_RC=0"), o.strip()[-200:])
        # An install line that causes the same request again: depths 0 to 4 run, the next is refused.
        o = run(f"echo 'alias fs-khrec khrec' > {conf}; echo 'install khrec echo x >> /root/kh/rec; {mnt % 'khrec'}' >> {conf}; {mnt % 'khrec'}; "
                "echo RUNS=$(grep -c x /root/kh/rec); echo DEEP=$(dmesg | grep -a -c '[f]s-khrec: not asked for'); echo H7_END", 180)
        check("helper: a request inside a helper's request ends at the fifth", has(o, "RUNS=5", "DEEP=1"), o.strip()[-250:])
        # 50 at once; one more waits 5 s and is refused. Afterwards all places are free again.
        o = run(f"echo 'alias fs-khslow khslow' > {conf}; echo 'install khslow echo x >> /root/kh/slow; sleep 20' >> {conf}; "
                f"for i in $(seq 1 53); do {mnt % 'khslow'} & done; wait; echo SLOW=$(grep -c x /root/kh/slow); "
                f"echo FULL=$(dmesg | grep -a -c '[f]s-khslow: not asked for: too many'); {mnt % 'hellofs'}; echo M_RC=$?; umount /mnt/kh; kmodctl rmmod hellofs; echo H8_END", 240)
        check("helper: at most 50 at once, and usable afterwards", has(o, "SLOW=50", "FULL=3", "M_RC=0"), o.strip()[-250:])
        # A caller that is killed leaves its helper running, and that keeps its place: still 50, not 100.
        # (The guest shell's kill takes one process at a time.)
        o = run(f"echo 'alias fs-khhold khhold' > {conf}; echo 'install khhold echo x >> /root/kh/hold; sleep 25' >> {conf}; p=; "
                f"for i in $(seq 1 50); do {mnt % 'khhold'} & p=\"$p $!\"; done; "
                "i=0; while [ $(grep -c x /root/kh/hold) -lt 50 ] && [ $i -lt 150 ]; do sleep 0.1; i=$((i+1)); done; for q in $p; do kill -9 $q; done; wait; "
                f"a=$(dmesg | grep -a -c '[f]s-khhold: not asked for'); {mnt % 'khhold'}; b=$(dmesg | grep -a -c '[f]s-khhold: not asked for'); "
                f"echo REFUSED=$((b-a)); echo HELD=$(grep -c x /root/kh/hold); sleep 27; {mnt % 'hellofs'}; echo M_RC=$?; umount /mnt/kh; kmodctl rmmod hellofs; echo H10_END", 240)
        check("helper: a killed caller's helper keeps its place until it ends", has(o, "REFUSED=1", "HELD=50", "M_RC=0"), o.strip()[-250:])
        # A program that is there and cannot run: nothing is loaded past the configuration.
        o = run(f"echo 'blacklist hellofs' > {conf}; echo x > /root/kh/noexec; chmod 644 /root/kh/noexec; echo /root/kh/noexec > /proc/sys/kernel/modprobe; "
                f"{mnt % 'hellofs'}; echo M_RC=$?; echo LISTED=$(grep -c '^hellofs ' /proc/modules); echo SAID=$(dmesg | grep -a -c '[k]h/noexec did not run'); "
                f"echo /usr/sbin/modprobe > /proc/sys/kernel/modprobe; rm {conf}; echo H11_END")
        check("helper: a program that cannot run -> no direct loading", has(o, "LISTED=0", "SAID=1") and not has(o, "M_RC=0"), o.strip()[-300:])
        # A script whose interpreter is missing: execve says ENOENT here, too, but the program is there.
        o = run(f"echo 'blacklist hellofs' > {conf}; echo '#!/root/kh/no-such-interpreter' > /root/kh/nointerp; chmod 755 /root/kh/nointerp; "
                f"echo /root/kh/nointerp > /proc/sys/kernel/modprobe; {mnt % 'hellofs'}; echo M_RC=$?; echo LISTED=$(grep -c '^hellofs ' /proc/modules); "
                "echo SAID=$(dmesg | grep -a -c '[k]h/nointerp did not run (error 2'); "
                f"echo /usr/sbin/modprobe > /proc/sys/kernel/modprobe; rm {conf}; echo H12_END")
        check("helper: a program without its interpreter -> no direct loading", has(o, "LISTED=0", "SAID=1") and not has(o, "M_RC=0"), o.strip()[-300:])
        # No such program: the kernel loads directly, as without the option. An empty path: it loads nothing.
        o = run(f"echo 'blacklist hellofs' > {conf}; echo /usr/sbin/kh-no-modprobe > /proc/sys/kernel/modprobe; {mnt % 'hellofs'}; echo M_RC=$?; umount /mnt/kh; kmodctl rmmod hellofs; "
                f"echo SAID=$(dmesg | grep -a -c '[k]h-no-modprobe cannot be executed'); rm {conf}; echo '' > /proc/sys/kernel/modprobe; {mnt % 'hellofs'}; echo E_RC=$?; "
                f"echo LISTED=$(grep -c '^hellofs ' /proc/modules); echo /usr/sbin/modprobe > /proc/sys/kernel/modprobe; {mnt % 'hellofs'}; echo M2_RC=$?; umount /mnt/kh; kmodctl rmmod hellofs; "
                "rm -r /root/kh; echo H9_END")
        check("helper: missing program -> direct loading; empty path -> none", has(o, "M_RC=0", "SAID=1", "LISTED=0", "M2_RC=0") and not has(o, "E_RC=0"), o.strip()[-300:])

    def console_clean(what):
        log = d("log", timeout=60)[1]
        bad = [l for l in log.splitlines() if re.search(r"panic|PANIC|Oops|Data abort|ZOMBIE|STALE REACHED", l)]
        for l in [l for l in log.splitlines() if "[kmod]" in l][-40:]:
            open("/tmp/kmodsuite-diag.txt", "a").write("kmodlog " + l.strip()[:200] + "\n")
            print("    kmod-log: " + l.strip()[:200])
        check(f"no panic / oops / data abort / Zombie in the console log{what}", not bad, "; ".join(bad[:3]))

    try:
        if arch == "aarch64":
            env["LEANDROS_QEMU_MEM"] = "4G"   # the Pi 4 peripheral window lies in RAM
        rc, out = d("start", arch, timeout=300)
        if rc:
            print("FAIL: boot\n" + out[-600:])
            return 1
        rc, out = d("login", "root", "root", "180", timeout=400)
        if rc:
            print("FAIL: login\n" + out[-600:])
            return 1
        # The variant must be the kernel that booted: its build-id (printed by the guest as "[kmod] build-id") has to
        # equal the variant's, and differ from the base tree's all-built-in kernel. Fail loudly, never skip.
        vb = build_id(os.path.join(VAR, "target", f"final-{arch}", "kernel"))
        bb = build_id(os.path.join(REPO, "target", f"final-{arch}", "kernel"))
        o = run("dmesg 2>/dev/null | grep -a 'kmod. build-id'; cat /proc/version", 60)
        m = re.search(r"build-id ([0-9a-f]{40})", o)
        gb = m.group(1) if m else None
        print(f"  kernel build-ids: variant={vb} base={bb} booted={gb}", flush=True)
        ok_bid = bool(vb) and gb == vb and vb != bb
        check("booted kernel is the variant's kernel (not the base tree's)", ok_bid, f"variant={vb} base={bb} booted={gb}")
        if not ok_bid:
            print("FAIL: guest did not boot the variant kernel; the module tests below would be meaningless")
            return 1
        # ---- virtio_net x3
        run("kmodctl load virtio_net >/dev/null 2>&1; sleep 1")
        for i in range(1, 4):
            # Added checks follow the netif that really disappears (a second virtio device may be built in as eth0).
            NL = "for w in $(cat /proc/net/dev); do case $w in *:*) n=${w%%:*}; [ \"$n\" != lo ] && echo $n;; esac; done | sort"
            run(f"{NL} > /tmp/n0.txt; grep -c ':0016 00000000:0000 0A' /proc/net/tcp > /tmp/l22.txt; echo SNAP_END")
            o = run("kmodctl rmmod virtio_net; echo RM_RC=$?; for j in 1 2 3 4 5 6; do grep -q 'eth0:' /proc/net/dev || break; sleep 1; done; "
                    "n=$(grep 'eth0:' /proc/net/dev | wc -l); m=$(grep '^virtio_net ' /proc/modules | wc -l); echo ETH0=$((n)) MOD=$((m)); echo GONE_END")
            check(f"virtio_net rmmod #{i}", "RM_RC=0" in o, o.strip()[-120:])
            check(f"virtio_net #{i} eth0 gone after unload", "ETH0=0" in o, o.strip()[-300:])
            o2 = run(f"{NL} > /tmp/n1.txt; IFN=; for n in $(cat /tmp/n0.txt); do grep -qx $n /tmp/n1.txt || IFN=$n; done; echo IFN=$IFN; echo $IFN > /tmp/ifn.txt; "
                     "echo V6=$(grep -c \"$IFN\" /proc/net/if_inet6)0; echo RT4=$(grep -c \"^$IFN\" /proc/net/route)0; echo RT6=$(grep -c \"$IFN\" /proc/net/ipv6_route)0; "
                     "[ -e /sys/class/net/$IFN ]; echo LS_RC=$?; echo CHK_END")
            check(f"virtio_net #{i} unloaded netif left /proc/net/dev", re.search(r"IFN=\w+", o2) is not None, o2.strip()[-200:])
            check(f"virtio_net #{i} unloaded netif gone from if_inet6 / routes", "V6=0" in o2 and "RT4=0" in o2 and "RT6=0" in o2, o2.strip()[-200:])
            check(f"virtio_net #{i} unloaded netif sysfs node gone", re.search(r"LS_RC=[1-9]", o2) is not None, o2.strip()[-120:])
            o = run("kmodctl load virtio_net; echo LD_RC=$?; for j in $(seq 1 30); do grep -q 'eth0:' /proc/net/dev && break; sleep 1; done; "
                    "for j in $(seq 1 20); do ping -c 1 -W 2 10.0.2.2 >/dev/null 2>&1 && echo PING_OK && break; sleep 1; done; echo NET_END", 150)
            check(f"virtio_net load #{i}", "LD_RC=0" in o, o.strip()[-120:])
            check(f"virtio_net #{i} eth0 back and gateway pingable", "PING_OK" in o)
            o3 = run("IFN=$(cat /tmp/ifn.txt); for j in $(seq 1 10); do grep -q \"$IFN\" /proc/net/if_inet6 && break; sleep 1; done; echo LL=$(grep -c \"$IFN\" /proc/net/if_inet6); "
                     "set -- $(grep \"$IFN:\" /proc/net/dev); x=${1#*:}; [ -n \"$x\" ] || x=$2; echo RXB=$x; "
                     "echo L22=$([ \"$(grep -c ':0016 00000000:0000 0A' /proc/net/tcp)\" -ge \"$(cat /tmp/l22.txt)\" ] && echo 1 || echo 0); echo AFT_END")
            check(f"virtio_net #{i} reloaded netif has link-local back", re.search(r"LL=[1-9]", o3) is not None, o3.strip()[-200:])
            rx = re.search(r"RXB=(\d+)", o3)
            check(f"virtio_net #{i} reloaded netif RX counter restarted low", rx is not None and int(rx.group(1)) < 200000, o3.strip()[-200:])
            check(f"virtio_net #{i} :22 listeners restored after reload", "L22=1" in o3, o3.strip()[-120:])
        # ---- nvme
        o = run("grep '^nvme ' /proc/modules; echo BASE_END")
        open("/tmp/kmodsuite-diag.txt", "a").write("nvme base: " + o.strip()[-200:] + "\n")
        o = run("for j in $(seq 1 20); do kmodctl rmmod nvme >/dev/null 2>&1 && break; sleep 1; done; echo BASE_RM_TRIES=$j; kmodctl load nvme; echo LD_RC=$?; for j in $(seq 1 10); do [ -e /dev/nvme0n1 ] && break; sleep 1; done; "
                "dd if=/dev/nvme0n1 bs=512 skip=1 count=1 2>/dev/null | head -c %d; echo; echo NVME_END" % len(MAGIC))
        check("nvme load", "LD_RC=0" in o, o.strip()[-200:])
        run("grep '^nvme ' /proc/modules; echo AFTERREAD_END")
        check("nvme known block 1 read back", MAGIC.decode() in o)
        o = run("exec 3</dev/nvme0n1; kmodctl rmmod nvme; echo BUSY_RC=$?; cat /proc/modules | grep '^nvme '; exec 3<&-; "
                "dd if=/dev/nvme0n1 bs=512 skip=1 count=1 2>/dev/null | head -c 5; echo; echo BUSY_END")
        check("nvme rmmod refused while an fd is open", re.search(r"BUSY_RC=[1-9]", o) is not None, o.strip()[-160:])
        check("nvme still Live after the refusal", re.search(r"^nvme .*Live", o, re.M) is not None)
        for i in range(1, 4):
            o = run("kmodctl rmmod nvme; echo RM_RC=$?; for j in 1 2 3 4 5 6 7 8; do [ -e /dev/nvme0n1 ] || break; sleep 1; done; ls /dev/nvme0n1 2>&1 | head -n 1; kmodctl load nvme; echo LD_RC=$?; "
                    "for j in $(seq 1 10); do [ -e /dev/nvme0n1 ] && break; sleep 1; done; "
                    "dd if=/dev/nvme0n1 bs=512 skip=1 count=1 2>/dev/null | head -c %d; echo; echo CY_END" % len(MAGIC))
            check(f"nvme cycle #{i} unload", "RM_RC=0" in o, o.strip()[-120:])
            check(f"nvme cycle #{i} node gone then block 1 readable", ("No such" in o or "cannot access" in o) and MAGIC.decode() in o, o.strip()[-300:])
        # watchdog-thread lifetime: load, I/O, rmmod, 50 ms, load, I/O -- x10 (the nvme-wd thread must be gone before the text unmaps)
        # The load before announced a new disk, and udevd opens each new disk to see what is on it: let it finish first (Linux refuses
        # an rmmod under it too). A refusal after that is a failure; the lines say who has the disk open and whether it ever lets go.
        o = run("ok=0; for i in $(seq 1 10); do udevadm settle --timeout=5 >/dev/null 2>&1; "
                "dd if=/dev/nvme0n1 bs=4k count=64 of=/dev/null 2>/dev/null; "
                "E=$(kmodctl rmmod nvme 2>&1) || { echo RMFAIL$i $E; for f in /proc/[0-9]*/fd/*; do case $(readlink $f 2>/dev/null) in /dev/nvme*) p=${f#/proc/}; echo HOLDER $f $(cat /proc/${p%%%%/*}/comm);; esac; done; "
                "r=NEVER; for j in $(seq 1 20); do sleep 0.5; kmodctl rmmod nvme >/dev/null 2>&1 && { r=TRY$j; kmodctl load nvme >/dev/null 2>&1; break; }; done; echo LATER_$r; break; }; usleep 50000 2>/dev/null || sleep 0.05; "
                "kmodctl load nvme >/dev/null 2>&1 || { echo LDFAIL$i; break; }; "
                "for j in $(seq 1 100); do [ -e /dev/nvme0n1 ] && break; sleep 0.1; done; "
                "dd if=/dev/nvme0n1 bs=512 skip=1 count=1 2>/dev/null | head -c %d | grep -q %s && ok=$((ok+1)); done; echo WD_OK=$ok; echo WD_END" % (len(MAGIC), MAGIC.decode()))
        check("nvme watchdog: 10 x (io, rmmod, 50 ms, load, io)", "WD_OK=10" in o, o.strip()[-500:])
        # A mount detached with a file open still uses the disk: its driver stays until the last user is gone.
        o = run("mkdir -p /mnt/kmnv; mount -t f2fs -o ro LABEL=kmodsuite /mnt/kmnv; echo DM_RC=$?; "
                "sh -c 'exec 3</mnt/kmnv; exec sleep 300' & HP=$!; sleep 1; umount -l /mnt/kmnv; echo DU_RC=$?; "
                "grep -c ' /mnt/kmnv ' /proc/mounts; kmodctl rmmod nvme; echo DB_RC=$?; grep '^nvme ' /proc/modules; kill $HP; wait $HP 2>/dev/null; "
                "for j in $(seq 1 20); do sleep 0.5; kmodctl rmmod nvme >/dev/null 2>&1 && { echo DG_OK; break; }; done; kmodctl load nvme; echo DL_RC=$?; "
                "for j in $(seq 1 100); do [ -e /dev/nvme0n1 ] && break; sleep 0.1; done; echo DET_END")
        check("nvme rmmod refused while a detached mount of its disk is in use",
              re.search(r"DM_RC=0", o) is not None and "DU_RC=0" in o and re.search(r"DB_RC=[1-9]", o) is not None
              and re.search(r"^nvme .*Live", o, re.M) is not None, o.strip()[-300:])
        check("nvme rmmod works once that mount is finished", "DG_OK" in o and "DL_RC=0" in o, o.strip()[-200:])
        # ---- thermal core as a module, and a provider that comes and goes under it
        TZ, HM = "/sys/class/thermal", "/sys/class/hwmon"
        fz = f"Z=; for z in {TZ}/thermal_zone*; do [ \"$(cat $z/type 2>/dev/null)\" = thermal-sim ] && Z=$z; done; "
        fh = f"H=; for h in {HM}/hwmon*; do [ \"$(cat $h/name 2>/dev/null)\" = simtemp ] && H=$h; done; "
        o = run("kmodctl load thermal; kmodctl load thermal_sim; echo TL_RC=$?; " + fz + fh +
                "echo TT=$(cat $Z/temp) TC=$(cat $Z/trip_point_0_temp) HI=$(cat $H/temp2_input) HL=$(cat $H/temp1_label); echo TH1_END")
        check("thermal_sim loaded: zone and chip readable", "TL_RC=0" in o and re.search(r"TT=4\d{4} TC=95000 HI=45000 HL=Sim A", o) is not None, o.strip()[-300:])
        o = run(fz + fh + "exec 3<$Z/temp 4<$H/temp1_input; kmodctl rmmod thermal_sim; echo TR_RC=$?; echo OLD=[$(cat <&3 2>/dev/null)$(cat <&4 2>/dev/null)]; "
                + fz + fh + "echo LEFT=[$Z$H]; exec 3<&- 4<&-; echo TH2_END")
        check("thermal_sim unloaded: zone and chip gone, open files answer no value", "TR_RC=0" in o and "OLD=[]" in o and "LEFT=[]" in o, o.strip()[-300:])
        o = run("rm -f /tmp/thstop /tmp/thgot; (while [ ! -f /tmp/thstop ]; do cat " + f"{TZ}/thermal_zone*/temp {HM}/hwmon*/temp1_input {HM}/hwmon*/temp1_label"
                + " 2>/dev/null; done | grep -c 'Sim A' > /tmp/thgot) & n=0; for i in $(seq 1 20); do kmodctl load thermal_sim >/dev/null 2>&1 || echo LOADFAIL$i; "
                "sleep 0.1; kmodctl rmmod thermal_sim >/dev/null 2>&1 && n=$((n+1)); done; touch /tmp/thstop; wait; echo TH_CYCLES=$n READS=$(cat /tmp/thgot); echo TH3_END", 180)
        check("thermal_sim: 20 x (load, rmmod) under a reader", re.search(r"TH_CYCLES=20 READS=[1-9]", o) is not None, o.strip()[-300:])
        o = run("kmodctl rmmod thermal; echo TK_RC=$?; grep '^thermal ' /proc/modules; echo TH4_END")
        check("the thermal core stays loaded", re.search(r"TK_RC=[1-9]", o) is not None and re.search(r"^thermal .*Live", o, re.M) is not None, o.strip()[-200:])
        # ---- hardware-less modules: load-only smoke
        if arch == "x86_64" and not NVIDIA_MOD:
            print("  skipped nvidia smoke: libnvrm.a not found (build ports/openrm or set NVRM_LIB_DIR); not a failure", flush=True)
        for mod in ("iwlwifi", "brcmf", "ena", "r8169") + (("nvidia",) if NVIDIA_MOD else ()):
            for i in (1, 2):
                o = run(f"kmodctl load {mod}; echo LD_RC=$?; n=$(grep '^{mod} ' /proc/modules | wc -l); echo LISTED=$((n)); echo SM_END")
                # Without the device the init probes and answers ENODEV (or, if it stays loaded, must be rmmod-able
                # with refcount 0). Either way nothing may be left half-registered: not listed, loadable again.
                if "LD_RC=0" in o:
                    o2 = run(f"grep '^{mod} ' /proc/modules; kmodctl rmmod {mod}; echo RM_RC=$?; n=$(grep '^{mod} ' /proc/modules | wc -l); echo LISTED=$((n)); echo SM2_END")
                    ref = re.search(rf"^{mod} \d+ (\d+) .*Live", o2, re.M)
                    check(f"{mod} smoke #{i}: loaded, refcount 0, unloaded", "RM_RC=0" in o2 and ref is not None and ref.group(1) == "0"
                          and "LISTED=0" in o2, o2.strip()[-160:])
                else:
                    check(f"{mod} smoke #{i}: no device -> ENODEV and nothing left listed",
                          "No such device" in o and "LISTED=0" in o, o.strip()[-400:])
        # ---- Linux module tools (userland/kmodtools): modprobe / rmmod / insmod / lsmod / modinfo round trips on virtio_net
        # (no device: loads, refcount 0, unloads). Alias resolution uses virtio_net's PCI id 10ec:8168 from modules.alias.
        o = run("kmodctl rmmod virtio_net >/dev/null 2>&1; sleep 1; modprobe -n -v virtio_net; echo DRY_RC=$?; grep -c '^virtio_net ' /proc/modules; echo MT1_END")
        check("modprobe -n -v prints the insmod line and loads nothing", "insmod /" in o and "DRY_RC=0" in o and re.search(r"^0\s*$", o, re.M) is not None, o.strip()[-200:])
        o = run("modprobe virtio_net; echo MP_RC=$?; lsmod | grep '^virtio_net '; modprobe virtio_net; echo MP2_RC=$?; echo MT2_END")
        check("modprobe <name> loads, lsmod lists it, a second modprobe is a no-op", "MP_RC=0" in o and "MP2_RC=0" in o
              and re.search(r"^virtio_net\s+\d+\s+\d+", o, re.M) is not None, o.strip()[-200:])
        o = run("lsmod | head -n 1; head -n 1 /proc/modules | cut -d' ' -f5; echo MT3_END")
        check("lsmod header and /proc/modules state column", "Module" in o and "Size" in o and "Used by" in o and "Live" in o, o.strip()[-200:])
        o = run("insmod $(ls /lib/modules/*/virtio_net.kmod /run/modules/*/virtio_net.kmod 2>/dev/null | head -n 1); echo INS_RC=$?; modinfo -F name virtio_net; modinfo virtio_net | head -n 6; echo MT4_END")
        check("insmod of a loaded module fails: File exists", "INS_RC=1" in o and "File exists" in o, o.strip()[-200:])
        check("modinfo -F name / full dump", re.search(r"^virtio_net\s*$", o, re.M) is not None and "filename:" in o and "alias:" in o, o.strip()[-300:])
        o = run("modprobe -r virtio_net; echo MPR_RC=$?; grep -c '^virtio_net ' /proc/modules; modprobe -r virtio_net; echo MPR2_RC=$?; echo MT5_END")
        check("modprobe -r unloads; again is a no-op", "MPR_RC=0" in o and "MPR2_RC=0" in o and re.search(r"^0\s*$", o, re.M) is not None, o.strip()[-200:])
        o = run("rmmod virtio_net; echo RMN_RC=$?; insmod $(ls /lib/modules/*/virtio_net.kmod /run/modules/*/virtio_net.kmod 2>/dev/null | head -n 1); echo INS2_RC=$?; rmmod -v virtio_net; echo RMV_RC=$?; echo MT6_END")
        check("rmmod of an unloaded module fails; insmod/rmmod -v round trip", "RMN_RC=1" in o and "not currently loaded" in o and "INS2_RC=0" in o and "RMV_RC=0" in o, o.strip()[-250:])
        # A disk that has just appeared is held open for a moment by whoever looks at it (udevd), and the removal is refused (EAGAIN):
        # rr removes when it is idle, and names the holder if it stays open for 10 s.
        rr = ("rr() { i=0; while ! modprobe \"$@\" 2>/tmp/rr; do if ! grep -q 'in use' /tmp/rr || [ $i -ge 100 ]; then cat /tmp/rr; "
              "for f in /proc/[0-9]*/fd/*; do case $(readlink $f) in /dev/nvme*) p=${f#/proc/}; echo HELD $f $(cat /proc/${p%%/*}/comm);; esac; done; return 1; fi; "
              "sleep 0.1; i=$((i+1)); done; }; ")
        o = run(rr + "kmodctl rmmod nvme; modprobe pci:v00008086d00005845sv00001043sd00001234bc01sc08i02; echo AL_RC=$?; grep -c '^nvme ' /proc/modules; rr -r pci:v00008086d00005845sv00000000sd00000000bc01sc08i02; echo ALR_RC=$?; grep -c '^nvme ' /proc/modules; echo MT7_END")
        check("modprobe resolves a PCI class modalias through modules.alias, -r removes it", "AL_RC=0" in o and "ALR_RC=0" in o and len(re.findall(r"^1\s*$", o, re.M)) == 1 and len(re.findall(r"^0\s*$", o, re.M)) == 1, o.strip()[-250:])
        o = run("modprobe r8169; echo ND_RC=$?; modprobe nosuchmod; echo NF_RC=$?; modprobe -q nosuchmod; echo NFQ_RC=$?; echo MT8_END")
        check("modprobe: no device -> ENODEV; unknown module: FATAL not found, -q silent, exit 1", "ND_RC=1" in o and "No such device" in o and "NF_RC=1" in o and "not found in directory" in o and "NFQ_RC=1" in o, o.strip()[-250:])
        # modprobe.d: alias, blacklist (holds for aliases only), install and options lines; -D and -R load nothing.
        o = run("mkdir -p /tmp/mpd; echo 'alias my-net-* virtio-net' > /tmp/mpd/a.conf; echo 'options virtio_net x=1' >> /tmp/mpd/a.conf; echo 'install fakemod echo INST-$MODPROBE_MODULE-$CMDLINE_OPTS' >> /tmp/mpd/a.conf; "
                "modprobe -r virtio_net; modprobe -C /tmp/mpd -R my_net-0; modprobe -C /tmp/mpd -D my-net-0; grep -c '^virtio_net ' /proc/modules; modprobe -C /tmp/mpd fakemod p=1; echo MI_RC=$?; "
                "modprobe -C /tmp/mpd my-net-0; echo MA_RC=$?; grep -c '^virtio_net ' /proc/modules; echo MT10_END")
        check("modprobe.d alias, options and install lines; -R and -D load nothing", re.search(r"^virtio_net\s*\ninsmod /\S+virtio_net.kmod x=1\s*\n0\s*\nINST-fakemod-p=1\s*\nMI_RC=0\s*\nMA_RC=0\s*\n1\s*$", o.replace("\r", ""), re.M) is not None, o.strip()[-300:])
        o = run("modprobe -r virtio_net; echo 'blacklist virtio_net' > /tmp/mpd/b.conf; modprobe -C /tmp/mpd my-net-0; echo BA_RC=$?; grep -c '^virtio_net ' /proc/modules; modprobe -C /tmp/mpd virtio_net; echo BN_RC=$?; "
                "modprobe -C /tmp/mpd --first-time virtio_net; echo FT_RC=$?; grep -c '^virtio_net ' /proc/modules; echo MT11_END")
        check("modprobe.d blacklist stops the alias, not the name; --first-time of a loaded module fails", re.search(r"^BA_RC=0\s*\n0\s*\nBN_RC=0\s*\n", o.replace("\r", ""), re.M) is not None and "Module already in kernel" in o and re.search(r"FT_RC=1\s*\n1\s*$", o.replace("\r", ""), re.M) is not None, o.strip()[-300:])
        # -r also removes a soft dependency nobody needs any more.
        o = run(rr + "modprobe -r virtio_net; rr -r nvme; rm /tmp/mpd/b.conf; echo 'softdep nvme pre: virtio_net' > /tmp/mpd/s.conf; modprobe -C /tmp/mpd nvme; grep -c '^virtio_net ' /proc/modules; "
                "rr -C /tmp/mpd -r nvme; echo SR_RC=$?; grep -c '^virtio_net ' /proc/modules; rm -r /tmp/mpd; echo MT12_END")
        check("modprobe -r removes the unused soft dependency", re.search(r"^1\s*\nSR_RC=0\s*\n0\s*$", o.replace("\r", ""), re.M) is not None, o.strip()[-300:])
        # Parameters reach the module (nvme with disable=1 takes no device) and sysfs shows them, from options lines and arguments.
        # A disk that has just appeared is held open for a moment by whoever looks at it, and the removal is refused (EAGAIN):
        # nr waits until the module is gone.
        o = run("nr() { i=0; while grep -q '^nvme ' /proc/modules && [ $i -lt 100 ]; do modprobe -r nvme 2>/dev/null || sleep 0.1; i=$((i+1)); done; }; "
                "nr; modprobe -r virtio_net; mkdir -p /tmp/mpp; echo 'options nvme spin=5 io_timeout=60' > /tmp/mpp/a.conf; modprobe nvme disable=y; echo PD_RC=$?; "
                "modprobe nvme; echo PN_RC=$?; nr; modprobe -C /tmp/mpp nvme io_timeout=0x46; echo PO_RC=$?; cd /sys/module/nvme/parameters; echo P=$(cat spin)-$(cat io_timeout); cd /; "
                "nr; rm -r /tmp/mpp; insmod $(ls /lib/modules/*/nvme.kmod /run/modules/*/nvme.kmod 2>/dev/null | head -n 1) spin=8; echo P3=$(cat /sys/module/nvme/parameters/spin); "
                "nr; modprobe virtio_net 'bad=a b'; echo PB_RC=$?; modprobe nvme; echo PG=$(ls /sys/module/nvme/parameters 2>/dev/null | grep -c spin); nr; echo MT13_END")
        check("module parameters reach the module and /sys/module, for this load only", all(x in o for x in ("PD_RC=1", "No such device", "PN_RC=0", "PO_RC=0", "P=5-70", "P3=8", "PB_RC=1", "PG=0")), o.strip()[-400:])
        # As Linux: a name the module does not have is logged and ignored, a bad value of one it has fails the load (EINVAL).
        o = run("modprobe -r virtio_net; modprobe virtio_net nosuch=8; echo PU_RC=$?; echo PUS=$(ls /sys/module/virtio_net/parameters 2>/dev/null | grep -c nosuch); echo PUL=$(dmesg | grep -a -c \"kmod] virtio_net: unknown parameter 'nosuch' ignored\"); "
                "modprobe nvme spin=abc; echo PV_RC=$?; echo PVL=$(grep -c '^nvme ' /proc/modules); echo MT14_END")
        check("unknown parameter: logged and ignored; bad value: EINVAL, not loaded",
              all(x in o for x in ("PU_RC=0", "PUS=0", "PV_RC=1", "Invalid argument", "PVL=0")) and re.search(r"PUL=[1-9]", o) is not None, o.strip()[-400:])
        o = run("modprobe nvme; sleep 2; exec 3</dev/nvme0n1; modprobe -r nvme; echo BUSY_RC=$?; kmodctl rmmod nvme; rmmod nvme; exec 3<&-; echo MT9_END")
        check("removal of a module in use fails with EAGAIN: is in use", "BUSY_RC=1" in o and "(errno 11)" in o and o.count("is in use") == 2, o.strip()[-250:])
        if arch == "aarch64":
            pi_mods("4G")
        console_clean("")
        d("stop", timeout=60)
        if cmdline("kmod.helper=1"):
            rc, out = d("start", arch, timeout=300)
            if rc == 0:
                rc, out = d("login", "root", "root", "180", timeout=400)
            check("kmod.helper=1: boot and login", rc == 0, out[-300:] if rc else "")
            if rc == 0:
                helper_boot()
                console_clean(" (kmod.helper=1)")
        cmdline("")
        if arch == "aarch64":
            d("stop", timeout=60)
            env["LEANDROS_QEMU_MEM"] = "1G"   # RAM ends at 0x80000000: nothing behind the Pi 4 window
            rc, out = d("start", arch, timeout=300)
            if rc == 0:
                rc, out = d("login", "root", "root", "180", timeout=400)
            check("1G: boot and login", rc == 0, out[-300:] if rc else "")
            if rc == 0:
                pi_mods("1G")
                console_clean(" (1G)")
    finally:
        try:
            d("stop", timeout=60)
        except subprocess.TimeoutExpired:
            pass
        shutil.rmtree(VAR, ignore_errors=True)
    print(("FAIL kmodsuite_" + arch + ": " + ", ".join(fails)) if fails else f"PASS kmodsuite_{arch}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
