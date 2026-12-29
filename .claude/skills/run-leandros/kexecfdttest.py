#!/usr/bin/env python3
"""kexecfdttest.py -- the kexec FDT block is returned to the map (lane kexecfdt, aarch64).

Each LeandrOS kexec FDT leaves its own 16 KiB block (FDT + AP park page) out of
/memory. Before the fix the next kernel never took it back, so holes piled up
along a kexec chain and `kexec -l` rejected images reaching past one.

Chain gen0 -> gen1 -> gen2 -> gen3 -> gen4 over the serial console, with the
debug knob kexec.fdt_low=1 (FDT in the first 16 KiB above the running image,
reserved at boot; firmware memory further up must never lie between the two, an
image may not cover that):
  gen1 loads gen2 with the FDT low (X1); gen3 then loads an image whose last
  PT_LOAD memsz is patched to end past X1 (rc must be 0) and kexecs into it.
Asserts "[KEXEC] boot FDT block ... returned to the map" in gen1..gen4.
KEXECFDT_NOFIX=1 adds kexec.keep_fdt_hole=1 to gen1/gen2 (the guard must FAIL).
The VM ends in the kexec'd kernel: run alone (runtests kexecfdt).
"""
import os
import re
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

REPO = driver.REPO_ROOT
PUSH = [sys.executable, os.path.join(REPO, "scripts/pi-serial-push.py"), "--port", "unix:" + driver.SERIAL_SOCK]
ENV = dict(os.environ, LEANDROS_PI_SERIAL="unix:" + driver.SERIAL_SOCK, LEANDROS_PI_LOGIN="root:root")
KEEP = " kexec.keep_fdt_hole=1" if os.environ.get("KEXECFDT_NOFIX") == "1" else ""
# The lock checker option of this run (runtests.py puts it into the command line it boots with). A kernel that loads
# its successor without --reuse-cmdline would lose it, and the rest of the group would go on unchecked.
LD = "".join(" " + w for w in os.environ.get("LEANDROS_RUN_CMDLINE", "").split() if w.startswith("lockdep="))[-40:]
KX = "/bin/kexec -l /boot/kexec --initrd=/boot/kexec-initrd"
# A >1500-byte append whose last knob must reach the next kernel's /proc/cmdline
# (lane cmdline: the kernel used to keep only 512 bytes). It must stay well below
# boot::COMMAND_LINE_SIZE (2048, NUL included) with "kexec.gen=N " and, on x86_64,
# the --reuse-cmdline text in front: kexec_file_load returns EINVAL above that.
LONG = " ".join(f"kexec.pad{i:03d}=0123456789abcdef" for i in range(52)) + " kexec.tail=KXTAILOK"


def exact_cmd(n):
    """A command line of exactly n characters made of unique key=value words."""
    toks, i = [], 0
    while n - len(" ".join(toks)) > 60:
        toks.append(f"kexec.b{i:03d}=0123456789abcdef")
        i += 1
    rem = n - len(" ".join(toks)) - (1 if toks else 0)
    toks.append("kexec.z=" + "a" * (rem - 8))
    s = " ".join(toks)
    assert len(s) == n, (len(s), n)
    return s


def guest(cmd, timeout=120):
    r = subprocess.run(PUSH + ["--timeout", str(timeout), "--cmd", cmd], capture_output=True, text=True, errors="replace", env=ENV)
    return r.returncode, (r.stdout + r.stderr)


def kexec_exec(extra):
    r = subprocess.run(PUSH + ["--timeout", "240", "--kexec-exec", extra], capture_output=True, text=True, errors="replace", env=ENV)
    return r.returncode


def log_from(mark):
    with open(driver.SERIAL_FULL_LOG, "rb") as f:
        f.seek(mark)
        return f.read().decode("latin-1")


def mark():
    return os.path.getsize(driver.SERIAL_FULL_LOG)


def last_pt_load(path):
    d = open(path, "rb").read()
    phoff, phentsize, phnum = struct.unpack_from("<Q", d, 32)[0], *struct.unpack_from("<HH", d, 54)
    best = None
    for i in range(phnum):
        o = phoff + i * phentsize
        if struct.unpack_from("<I", d, o)[0] != 1:
            continue
        paddr, memsz = struct.unpack_from("<QQ", d, o + 24)[0], struct.unpack_from("<Q", d, o + 40)[0]
        if memsz and (best is None or paddr + memsz > best[1] + best[2]):
            best = (o + 40, paddr, memsz)
    return best  # (file offset of p_memsz, paddr, memsz)


INITRD_PHYS = 0x48000000


def reserved_ram_ranges(floor):
    """Ranges the kernel prints "reserved" in [MEMMAP] (this boot, last map in the
    serial log), inside RAM and above `floor`, ascending."""
    with open(driver.SERIAL_FULL_LOG, "rb") as f:
        txt = f.read().decode("latin-1")
    txt = re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]", "", txt)
    runs, cur = [], []
    for line in txt.splitlines():
        mm = re.match(r"\[MEMMAP\] (0x[0-9a-fA-F]+) \+(0x[0-9a-fA-F]+) (\w[\w-]*)\s*$", line.strip())
        if mm:
            cur.append((int(mm.group(1), 16), int(mm.group(2), 16), mm.group(3)))
        elif cur:
            runs.append(cur)
            cur = []
    if cur:
        runs.append(cur)
    if not runs:
        return []
    ents = runs[-1]
    use = [(b, b + n) for b, n, k in ents if k == "usable"]
    if not use:
        return []
    lo, hi = min(a for a, _ in use), max(e for _, e in use)
    return sorted((b, b + n) for b, n, k in ents if k == "reserved" and b >= lo and b + n <= hi and b + n > floor)


def patch_image(off, memsz):
    """/tmp/k.elf = /boot/kexec with the p_memsz at file offset `off` replaced."""
    hexb = "".join(f"\\x{b:02x}" for b in struct.pack("<Q", memsz))
    return guest(f"cp /boot/kexec /tmp/k.elf && printf '{hexb}' | dd of=/tmp/k.elf bs=1 seek={off} conv=notrunc 2>&1 | tail -n 1")


def boundary_loads():
    """kexec_file_load takes cmdline_len up to COMMAND_LINE_SIZE (2048) with the
    NUL, as Linux does: 2047 characters load, 2048 characters (2049 B) EINVAL."""
    rc_ok, out_ok = guest(f"{KX} --append='{exact_cmd(2047)}'")
    rc_bad, out_bad = guest(f"{KX} --append='{exact_cmd(2048)}'")
    return (rc_ok == 0, out_ok.strip()[-80:],
            rc_bad != 0 and "nvalid argument" in out_bad, out_bad.strip()[-80:])


def main():
    fails = []
    if "x86_64" in guest("uname -m")[1]:
        # x86_64 has no FDT; just prove the chain gen0 -> gen1 -> gen2 still works.
        # Before the chain's own load: kexec -e runs whatever was loaded last.
        b_ok, b_out, b_bad, b_bout = boundary_loads()
        print("  cmdline 2047 chars loads:", b_ok, b_out, "| 2048 chars EINVAL:", b_bad, b_bout, flush=True)
        rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.gen=1'")
        print("  x86 load", rc, flush=True)
        r1 = kexec_exec("kexec.gen=1")
        # --reuse-cmdline keeps the whole running line (long on x86_64): fill what is left of 2047.
        _, wc = guest("wc -c < /proc/cmdline")
        used = int(re.findall(r"\d+", wc)[-1])
        print("  x86 running cmdline bytes:", used, flush=True)
        xlong = exact_cmd(max(60, 2000 - used - len("kexec.gen=2 ") - len(" kexec.tail=KXTAILOK"))) + " kexec.tail=KXTAILOK"
        rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.gen=2 {xlong}'")
        r2 = kexec_exec("kexec.gen=2")
        _, cl = guest("cat /proc/cmdline")
        tail = "kexec.tail=KXTAILOK" in cl and len(cl) > 1500
        print("  long cmdline carried through kexec:", tail, len(cl), flush=True)
        ok = r1 == 0 and r2 == 0 and rc == 0 and tail and b_ok and b_bad
        print("RESULT:", "PASS" if ok else "FAIL x86 chain")
        return 0 if ok else 1

    def check(name, ok, detail=""):
        print(f"  {'ok  ' if ok else 'FAIL'} {name} {detail}", flush=True)
        if not ok:
            fails.append(name)

    # gen0 (firmware map): an image covering firmware memory (ACPI tables, UEFI
    # runtime) must be refused. Where that memory lies depends on the host (QEMU
    # build, RAM size, TCG/HVF): Limine bootloader-reclaimable and kernel/module
    # ranges are also printed "reserved" in [MEMMAP] yet are legitimately loadable
    # (the Mac/HVF boot has such ranges up to 0x48000000). So aim at each reserved
    # RAM range of THIS boot's map above the image, nearest first, until the kernel
    # refuses one; if every one is accepted there is no firmware memory to aim at.
    off, paddr, memsz0 = last_pt_load(os.path.join(REPO, "target/final-aarch64/kernel-direct"))
    # kexec stages the initrd at the fixed INITRD_PHYS (kernel/src/kexec/mod.rs); an image
    # reaching it is EINVAL before the RAM check, so only ranges below it can be aimed at.
    cands = [(a, min(b, INITRD_PHYS)) for a, b in reserved_ram_ranges(paddr + memsz0) if a < INITRD_PHYS]
    print("  reserved RAM ranges above the image and below the initrd:", ", ".join(f"{a:#x}+{b - a:#x}" for a, b in cands) or "none", flush=True)
    refused = False
    tried = []
    for a, b in cands[:8]:
        rc, out = patch_image(off, ((b + 0xfff) & ~0xfff) - paddr)
        check(f"patch image over reserved {a:#x}", rc == 0, out.strip()[-60:])
        m = mark()
        rc, out = guest("/bin/kexec -l /tmp/k.elf --initrd=/boot/kexec-initrd; echo KRC=$?", timeout=240)
        lg = log_from(m)
        krc = re.search(r"KRC=(\d+)", out)
        typed = re.findall(r"\[KEXEC\]     map (0x[0-9a-f]+\+0x[0-9a-f]+ type [1-4])", lg)
        if bool(krc) and krc.group(1) != "0" and driver.full_log_has(lg, "is not usable RAM") and not driver.full_log_has(lg, "[KEXEC] loaded:") and bool(typed):
            check("image over firmware memory is refused", True, "; ".join(typed))
            refused = True
            break
        tried.append(f"{a:#x}")  # accepted: reclaimable/kernel memory, not firmware
    if not refused:
        if len(tried) == len(cands):
            print("  SKIP image over firmware memory is refused: not runnable here, this boot's map has no "
                  "firmware-reserved RAM below the initrd address (the reserved ranges there are all loadable bootloader-reclaimable/kernel memory: " + (", ".join(tried) or "none") + ")", flush=True)
        else:
            check("image over firmware memory is refused", False, "accepted: " + ", ".join(tried))
    b_ok, b_out, b_bad, b_bout = boundary_loads()
    check("cmdline of 2047 chars (2048 B with NUL) loads", b_ok, b_out)
    check("cmdline of 2048 chars (2049 B with NUL) is EINVAL", b_bad, b_bout)
    # gen0 -> gen1 (fdt_low on in gen1, so gen1's FDT for gen2 sits above its image).
    rc, out = guest(f"{KX} --reuse-cmdline --append='kexec.fdt_low=1 kexec.gen=1{KEEP}'")
    check("gen0 load", rc == 0, out.strip()[-80:])
    m = mark()
    check("gen0 -> gen1", kexec_exec("kexec.gen=1") == 0)
    # gen1 loads gen2 without --reuse-cmdline, so gen2 carries no knob but KEEP.
    m1 = mark()
    rc, out = guest(f"{KX} --append='kexec.gen=2{KEEP}{LD}'")
    lg = log_from(m1)
    mm = re.search(r"\[KEXEC\] loaded:.*?bootinfo=(0x[0-9a-fA-F]+)", lg)
    seg = re.findall(r"dest seg: (0x[0-9a-fA-F]+)-(0x[0-9a-fA-F]+)", lg)
    check("gen1 load", rc == 0 and mm and seg, out.strip()[-80:])
    if not (mm and seg):
        print("RESULT: FAIL " + ", ".join(fails))
        return 1
    x1 = int(mm.group(1), 16)
    seg_end = max(int(e, 16) for _, e in seg)
    print(f"  gen1: image ends {seg_end:#x}, FDT block X1={x1:#x}", flush=True)
    # Adjacent, so no firmware hole can lie between image and X1. (The knob used to
    # search the free lists after staging: X1 could land past UEFI runtime memory and
    # the patched image below was then rightly refused.)
    check("X1 is the first 16 KiB above the image", 0 <= x1 - seg_end < 0x4000, f"({x1 - seg_end:#x} above)")
    check("gen1 -> gen2", kexec_exec("kexec.gen=2") == 0)
    # gen2: plain load for gen3 (its own FDT is wherever the allocator puts it).
    rc, out = guest(f"{KX} --append='kexec.gen=3{LD} {LONG}'")
    check("gen2 load", rc == 0, out.strip()[-80:])
    check("gen2 -> gen3", kexec_exec("kexec.gen=3") == 0)
    _, cl = guest("cat /proc/cmdline")
    check("long cmdline carried through kexec (>1500 B, tail intact)", "kexec.tail=KXTAILOK" in cl and len(cl) > 1500, f"len={len(cl)}")
    # gen3: the image reaching past X1.
    pt = last_pt_load(os.path.join(REPO, "target/final-aarch64/kernel-direct"))
    off, paddr, memsz = pt
    new_end = x1 + 0x4000
    check("patch fits", new_end > paddr + memsz, f"(image ends {paddr + memsz:#x}, wanted {new_end:#x})")
    rc, out = patch_image(off, new_end - paddr)
    check("patch image", rc == 0, out.strip()[-60:])
    m3 = mark()
    rc, out = guest(f"/bin/kexec -l /tmp/k.elf --initrd=/boot/kexec-initrd --append='kexec.gen=4 kexec.test_straggler=3{LD}'; echo KRC=$?")
    lg3 = log_from(m3)
    krc = re.search(r"KRC=(\d+)", out)
    check("gen3 kexec -l past X1 rc=0", bool(krc) and krc.group(1) == "0", out.strip()[-120:] + " ".join(re.findall(r"destination [^\n]*", lg3))[:100])
    if krc and krc.group(1) == "0":
        check("gen3 -> gen4 (patched image)", kexec_exec("kexec.gen=4") == 0)
    # lane pikexec: gen4 kexecs with kexec.test_straggler=3 (a CPU spinning in
    # uart::getc, IRQs masked, RX lock held). gen5 must come up with 4 CPUs.
    if krc and krc.group(1) == "0":
        rc, out = guest(f"{KX} --append='kexec.gen=5 kexec.test_straggler=3 kexec.test_straggler_mode=sleep{LD}'")
        check("gen4 load", rc == 0, out.strip()[-80:])
        check("gen4 -> gen5 (straggler CPU)", kexec_exec("kexec.gen=5") == 0)
        rc, out = guest("grep -c '^processor' /proc/cpuinfo")
        check("gen5 has 4 CPUs online", re.findall(r"\d+", out)[-1:] == ["4"], out.strip()[-40:])
    # lane pikexec3: gen5 kexecs with a CPU looping msleep(1) under a spin::Mutex
    # (the brcmf radio loop); it must still park. gen6 must have 4 CPUs.
    if krc and krc.group(1) == "0":
        rc, out = guest(f"{KX} --append='kexec.gen=6 kexec.test_straggler=3 kexec.test_straggler_mode=lock{LD}'")
        check("gen5 load (sleep straggler)", rc == 0, out.strip()[-80:])
        check("gen5 -> gen6 (msleep straggler)", kexec_exec("kexec.gen=6") == 0)
        rc, out = guest("grep -c '^processor' /proc/cpuinfo")
        check("gen6 has 4 CPUs online", re.findall(r"\d+", out)[-1:] == ["4"], out.strip()[-40:])
        check("sleep straggler path exercised", driver.full_log_has(log_from(0), "looping msleep(1) holding a spin::Mutex"))
    # lane pikexec5: gen6 kexecs with CPU 3 spinning (IRQs masked) on a spin::Mutex
    # that another CPU holds and parked with. It must park via spin's relax hook.
    if krc and krc.group(1) == "0":
        rc, out = guest(f"{KX} --append='kexec.gen=7 kexec.test_straggler=3 kexec.test_straggler_mode=rq{LD}'")
        check("gen6 load (lock straggler)", rc == 0, out.strip()[-80:])
        check("gen6 -> gen7 (spin lock straggler)", kexec_exec("kexec.gen=7") == 0)
        rc, out = guest("grep -c '^processor' /proc/cpuinfo")
        check("gen7 has 4 CPUs online", re.findall(r"\d+", out)[-1:] == ["4"], out.strip()[-40:])
        check("lock straggler path exercised", driver.full_log_has(log_from(0), "spinning on a spin::Mutex held by a parked CPU"))
        # lane pikexec7: gen7 kexecs with CPU 3 spinning (IRQs masked) on a run-queue
        # lock another CPU holds forever; it must park via tlb_service_pending().
        rc, out = guest(f"{KX} --append='kexec.gen=8 kexec.test_straggler=3 kexec.test_straggler_mode=busy{LD}'")
        check("gen7 load (rq straggler)", rc == 0, out.strip()[-80:])
        check("gen7 -> gen8 (rq lock straggler)", kexec_exec("kexec.gen=8") == 0)
        rc, out = guest("grep -c '^processor' /proc/cpuinfo")
        check("gen8 has 4 CPUs online", re.findall(r"\d+", out)[-1:] == ["4"], out.strip()[-40:])
        check("rq straggler path exercised", driver.full_log_has(log_from(0), "spinning on a run-queue lock held by a parked CPU"))
        # lane pistragglerfix: gen8 kexecs with CPU 3 looping the brcmf-style busy pass
        # (spin::Mutex held, IRQs masked, only masked_poll_point() as a poll point).
        rc, out = guest(f"{KX} --append='kexec.gen=9{LD}'")
        check("gen8 load (busy straggler)", rc == 0, out.strip()[-80:])
        check("gen8 -> gen9 (busy straggler)", kexec_exec("kexec.gen=9") == 0)
        rc, out = guest("grep -c '^processor' /proc/cpuinfo")
        check("gen9 has 4 CPUs online", re.findall(r"\d+", out)[-1:] == ["4"], out.strip()[-40:])
        check("busy straggler path exercised", driver.full_log_has(log_from(0), "looping a busy pass holding a spin::Mutex"))
    full = log_from(0)
    check("straggler path exercised", driver.full_log_has(full, "straggler spinning in uart::getc"))
    for bad in ("never reached the park page", "never came online", "still in the old kernel"):
        check("no '" + bad + "'", bad not in full)
    n = len(re.findall(r"\[KEXEC\] boot FDT block 0x[0-9a-fA-F]+-0x[0-9a-fA-F]+ returned to the map", full))
    check("FDT block returned in gen1..gen4", n >= 4 if not KEEP else True, f"(count {n})")
    print("RESULT:", "PASS" if not fails else "FAIL " + ", ".join(fails))
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
