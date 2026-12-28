"""Every mount must report its own st_dev (lane/stdev, 2026-10-26, openbugs #90).

Boots with two extra virtio-blk disks cloned from ONE f2fs image, mounts
both, and checks:
  * the two mount roots (same inode number) report different st_dev, and
    each matches the backing device's major:minor (as Linux reports it);
  * /proc/self/mountinfo prints that same major:minor for each mount;
  * `cp -a /mnt/sda/f /mnt/sdb/f` works (both files get the same inode
    number; with a shared st_dev coreutils refused "are the same file");
  * the tmpfs roots /tmp and /dev/shm differ from each other and from /.
A second mount of an already mounted device shares the instance (ro/rw mismatch is EBUSY); fsck is clean after all are gone.
Until 2026-10-26 the VFS hardcoded st_dev = 1 for every filesystem.

Usage: LEANDROS_RUN_ID=<lane> python3 stdevtest.py [aarch64|x86_64]
"""
import imgclone
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
DRV = [sys.executable, os.path.join(HERE, "driver.py")]
MKFS = os.path.join(REPO, "scripts", "mkfs-f2fs-home.py")
BASE_DISKS = 3  # vda, vdb, vdc in the default config


def drv(*args, timeout=200, env=None):
    p = subprocess.run(DRV + list(args), capture_output=True, text=True, errors="replace",
                       timeout=timeout, env=env, cwd=REPO)
    return p.returncode, p.stdout + p.stderr


def main():
    arch = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
    rid = os.environ.get("LEANDROS_RUN_ID", "x")
    tmp = os.path.join(REPO, f"stdev-{rid}")
    os.makedirs(tmp, exist_ok=True)
    base = os.path.join(tmp, "base.img")
    subprocess.run([sys.executable, MKFS, "create", base, "--size", "64M"],
                   check=True, capture_output=True, cwd=REPO)
    extra = []
    for i in range(2):
        img = os.path.join(tmp, f"d{i}.img")
        if subprocess.run([*imgclone.CPC, base, img], capture_output=True).returncode != 0:
            shutil.copyfile(base, img)
        # x86's base disks are transitional (legacy 0x1001) devices and the
        # kernel probes modern (0x1042) virtio-blk BEFORE legacy ones, so
        # extras with disable-legacy=on would become vda/vdb and the kernel
        # would mount a 64M test image as root. Match the base disks there.
        legacy = "" if arch == "x86_64" else ",disable-legacy=on"
        extra.append(f"-drive if=none,id=sd{i},format=raw,file={img} "
                     f"-device virtio-blk-pci,drive=sd{i}{legacy}")
    env = dict(os.environ)
    env["LEANDROS_QEMU_EXTRA"] = " ".join(extra)
    da, db = "vd" + chr(ord("a") + BASE_DISKS), "vd" + chr(ord("a") + BASE_DISKS + 1)
    fails = []

    def check(name, cond, detail=""):
        print(f"{'ok  ' if cond else 'FAIL'} {name} {detail}".rstrip())
        if not cond: fails.append(name)

    try:
        rc, out = drv("start", arch, timeout=300, env=env)
        if rc != 0:
            print("FAIL: boot\n" + out[-800:]); return 1
        rc, out = drv("login", "root", "root", "180", timeout=400, env=env)
        if rc != 0:
            print("FAIL: login\n" + out[-800:]); return 1
        script = (f"mkdir -p /mnt/sda /mnt/sdb && mount -t f2fs /dev/{da} /mnt/sda && "
                  f"mount -t f2fs /dev/{db} /mnt/sdb && echo MNT_OK; "
                  f"echo R $(stat -c '%d %i' /mnt/sda) $(stat -c '%d %i' /mnt/sdb); "
                  f"echo N $(stat -c '%t %T' /dev/{da}) $(stat -c '%t %T' /dev/{db}); "
                  "echo one > /mnt/sda/f; echo two > /mnt/sdb/f; "
                  "echo F $(stat -c '%d %i' /mnt/sda/f) $(stat -c '%d %i' /mnt/sdb/f); "
                  "cp -a /mnt/sda/f /mnt/sdb/f && echo CP_OK; echo C $(cat /mnt/sdb/f); "
                  "exec 3</mnt/sda/f; echo D $(stat -L -c '%d' /proc/self/fd/3); exec 3<&-; "
                  "echo T $(stat -c '%d' / /tmp /dev/shm); "
                  "[ /mnt/sda/f -ef /mnt/sda/./f ] && echo SAME_OK; [ /mnt/sda/f -ef /mnt/sdb/f ] && echo XSAME; "
                  "mkdir /mnt/sda/d && echo x > /mnt/sda/d/a && ln /mnt/sda/d/a /mnt/sda/d/b && "
                  "cp -a /mnt/sda/d /mnt/sdb/d && cp -a /mnt/sda/d /mnt/sda/d2 && echo HL_CP_OK; "
                  "echo H $(stat -c '%h' /mnt/sda/d/a /mnt/sdb/d/a /mnt/sda/d2/a) "
                  "$([ /mnt/sdb/d/a -ef /mnt/sdb/d/b ] && echo in_same || echo in_diff) "
                  "$([ /mnt/sda/d2/a -ef /mnt/sda/d2/b ] && echo in_same || echo in_diff) "
                  "$([ /mnt/sda/d/a -ef /mnt/sdb/d/a ] && echo x_same || echo x_diff); "
                  "cat /proc/self/mountinfo; "
                  "umount /mnt/sda; umount /mnt/sdb; echo DONE")
        rc, out = drv("run", script, "120", timeout=200)
        g = lambda tag: (re.search(rf"^{tag} (.*)$", out, re.M) or [None, ""])[1].split()
        r, n, f, t = g("R"), g("N"), g("F"), g("T")
        check("mount_both", "MNT_OK" in out)
        check("roots_same_ino", len(r) == 4 and r[1] == r[3], str(r))
        check("roots_distinct_dev", len(r) == 4 and r[0] != r[2], str(r))
        if len(n) == 4 and len(r) == 4:
            mk = lambda a, b: ((int(a, 16) & 0xfff) << 8) | (int(b, 16) & 0xff) | ((int(b, 16) & ~0xff) << 12)
            check("dev_is_block_devt", int(r[0]) == mk(n[0], n[1]) and int(r[2]) == mk(n[2], n[3]),
                  f"st_dev {r[0]},{r[2]} vs rdev {n}")
        check("files_distinct_dev", len(f) == 4 and f[0] != f[2], str(f))
        check("cp_a_between_mounts", "CP_OK" in out and g("C") == ["one"], str(g("C")))
        check("fstat_dev_matches", len(r) == 4 and g("D") == [r[0]], f"{g('D')} vs {r[:1]}")
        check("tmpfs_distinct_dev", len(t) == 3 and len(set(t)) == 3, str(t))
        check("same_file_same_dev_ino", "SAME_OK" in out and "XSAME" not in out)
        h = g("H")
        # cp -a keeps hardlinks among the copied files of one volume; a copy on another volume
        # is a new file there (no link to the source, although its inode number may repeat).
        check("cp_a_hardlinks_per_volume", "HL_CP_OK" in out and len(h) == 6
              and h[3:] == ["in_same", "in_same", "x_diff"], str(h))
        mi = re.findall(r"^\d+ \d+ (\d+):(\d+) / (/mnt/sd[ab]) ", out, re.M)
        want = {}
        if len(r) == 4:
            for d, mp in ((int(r[0]), "/mnt/sda"), (int(r[2]), "/mnt/sdb")):
                want[mp] = (str((d >> 8) & 0xfff), str((d & 0xff) | ((d >> 12) & ~0xff)))
        got = {mp: (a, b) for a, b, mp in mi}
        check("mountinfo_agrees", len(got) == 2 and got == want, f"{got} vs {want}")
        # nosuid, nodev and noexec of the first mount of a volume, one at a time: listed (alone), enforced, cleared by a
        # remount, and not inherited by a mount inside. `$(...)` sets `$?`: keep a status before the echo. The script and the null device are made on a mount without options.
        opts = ("o() { echo $(grep \" $1 \" /proc/mounts | cut -d' ' -f4); }; "
                "t() { /mnt/sda/x 2>/dev/null; e=$?; cat /mnt/sda/n 2>/dev/null; n=$?; echo $1 $(o /mnt/sda) exec=$e dev=$n; }; ")
        rc, outf = drv("run", opts + f"mount -t f2fs /dev/{da} /mnt/sda; printf '#!/bin/sh\\nexit 0\\n' > /mnt/sda/x; chmod 755 /mnt/sda/x; "
                       "mknod /mnt/sda/n c 1 3; mkdir -p /mnt/sda/in; t F0; umount /mnt/sda; "
                       + "".join(f"mount -t f2fs -o {o} /dev/{da} /mnt/sda; t F_{o}; mount -o remount,rw,{o} /mnt/sda; t K_{o}; "
                                 f"umount /mnt/sda; " for o in ("nosuid", "nodev", "noexec"))
                       + f"mount -t f2fs -o nosuid,nodev,noexec /dev/{da} /mnt/sda; t F_all; echo MI $(grep ' /mnt/sda ' /proc/self/mountinfo | cut -d' ' -f6); "
                       f"mount -t f2fs /dev/{db} /mnt/sda/in; cp /mnt/sda/x /mnt/sda/in/x; /mnt/sda/in/x; echo INNER $?; umount /mnt/sda/in; "
                       f"umount /mnt/sda; mount -t f2fs /dev/{da} /mnt/sda; t F_after; mount -o remount,noexec /mnt/sda; t R_on; "
                       "mount -o remount,exec /mnt/sda; t R_off; rm -rf /mnt/sda/x /mnt/sda/n /mnt/sda/in; umount /mnt/sda; echo DONEF", "120", timeout=200)
        gf = lambda tag: (re.search(rf"^{tag} (.*)$", outf, re.M) or [None, ""])[1].strip()
        def flags(tag, want, ex, dev):
            m = re.match(r"(\S+) exec=(\d+) dev=(\d+)$", gf(tag))
            got = {x for x in m[1].split(",") if x in ("nosuid", "nodev", "noexec")} if m else None
            check(f"mount_flags_{tag}", bool(m) and got == want and (int(m[2]) == 126) == (not ex) and (int(m[3]) == 0) == dev, gf(tag))
        flags("F0", set(), True, True)
        for tag in ("F", "K"):
            flags(f"{tag}_nosuid", {"nosuid"}, True, True)
            flags(f"{tag}_nodev", {"nodev"}, True, False)
            flags(f"{tag}_noexec", {"noexec"}, False, True)
        flags("F_all", {"nosuid", "nodev", "noexec"}, False, False)
        check("mount_flags_mountinfo", all(x in gf("MI").split(",") for x in ("nosuid", "nodev", "noexec")), gf("MI"))
        check("mount_flags_not_inherited", gf("INNER") == "0", gf("INNER"))
        flags("F_after", set(), True, True)
        flags("R_on", {"noexec"}, False, True)
        flags("R_off", set(), True, True)
        check("mount_flags_done", "DONEF" in outf, outf.strip()[-200:] if "DONEF" not in outf else "")
        # Double mount (lanes f2fsdblmnt, f2fsdblmnt2), Linux semantics: a second mount of a mounted device with the same
        # read-only state shows the SAME instance; the opposite state is EBUSY; the instance lives until the last umount.
        rc, out2 = drv("run", f"mkdir -p /mnt/sda /mnt/dup /mnt/ro && mount -t f2fs /dev/{da} /mnt/sda && echo first > /mnt/sda/dm && sync; "
                       f"mount -t f2fs /dev/{da} /mnt/dup 2>&1; echo SECOND_RC=$?; "
                       "echo SHOW_A $(cat /mnt/sda/dm); echo SHOW_B $(cat /mnt/dup/dm); "
                       "echo viaB >> /mnt/dup/dm; echo W_A $(cat /mnt/sda/dm); echo viaA > /mnt/sda/w; echo W_B $(cat /mnt/dup/w); "
                       "echo DEVS $(stat -c %d /mnt/sda /mnt/dup | sort -u | wc -l); "
                       f"mount -t f2fs -o ro /dev/{da} /mnt/ro 2>&1; echo RO_RC=$?; "
                       "mount -o remount,ro /mnt/dup; echo RMRO_RC=$?; echo z > /mnt/sda/ro_probe 2>/dev/null; echo RMRO_WRITE=$?; "
                       "mount -o remount,rw /mnt/dup; echo RMRW_RC=$?; echo z > /mnt/sda/rw_probe; echo RMRW_WRITE=$?; rm -f /mnt/sda/rw_probe; "
                       "mkdir /mnt/sda/nest; mount -t tmpfs tmpfs /mnt/sda/nest; umount /mnt/sda; echo NEST_RC=$?; umount /mnt/sda/nest; rmdir /mnt/sda/nest; "
                       "umount /mnt/sda; echo U1_RC=$?; echo AFTER_U1 $(cat /mnt/dup/dm); echo viaB2 > /mnt/dup/w2; echo LEAK $(ls /mnt/sda | wc -l); "
                       f"mount -t f2fs /dev/{da} /mnt/sda 2>&1; echo REMOUNT_RC=$?; echo BACK $(cat /mnt/sda/w2); "
                       "umount /mnt/dup; echo U2_RC=$?; echo AFTER_U2 $(cat /mnt/sda/w2) $(cat /mnt/sda/w); "
                       f"umount /mnt/sda; echo U3_RC=$?; echo GONE $(grep -c /dev/{da} /proc/mounts); echo DONE2", "120", timeout=200)
        g2 = lambda tag: (re.search(rf"^{tag}[= ](.*)$", out2, re.M) or [None, ""])[1].strip()
        check("double_mount_second_ok", g2("SECOND_RC") == "0", out2.strip()[-300:])
        check("double_mount_same_data", g2("SHOW_A") == "first" and g2("SHOW_B") == "first", f"{g2('SHOW_A')!r} {g2('SHOW_B')!r}")
        check("double_mount_write_visible", g2("W_A") == "first viaB" and g2("W_B") == "viaA", f"{g2('W_A')!r} {g2('W_B')!r}")
        check("double_mount_same_dev", g2("DEVS") == "1", g2("DEVS"))
        check("double_mount_ro_of_rw_ebusy", re.search(r"^RO_RC=[1-9]", out2, re.M) is not None, g2("RO_RC"))
        check("double_mount_remount_via_other", g2("RMRO_RC") == "0" and g2("RMRO_WRITE") != "0" and g2("RMRW_RC") == "0" and g2("RMRW_WRITE") == "0",
              f"{g2('RMRO_RC')} {g2('RMRO_WRITE')} {g2('RMRW_RC')} {g2('RMRW_WRITE')}")
        check("double_mount_nested_mount_ebusy", g2("NEST_RC") not in ("", "0"), g2("NEST_RC"))
        check("double_mount_umount_primary_keeps_other", g2("U1_RC") == "0" and g2("AFTER_U1") == "first viaB" and g2("LEAK") == "0",
              f"{g2('U1_RC')} {g2('AFTER_U1')!r} leak={g2('LEAK')}")
        check("double_mount_remount_after_promote", g2("REMOUNT_RC") == "0" and g2("BACK") == "viaB2", f"{g2('REMOUNT_RC')} {g2('BACK')!r}")
        check("double_mount_umount_other_keeps_first", g2("U2_RC") == "0" and g2("AFTER_U2") == "viaB2 viaA", f"{g2('U2_RC')} {g2('AFTER_U2')!r}")
        check("double_mount_last_umount_gone", g2("U3_RC") == "0" and g2("GONE") == "0" and "DONE2" in out2, f"{g2('U3_RC')} {g2('GONE')}")
        # Promotion keeps every open fd of the instance naming the volume: a directory fd opened through the second
        # mount still names it (readlink: the path `*at` calls and fchdir resolve from) after the first mount is
        # unmounted, not the directory under the old mount point. A task's cwd inside the second mount makes ITS
        # plain umount EBUSY, as for the first one.
        rc, out3 = drv("run", f"mount -t f2fs /dev/{da} /mnt/sda && mkdir -p /mnt/sda/fdd && mount -t f2fs /dev/{da} /mnt/dup; "
                       "exec 7< /mnt/dup/fdd; umount /mnt/sda; echo FDU_RC=$?; echo FDLINK $(readlink /proc/self/fd/7); "
                       "echo STRAY $(ls /mnt/sda | wc -l); exec 7<&-; "
                       "umount /mnt/dup; echo FDU2_RC=$?; "
                       f"mount -t f2fs /dev/{da} /mnt/sda && mount -t f2fs /dev/{da} /mnt/dup; "
                       "(cd /mnt/dup/fdd && sleep 4) & sleep 1; umount /mnt/dup; echo CWDB_RC=$?; wait; "
                       "umount /mnt/dup 2>/dev/null; rm -rf /mnt/sda/fdd; umount /mnt/sda; echo FDU3_RC=$?; echo DONE3", "120", timeout=200)
        g3 = lambda tag: (re.search(rf"^{tag}[= ](.*)$", out3, re.M) or [None, ""])[1].strip()
        check("double_mount_fd_survives_promotion", g3("FDU_RC") == "0" and g3("FDLINK") == "/mnt/dup/fdd" and g3("STRAY") == "0",
              f"{g3('FDU_RC')} {g3('FDLINK')!r} stray={g3('STRAY')}")
        check("double_mount_alias_cwd_ebusy", g3("CWDB_RC") not in ("", "0") and g3("FDU2_RC") == "0" and g3("FDU3_RC") == "0" and "DONE3" in out3,
              f"{g3('CWDB_RC')} {g3('FDU2_RC')} {g3('FDU3_RC')} {out3.strip()[-200:] if 'DONE3' not in out3 else ''}")
        # What is mounted on or below one mount point of a volume does not show at the other, and does not hide the volume there.
        rc, out4 = drv("run", f"mount -t f2fs /dev/{db} /mnt/sda && echo B > /mnt/sda/who; mkdir -p /mnt/sda/in; umount /mnt/sda; "
                       f"mount -t f2fs /dev/{da} /mnt/sda && echo A > /mnt/sda/who; mkdir -p /mnt/sda/in; mount -t f2fs /dev/{da} /mnt/dup; "
                       f"mount -t f2fs /dev/{db} /mnt/sda; echo FIRST=$? $(cat /mnt/sda/who) $(cat /mnt/dup/who); "
                       "echo viaDup > /mnt/dup/new; echo HID=$(ls /mnt/sda | grep -c new) $(cat /mnt/dup/new); "
                       "umount /mnt/sda; echo BACK=$? $(cat /mnt/sda/who) $(cat /mnt/sda/new); "
                       f"mount -t f2fs /dev/{db} /mnt/dup; echo SECOND=$? $(cat /mnt/sda/who) $(cat /mnt/dup/who) $(grep -c ' /mnt/dup ' /proc/mounts); "
                       "umount /mnt/dup; echo BACK2=$? $(cat /mnt/dup/who); "
                       f"mount -t f2fs /dev/{db} /mnt/dup/in; echo BELOW=$? $(cat /mnt/dup/in/who) $(ls /mnt/sda/in | wc -l) $(grep -c ' /mnt/dup/in ' /proc/mounts); "
                       "umount /mnt/dup 2>/dev/null; echo BUSY=$?; umount /mnt/dup/in; echo BELOW2=$? $(ls /mnt/dup/in | wc -l); "
                       "mount -t tmpfs tmpfs /mnt/dup 2>/dev/null; e=$?; echo TMP=$e $(cat /mnt/dup/who); [ $e = 0 ] && umount /mnt/dup; "
                       "mount -t tmpfs tmpfs /mnt/sda; echo TMPA=$? $(ls /mnt/sda | wc -l) $(cat /mnt/dup/who); umount /mnt/sda; "
                       "ln -s ../sda/who /mnt/dup/up; echo UP=$(cat /mnt/dup/up); "
                       "cd /mnt/dup/in; echo CWD=$(pwd) $(cat ../who); cd /; "
                       f"mount -t f2fs /dev/{da} /mnt/sda 2>/dev/null; echo SAME=$?; "
                       "echo TREE=$(grep -c '^mode on' /proc/leandros_mnttree); ls -a / | grep -c leandros-sb; ls /.leandros-sb/vol 2>/dev/null; echo HIDDEN=$?; "
                       "rm -f /mnt/sda/new /mnt/sda/up /mnt/sda/who; rmdir /mnt/sda/in; umount /mnt/sda; umount /mnt/dup; "
                       f"echo LAST=$? $(grep -c -e /dev/{da} -e /dev/{db} /proc/mounts); echo DONE4", "120", timeout=200)
        g4 = lambda tag: (re.search(rf"^{tag}=(.*)$", out4, re.M) or [None, ""])[1].strip()
        for tag, want, name in (("FIRST", "0 B A", "covered_first_mount"), ("HID", "0 viaDup", "covered_first_mount_write"), ("BACK", "0 A viaDup", "uncovered_first_mount"),
                                ("SECOND", "0 A B 2", "covered_second_mount"), ("BACK2", "0 A", "uncovered_second_mount"), ("BELOW", "0 B 0 1", "mount_below_second"),
                                ("BELOW2", "0 0", "umount_below_second"), ("TMPA", "0 0 A", "tmpfs_over_first_mount"), ("UP", "A", "link_out_of_second_mount"),
                                ("CWD", "/mnt/dup/in A", "cwd_in_second_mount"), ("LAST", "0 0", "both_umounted")):
            check(f"double_mount_{name}", g4(tag) == want, g4(tag))
        check("double_mount_busy_with_mount_below", g4("BUSY") not in ("", "0"), g4("BUSY"))
        # In a mount tree the tmpfs covers the volume: Linux do_add_mount() refuses only the same file system on the same place.
        if g4("TREE") == "1": check("double_mount_tmpfs_over_second", g4("TMP") == "0", g4("TMP"))
        else: check("double_mount_tmpfs_over_second_ebusy", re.match(r"[1-9]\d* A$", g4("TMP")) is not None, g4("TMP"))
        check("double_mount_same_place_ebusy", g4("SAME") not in ("", "0"), g4("SAME"))
        check("double_mount_door_hidden", g4("HIDDEN") not in ("", "0") and "DONE4" in out4, out4.strip()[-200:])
        # A task in a mount that stands on a further mount point, descriptors of a further mount, and the flags of the mount that stays.
        rc, out6 = drv("run", f"mount -t f2fs /dev/{da} /mnt/sda; mkdir -p /mnt/sda/d /mnt/sda/m; echo A > /mnt/sda/who; "
                       f"mount -t f2fs -o nosuid,nodev,noexec /dev/{da} /mnt/dup; mount -t f2fs /dev/{db} /mnt/dup; mkdir -p /mnt/dup/bd; "
                       "(cd /mnt/dup/bd && sleep 4) & sleep 1; umount /mnt/dup 2>/dev/null; echo CWDON=$?; wait; rmdir /mnt/dup/bd; umount /mnt/dup; echo CWDOFF=$?; "
                       "exec 7< /mnt/dup/d; echo DOTS=$(cat /proc/self/fd/7/../who) $(ls -d /proc/self/fd/7/../../dup/d); "
                       "ls /proc/self/fd/7/../../../.leandros-sb/vol >/dev/null 2>&1; echo HIDFD=$?; "
                       "exec 8< /mnt/dup/m; mount -t tmpfs tmpfs /proc/self/fd/8; echo FDMNT=$? $(grep -c ' /mnt/dup/m ' /proc/mounts); umount /mnt/dup/m; exec 8<&-; "
                       f"mount -t f2fs /dev/{db} /mnt/sda; umount /mnt/dup 2>/dev/null; echo HELD=$?; exec 7<&-; umount /mnt/dup; echo FREE=$?; umount /mnt/sda; "
                       f"mount -t f2fs -o nosuid,nodev,noexec /dev/{da} /mnt/dup; echo x > /mnt/sda/x; "
                       "echo XDEV=$(ln /mnt/sda/x /mnt/dup/y 2>&1 | grep -ciE 'cross-device|os error 18') $(ls /mnt/dup | grep -c y); "
                       "umount /mnt/sda; echo STAY=$? $(grep ' /mnt/dup ' /proc/mounts | grep nosuid | grep nodev | grep -c noexec); "
                       "rm -rf /mnt/dup/d /mnt/dup/m /mnt/dup/who /mnt/dup/x /mnt/dup/y; umount /mnt/dup; echo LAST6=$?; echo DONE6", "120", timeout=200)
        g6 = lambda tag: (re.search(rf"^{tag}=(.*)$", out6, re.M) or [None, ""])[1].strip()
        for tag, name in (("CWDON", "covering_mount_cwd_ebusy"), ("HIDFD", "fd_dotdot_door_hidden"), ("HELD", "second_mount_held_while_first_covered")):
            check(f"double_mount_{name}", g6(tag) not in ("", "0"), g6(tag))
        for tag, want, name in (("CWDOFF", "0", "covering_mount_umount"), ("DOTS", "A /proc/self/fd/7/../../dup/d", "fd_dotdot"), ("FDMNT", "0 1", "mount_on_fd"),
                                ("FREE", "0", "second_mount_let_go"), ("STAY", "0 1", "keeps_flags_when_first_goes"), ("LAST6", "0", "last_umount_6")):
            check(f"double_mount_{name}", g6(tag) == want, g6(tag))
        check("double_mount_link_exdev", g6("XDEV") == "1 0" and "DONE6" in out6, out6.strip()[-200:])
        # The second mount of a volume has its own flags, from mount(2) and from a remount; the first one keeps its own.
        # mount(8) adds a remount's options to the present ones.
        rc, out5 = drv("run", "o() { echo $(grep \" $1 \" /proc/mounts | cut -d' ' -f4); }; "
                       "t() { /mnt/$2/x 2>/dev/null; e=$?; cat /mnt/$2/n 2>/dev/null; n=$?; echo $1_$2=$(o /mnt/$2) exec=$e dev=$n; }; "
                       f"mount -t f2fs /dev/{da} /mnt/sda; printf '#!/bin/sh\\nexit 0\\n' > /mnt/sda/x; chmod 755 /mnt/sda/x; mknod /mnt/sda/n c 1 3; "
                       f"mount -t f2fs -o nosuid,nodev,noexec /dev/{da} /mnt/dup; t N sda; t N dup; "
                       "mount -o remount,rw,suid,dev,exec /mnt/dup; t C sda; t C dup; mount -o remount,noexec /mnt/dup; t X sda; t X dup; "
                       "mount -o remount,bind,nosuid,exec /mnt/dup; t S sda; t S dup; mount -o remount,bind,suid /mnt/dup; t E sda; t E dup; "
                       "umount /mnt/dup; rm -f /mnt/sda/x /mnt/sda/n; umount /mnt/sda; echo DONE5", "120", timeout=200)
        g5 = lambda tag: (re.search(rf"^{tag}=(.*)$", out5, re.M) or [None, ""])[1].strip()
        def flags2(tag, want, ex, dev):
            m = re.match(r"(\S+) exec=(\d+) dev=(\d+)$", g5(tag))
            got = {x for x in m[1].split(",") if x in ("nosuid", "nodev", "noexec")} if m else None
            check(f"second_mount_flags_{tag}", bool(m) and got == want and (int(m[2]) == 126) == (not ex) and (int(m[3]) == 0) == dev, g5(tag))
        flags2("N_sda", set(), True, True)
        flags2("N_dup", {"nosuid", "nodev", "noexec"}, False, False)
        for tag in ("C_sda", "C_dup", "X_sda"): flags2(tag, set(), True, True)
        flags2("X_dup", {"noexec"}, False, True)
        # With `bind` as well: the flags of that one mount, nosuid too.
        for tag in ("S_sda", "E_sda", "E_dup"): flags2(tag, set(), True, True)
        flags2("S_dup", {"nosuid"}, True, True)
        # The first mount is nosuid, the second is not: a set-user-ID program gets the owner's id at the second one only.
        rc, outs = drv("run", f"mount -t f2fs -o nosuid /dev/{da} /mnt/sda && mount -t f2fs /dev/{da} /mnt/dup; cp /bin/mountopt /mnt/sda/s; "
                       "chown 0:0 /mnt/sda/s; chmod 4755 /mnt/sda/s; for m in sda dup; do /bin/mountopt as-user /mnt/$m/s; echo SUID_$m=$?; done; "
                       "rm -f /mnt/sda/s; umount /mnt/dup; umount /mnt/sda; echo DONES", "120", timeout=200)
        gs = lambda tag: (re.search(rf"^{tag}=(.*)$", outs, re.M) or [None, ""])[1].strip()
        check("second_mount_own_suid", gs("SUID_sda") == "1" and gs("SUID_dup") == "0" and "DONES" in outs, outs.strip()[-300:])
        check("second_mount_flags_done", "DONE5" in out5, out5.strip()[-200:] if "DONE5" not in out5 else "")
        # Each mount is a mount of its own (card f2fs-double-mount-leftovers): the volume's device number in mountinfo, own
        # flags, `ro` of the volume shown at both, files opened through one keep that one busy and not the other, and the
        # flags of the one that stays survive the umount of the first.
        rc, out4 = drv("run", f"mount -t f2fs /dev/{da} /mnt/sda && mount -t f2fs -o nosuid,noexec /dev/{da} /mnt/dup; "
                       "echo MIDEV $(grep -E ' /mnt/(sda|dup) ' /proc/self/mountinfo | cut -d' ' -f3 | sort -u | wc -l); "
                       "opt() { grep \" $1 \" /proc/mounts | cut -d' ' -f4 | cut -d, -f1; }; "
                       "mount -o remount,ro /mnt/sda; echo RO1 $(opt /mnt/sda) $(opt /mnt/dup); "
                       "mount -o remount,rw /mnt/sda; echo RW1 $(opt /mnt/sda) $(opt /mnt/dup); echo z > /mnt/dup/own; echo RW1_WRITE=$?; "
                       "exec 7< /mnt/dup/own; umount /mnt/dup; echo OPEN_DUP=$?; exec 7<&-; "
                       "exec 7< /mnt/sda/own; umount /mnt/sda; echo OPEN_SDA=$?; exec 7<&-; "
                       "printf '#!/bin/sh\\nexit 0\\n' > /mnt/sda/t; chmod 755 /mnt/sda/t; umount /mnt/sda; echo U4_RC=$?; "
                       "/mnt/dup/t 2>/dev/null; echo NOEXEC_RC=$?; echo KEPT $(grep ' /mnt/dup ' /proc/mounts | grep -c nosuid); "
                       f"umount /mnt/dup; echo U5_RC=$?; mount -t f2fs /dev/{da} /mnt/dup; /mnt/dup/t; echo EXEC_RC=$?; "
                       "rm -f /mnt/dup/t /mnt/dup/own; umount /mnt/dup; echo DONE4", "120", timeout=200)
        g4 = lambda tag: (re.search(rf"^{tag}[= ](.*)$", out4, re.M) or [None, ""])[1].strip()
        check("double_mount_mountinfo_dev", g4("MIDEV") == "1", g4("MIDEV"))
        check("double_mount_ro_shown_at_both", g4("RO1") == "ro ro" and g4("RW1") == "rw rw" and g4("RW1_WRITE") == "0",
              f"{g4('RO1')!r} {g4('RW1')!r} {g4('RW1_WRITE')}")
        check("double_mount_open_file_ebusy", g4("OPEN_DUP") not in ("", "0") and g4("OPEN_SDA") not in ("", "0") and g4("U4_RC") == "0",
              f"{g4('OPEN_DUP')} {g4('OPEN_SDA')} {g4('U4_RC')}")
        check("double_mount_flags_survive_promotion", g4("NOEXEC_RC") == "126" and g4("KEPT") == "1", f"{g4('NOEXEC_RC')} {g4('KEPT')}")
        check("double_mount_flags_end_with_mount", g4("U5_RC") == "0" and g4("EXEC_RC") == "0" and "DONE4" in out4,
              f"{g4('U5_RC')} {g4('EXEC_RC')} {out4.strip()[-200:] if 'DONE4' not in out4 else ''}")
        # remount,ro is EBUSY while somebody can write, through either mount (Linux sb_prepare_remount_readonly): a file open for
        # writing, a shared writable mapping, a deleted file in use; not for a reader. `f2fs_ro=force` goes read-only anyway.
        rc, out5 = drv("run", f"mount -t f2fs /dev/{da} /mnt/sda && mount -t f2fs /dev/{da} /mnt/dup; echo r > /mnt/sda/rd; "
                       "opt() { grep \" $1 \" /proc/mounts | cut -d' ' -f4 | cut -d, -f1; }; R='mount -o remount,ro'; W='mount -o remount,rw'; "
                       "exec 7>> /mnt/dup/wr; $R /mnt/sda; echo WR_A=$?; $R /mnt/dup; echo WR_B=$?; echo WR_STATE $(opt /mnt/sda); "
                       "echo x >&7; echo WR_STILL=$?; $R,f2fs_ro=force /mnt/sda; echo FORCE=$?; echo FORCE_STATE $(opt /mnt/sda) $(opt /mnt/dup); "
                       "echo y >&7; echo FORCE_WRITE=$?; exec 7>&-; $W /mnt/sda; "
                       "$R,f2fs_ro=bogus /mnt/sda; echo BOGUS=$?; "
                       "exec 7< /mnt/sda/rd; $R /mnt/sda; echo RD=$?; exec 7<&-; $W /mnt/sda; "
                       "echo d > /mnt/sda/del; exec 7< /mnt/sda/del; rm /mnt/sda/del; $R /mnt/sda; echo DEL=$?; exec 7<&-; $R /mnt/sda; echo DEL_CLOSED=$?; $W /mnt/sda; "
                       "/bin/pcachetest mmaphold /mnt/sda/mm MM 5 > /tmp/mm.out 2>&1 & sleep 2; $R /mnt/sda; echo MAP=$?; wait; $R /mnt/sda; echo MAP_GONE=$?; $W /mnt/sda; "
                       "echo WRFILE $(cat /mnt/sda/wr); rm -f /mnt/sda/wr /mnt/sda/rd /mnt/sda/mm; umount /mnt/dup; umount /mnt/sda; echo DONE5", "120", timeout=200)
        g5 = lambda tag: (re.search(rf"^{tag}[= ](.*)$", out5, re.M) or [None, ""])[1].strip()
        bad = ("", "0")
        check("remount_ro_open_writer_ebusy", g5("WR_A") not in bad and g5("WR_B") not in bad and g5("WR_STATE") == "rw" and g5("WR_STILL") == "0",
              f"{g5('WR_A')} {g5('WR_B')} {g5('WR_STATE')} {g5('WR_STILL')}")
        check("remount_ro_forced", g5("FORCE") == "0" and g5("FORCE_STATE") == "ro ro" and g5("FORCE_WRITE") not in bad and g5("WRFILE") == "x",
              f"{g5('FORCE')} {g5('FORCE_STATE')!r} {g5('FORCE_WRITE')} {g5('WRFILE')!r}")
        check("remount_ro_bad_option", g5("BOGUS") not in bad, g5("BOGUS"))
        check("remount_ro_reader_ok", g5("RD") == "0", g5("RD"))
        check("remount_ro_deleted_file_ebusy", g5("DEL") not in bad and g5("DEL_CLOSED") == "0", f"{g5('DEL')} {g5('DEL_CLOSED')}")
        check("remount_ro_shared_mapping_ebusy", g5("MAP") not in bad and g5("MAP_GONE") == "0" and "DONE5" in out5,
              f"{g5('MAP')} {g5('MAP_GONE')} {out5.strip()[-200:] if 'DONE5' not in out5 else ''}")
        drv("stop", timeout=60)
        fr = subprocess.run([sys.executable, os.path.join(REPO, "scripts", "fsck-f2fs.py"), os.path.join(tmp, "d0.img"), "--strict-links"],
                            capture_output=True, text=True, errors="replace", timeout=300, cwd=REPO)
        check("double_mount_fsck_clean", fr.returncode == 0, (fr.stdout + fr.stderr).strip()[-200:])
        if fails: print(out.strip()[-900:])
    finally:
        try: drv("stop", timeout=60)
        except subprocess.TimeoutExpired: pass
        shutil.rmtree(tmp, ignore_errors=True)
    print("PASS stdev" if not fails else f"FAIL stdev {fails}")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main())
