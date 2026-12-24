#!/usr/bin/env python3
"""pagecache-crashtest.py <arch> — page cache + fsync ordering across a SIGKILL.

Data that exists only as dirty page-cache pages (stored through a
MAP_SHARED mapping, still mapped) must reach f2fs as write requests before
fsync/fdatasync/syncfs/sync decide whether a checkpoint is needed (lane
fsyncbatch skips the checkpoint for a file it thinks is clean). Also checks
plain write-through + `sync -d`, and msync(MS_SYNC) (pcachetest quick's
fsync_durable + `pcachetest verify`). Adapted from lane fsyncbatch's
crashtest.py.

--failinj N (suites pcachebgfail = 2, pagecache-nomem = 3) boots with mm.failinj=N: the background page-cache
task gets no heap memory (2), nor does the write-back of fsync/msync/sync/remount (3). Everything above must
still hold: written, or an error, never "done" with the data gone after the kill.
"""
import os, re, shutil, subprocess, sys
HERE = os.path.dirname(os.path.abspath(__file__))
WT = os.environ.get("REPO", os.path.abspath(os.path.join(HERE, "../../..")))

os.environ.setdefault("LEANDROS_RUN_ID", "pccrash")
os.environ.pop("LEANDROS_USB_STICK", None)
sys.path.insert(0, HERE)
os.chdir(WT)
import driver  # noqa

arch = sys.argv[1] if len(sys.argv) > 1 and not sys.argv[1].startswith("--") else os.environ.get("LEANDROS_TEST_ARCH", "aarch64")
fails = []
failinj = sys.argv[sys.argv.index("--failinj") + 1] if "--failinj" in sys.argv else None
if failinj:
    src = os.environ.get("LEANDROS_DISK_IMAGE") or os.path.join(WT, f"leandros-limine-{arch}.img")
    bimg = os.path.join(os.environ.get("FFSESSION_OUT", "/tmp"), f"pccrash-inj{failinj}-{os.environ['LEANDROS_RUN_ID']}-{arch}.img")
    os.makedirs(os.path.dirname(bimg), exist_ok=True)
    if subprocess.run(["cp", "--reflink=auto", "--sparse=always", src, bimg]).returncode != 0:
        shutil.copyfile(src, bimg)
    subprocess.run([os.path.join(WT, "scripts", "set-image-cmdline.sh"), bimg,
                    f"mm.failinj={failinj} ksync.atomic_sleep=strict"], check=True, stdout=subprocess.DEVNULL)
    # The copy must be on the host's disk before the boot: else the guest's first flush writes all of it out, which
    # takes many seconds on a slow disk (Pi) and looks like a sync that does not return.
    fd = os.open(bimg, os.O_RDWR)
    os.fsync(fd)
    os.close(fd)
    os.environ["LEANDROS_DISK_IMAGE"] = bimg


def boot():
    driver.cmd_start(arch)
    driver.cmd_login("root", "root", timeout=60 * driver.wait_scale(arch))


def run(c, t=180):
    r = driver.serial_run(c, timeout=t, arch=arch)
    print(f"$ {c}\n{r['output']}\n[rc={r['rc']} {r['status']} {r['secs']}s]", flush=True)
    return r


def hard_kill():
    why = driver.hard_kill()
    if why:
        fails.append(why)


def expect(r, want, what):
    if want not in r["output"]:
        fails.append(f"{what}: wanted {want!r}")
        print(f"FAIL {what}", flush=True)
    else:
        print(f"ok   {what}", flush=True)


boot()
run("rm -f /root/pc_w /root/pc_m* /root/pc_h* /root/pc_r1 /root/pc_nosync /root/pc_dur.bin; sync; echo SETUP_OK")
# msync(MS_SYNC) and fsync of written data (pcachetest's own cases).
r = run("/bin/pcachetest quick", 600)
for case in ("fsync_durable", "fork_writeback", "fork_truncate", "fork_sealed", "memfd_future_seal", "mprotect_wb", "sync_hot_pages"):
    expect(r, f"{case}: PASS", f"pcachetest quick {case}")
    if f"{case}: PASS" not in r["output"]:
        fails.append("; ".join(l.strip() for l in r["output"].splitlines() if l.strip().startswith(case))[:300])
# Plain write (write-through to f2fs) + per-file fsync.
run("echo W1 > /root/pc_w && sync -d /root/pc_w && echo W_DONE")
# Dirty mapped pages, synced by the mapping process itself, still mapped.
for tag, how in (("M1", "fsync"), ("M2", "fdatasync"), ("M3", "syncfs"), ("M4", "sync"), ("M5", "sfr")):
    r = run(f"(/bin/pcachetest mmapsync /root/pc_{tag.lower()} {tag} {how} > /tmp/{tag}.out 2>&1 &); "
            f"sleep 3; cat /tmp/{tag}.out")
    expect(r, "MMAPSYNC_DONE", f"mmapsync {how} returned")
    if "MMAPSYNC_DONE" not in r["output"]:
        # Still a failure; say whether the call was late (and by how much), returned an error, or hangs.
        late = run(f"for i in $(seq 1 20); do grep -q MMAPSYNC_DONE /tmp/{tag}.out && break; sleep 1; done; "
                   f"echo late=$i; cat /tmp/{tag}.out; ps -ef | grep mmapsync; "
                   "cat /proc/pcache")
        fails.append(f"{how} after 3 s more detail: " + " | ".join(late["output"].split("\n"))[:1500])
# Dirty mapped pages held by another process, synced from outside.
r = run("(/bin/pcachetest mmaphold /root/pc_h1 H1 120 > /tmp/h1.out 2>&1 &); sleep 2; "
        "cat /tmp/h1.out; sync -d /root/pc_h1 && echo H1_SYNCED")
expect(r, "H1_SYNCED", "sync -d of a file another process holds dirty")
r = run("(/bin/pcachetest mmaphold /root/pc_h2 H2 120 > /tmp/h2.out 2>&1 &); sleep 2; "
        "cat /tmp/h2.out; sync && echo H2_SYNCED")
expect(r, "H2_SYNCED", "sync(2) with a file another process holds dirty")
if failinj:
    r = run("cat /proc/pcache")
    for k in ("bg_refused",) + (("wb_refused",) if failinj == "3" else ()):
        m = re.search(rf"{k}\s*:?\s*(\d+)", r["output"])
        n = int(m.group(1)) if m else 0
        print(f"{'ok  ' if n else 'FAIL'} injection fired: {k}={n}", flush=True)
        if not n:
            fails.append(f"injection never fired: {k}")
# Control: a mapped store nobody synced (may be lost; must not corrupt).
run("(/bin/pcachetest mmaphold /root/pc_nosync N1 120 > /dev/null 2>&1 &); sleep 1; echo NOSYNC_STORED")
# Pages that a running process keeps dirtying: a plain remount read-only is EBUSY. A forced one goes through, and loses nothing it
# accepted: the pages are write-protected and written first, a later store is a SIGBUS. So what the page cache holds then is on
# the disk (read with O_DIRECT, while the volume is read-only and nothing can be written late) and is there after a kill.
r = run("(/bin/pcachetest mmaphot /root/pc_hot 15 > /tmp/hot.out 2>&1 &); sleep 3; cat /tmp/hot.out; "
        "mount -o remount,ro / && echo RO_TAKEN || echo RO_$((1+0))_REFUSED; echo RW > /root/pc_rw && echo STILL_$((1+0))_RW; "
        "mount -o remount,ro,f2fs_ro=force / && echo RO_$((1+1))_FORCED; echo RW > /root/pc_rw2 || echo NOW_$((1+0))_RO; "
        "for i in $(seq 1 30); do grep -q MMAPHOT_DONE /tmp/hot.out && break; sleep 1; done; cat /tmp/hot.out")
expect(r, "RO_1_REFUSED", "remount read-only under a busy shared mapping is refused")
expect(r, "STILL_1_RW", "the volume is still writable after the refused remount")
expect(r, "RO_2_FORCED", "a forced remount read-only goes through while pages keep getting dirty")
expect(r, "NOW_1_RO", "the volume is read-only after the forced remount")
expect(r, "MMAPHOT_SIGBUS 2", "both busy writers get SIGBUS, no store is accepted and dropped")
expect(r, "MMAPHOT_DONE", "the busy writers' parent ran to its end")


def md5(cmd):
    m = re.search(r"\b([0-9a-f]{32})\b", run(cmd)["output"])
    return m.group(1) if m else None


hot = md5("md5sum /root/pc_hot")
expect(run("/bin/pcachetest directcmp /root/pc_hot"), f"DIRECTCMP_SAME {200 * 4096}", "the busy pages are on the disk after the forced remount")
# The volume stays read-only until the kill: a remount,rw could write out late what the forced remount had left in memory.
hard_kill()
boot()
again = md5("md5sum /root/pc_hot")
ok = hot is not None and again == hot
print(f"{'ok  ' if ok else 'FAIL'} the busy pages survived SIGKILL right after the forced remount ({hot} {again})", flush=True)
if not ok:
    fails.append(f"busy pages after SIGKILL: {again}, before {hot}")
for tag in ("M1", "M2", "M3", "M4", "M5", "H1", "H2"):
    expect(run(f"tr -d '\\000' < /root/pc_{tag.lower()}"), tag, f"{tag} survived SIGKILL")
expect(run("cat /root/pc_w"), "W1", "write + sync -d survived SIGKILL")
expect(run("/bin/pcachetest verify"), "verify_durable: PASS", "msync(MS_SYNC) data survived SIGKILL")
run("ls -la /root/pc_nosync; tr -d '\\000' < /root/pc_nosync; echo")
expect(run("echo POST > /root/pc_post && sync -d /root/pc_post && cat /root/pc_post"), "POST",
       "volume writable after crash")
expect(run("mount -o remount,ro,f2fs_ro=force / && mount -o remount,rw / && echo RW > /root/pc_rw && echo AGAIN_$((1+0))_RW; rm -f /root/pc_rw"),
       "AGAIN_1_RW", "the volume is writable again after a forced remount and remount,rw")
# Dirty through a live mapping: a plain remount is EBUSY (Linux), a forced one writes the page before the volume goes read-only.
r = run("(/bin/pcachetest mmaphold /root/pc_r1 R1 120 > /tmp/r1.out 2>&1 &); sleep 2; "
        "cat /tmp/r1.out; mount -o remount,ro / || echo RO_$((0+1))_BUSY; mount -o remount,ro,f2fs_ro=force / && echo RO_$((1+1))")
expect(r, "RO_1_BUSY", "remount read-only with a writable shared mapping is EBUSY")
expect(r, "RO_2", "forced remount read-only with a dirty mapping")
hard_kill()
boot()
expect(run("tr -d '\\000' < /root/pc_r1"), "R1", "R1 survived SIGKILL")
run("rm -f /root/pc_w /root/pc_m* /root/pc_h* /root/pc_r1 /root/pc_nosync /root/pc_post /root/pc_dur.bin; sync")
driver.cmd_stop()
if failinj:
    os.unlink(os.environ["LEANDROS_DISK_IMAGE"])
print("PC_CRASHTEST", arch, "PASS" if not fails else "FAIL", fails)
sys.exit(1 if fails else 0)
