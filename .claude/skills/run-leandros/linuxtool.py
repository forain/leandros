#!/usr/bin/env python3
"""linuxtool.py: run real Linux file system tools (fsck.f2fs, mkfs.xfs, xfs_repair, ...) on image FILES, on any host.

    import linuxtool
    r = linuxtool.run(["fsck.f2fs", "--dry-run", img], [img])            # images are read-only unless writable=True
    r = linuxtool.run(["mkfs.xfs", "-q", "-f", img], [img], writable=True)
    r = linuxtool.mount_run(img, "xfs", "ls /mnt/t; cat /mnt/t/f1", writable=True)   # real Linux mount (journal replay)
    with linuxtool.Session([a, b]) as s:  s.run([...]); s.run([...])      # several calls per boot (about 20 ms each)

Result: .rc .stdout .stderr (str) .out .err (bytes) .mode ("native" | "vm") .kernel_log (VM, on rc != 0).
A tool or VM failure raises InfraError (never returned as a result, so never as a pass); a failing check is just rc != 0.

Mode: the native tool when installed (on PATH), else a tiny VM of the host's own architecture (KVM on Linux, HVF on macOS):
Alpine linux-virt kernel + an initramfs of busybox, f2fs-tools, xfsprogs, e2fsprogs. Everything is pinned by sha256 in
linuxtool.lock.json and downloaded once into ~/.cache/leandros/linuxtool (LINUXTOOL_CACHE). The images are attached as
virtio disks (read-only unless writable); commands travel over the serial line (base64), no network, no sudo, no Docker,
no real device. mount_run always uses the VM (a mount needs root natively).
Env: LINUXTOOL_FORCE_VM=1 (never native), LINUXTOOL_QEMU, LINUXTOOL_ACCEL (kvm|hvf|tcg), LINUXTOOL_MEM (MiB, default 1024),
LINUXTOOL_TIMEOUT (default per call, 600 s).
CLI: linuxtool.py --repin (resolve latest Alpine stable, rewrite the lock) | --prepare | --selftest | -- cmd args...
"""
import base64, gzip, hashlib, io, json, os, platform, queue, re, shlex, shutil, stat, subprocess, struct, sys, tarfile
import tempfile, threading, time, urllib.request, zlib

HERE = os.path.dirname(os.path.abspath(__file__))
LOCK = os.path.join(HERE, "linuxtool.lock.json")
CACHE = os.environ.get("LINUXTOOL_CACHE") or os.path.expanduser("~/.cache/leandros/linuxtool")
MIRROR = "https://dl-cdn.alpinelinux.org/alpine"
ROOTS = ["busybox-static", "attr", "acl", "musl", "f2fs-tools", "xfsprogs", "xfsprogs-extra", "e2fsprogs", "e2fsprogs-extra"]
SKIP_PKGS = {"busybox", "busybox-binsh", "alpine-baselayout", "alpine-baselayout-data", "alpine-keys", "apk-tools",
             "alpine-release", "scanelf", "ssl_client"}
MODULES = ["virtio_pci", "virtio_blk", "f2fs", "xfs", "ext4", "loop", "vfat", "exfat", "nls_cp437", "nls_utf8", "nls_ascii", "nls_iso8859_1"]
CONSOLE = {"x86_64": "ttyS0", "aarch64": "ttyAMA0"}


class InfraError(Exception):
    """The tool or the VM could not be run: not a verdict on the image."""


class Result:
    def __init__(self, rc, out, err, mode, kernel_log=""):
        self.rc, self.out, self.err, self.mode, self.kernel_log = rc, out, err, mode, kernel_log
        self.stdout, self.stderr = out.decode(errors="replace"), err.decode(errors="replace")
        self.returncode = rc

    def __repr__(self):
        return f"Result(rc={self.rc}, mode={self.mode}, stdout={self.stdout[-200:]!r}, stderr={self.stderr[-200:]!r})"


def install_infra_hook():
    """An uncaught InfraError ends the program with a clear line and rc 3 (a failed check is rc 1)."""
    prev = sys.excepthook

    def hook(t, v, tb):
        if isinstance(v, InfraError):
            print(f"INFRA ERROR (linuxtool, not a verdict on the image): {v}", flush=True)
            os._exit(3)
        prev(t, v, tb)
    sys.excepthook = hook


def host_arch():
    if os.environ.get("LINUXTOOL_ARCH"):      # testing a foreign guest under TCG
        return os.environ["LINUXTOOL_ARCH"]
    m = platform.machine().lower()
    return "aarch64" if m in ("arm64", "aarch64") else "x86_64" if m in ("x86_64", "amd64") else m


# ---------------------------------------------------------------- assets: lock, download, kernel, initramfs

def _get(url, timeout=120):
    try:
        with urllib.request.urlopen(url, timeout=timeout) as r:
            return r.read()
    except Exception as e:
        if shutil.which("curl"):         # python's TLS store can be missing (macOS system python)
            p = subprocess.run(["curl", "-fsSL", "--max-time", str(timeout), url], capture_output=True)
            if p.returncode == 0:
                return p.stdout
        raise InfraError(f"download of {url} failed: {e}")


def _apkindex(branch, repo, arch):
    raw = _get(f"{MIRROR}/{branch}/{repo}/{arch}/APKINDEX.tar.gz")
    tf = tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz")
    txt = tf.extractfile("APKINDEX").read().decode()
    pk = []
    for blk in txt.split("\n\n"):
        d = {}
        for ln in blk.splitlines():
            if len(ln) > 2 and ln[1] == ":":
                d[ln[0]] = ln[2:]
        if "P" in d:
            d["repo"] = repo
            pk.append(d)
    return pk


def repin(branch=None):
    """Resolve the closure of ROOTS + linux-virt on the latest stable branch for both arches; write the lock."""
    if branch is None:
        idx = _get(f"{MIRROR}/latest-stable/releases/x86_64/latest-releases.yaml").decode()
        m = re.search(r"branch:\s*(v\d+\.\d+)", idx)
        branch = m.group(1) if m else "latest-stable"
    lock = {"branch": branch, "arch": {}}
    for arch in ("x86_64", "aarch64"):
        pk = _apkindex(branch, "main", arch) + _apkindex(branch, "community", arch)
        byname, prov = {}, {}
        for p in pk:
            byname.setdefault(p["P"], p)
            for x in [p["P"]] + p.get("p", "").split():
                prov.setdefault(re.split(r"[<>=~]", x)[0], p)
        want, seen = ROOTS + ["linux-virt"], {}
        while want:
            n = want.pop()
            p = byname.get(n) or prov.get(n)
            if p is None:
                if n.startswith(("cmd:", "!")):
                    continue
                raise InfraError(f"repin: {n} not found for {arch}")
            if p["P"] in seen or p["P"] in SKIP_PKGS:
                continue
            seen[p["P"]] = p
            if p["P"] == "linux-virt":
                continue          # its dependencies (mkinitfs, kmod, ...) are not needed
            for dep in p.get("D", "").split():
                if dep.startswith(("!", "cmd:")):
                    continue
                want.append(re.split(r"[<>=~]", dep)[0])
        files = []
        for n, p in sorted(seen.items()):
            name = f"{n}-{p['V']}.apk"
            data = _get(f"{MIRROR}/{branch}/{p['repo']}/{arch}/{name}", 600)
            files.append({"name": name, "repo": p["repo"], "sha256": hashlib.sha256(data).hexdigest()})
            os.makedirs(os.path.join(CACHE, "dl", arch), exist_ok=True)
            with open(os.path.join(CACHE, "dl", arch, name), "wb") as f:
                f.write(data)
        lock["arch"][arch] = files
    with open(LOCK, "w") as f:
        json.dump(lock, f, indent=1)
        f.write("\n")
    return lock


def _load_lock():
    try:
        return json.load(open(LOCK))
    except Exception as e:
        raise InfraError(f"cannot read {LOCK}: {e} (run linuxtool.py --repin)")


def _apk_files(path):
    """Yield (name, kind, mode, data/linkname) of an .apk (concatenated gzip streams of tar)."""
    with open(path, "rb") as f:
        raw = f.read()
    tf = tarfile.open(fileobj=io.BytesIO(gzip.decompress(raw)), mode="r:", ignore_zeros=True)
    for m in tf:
        if m.name.startswith("."):
            continue
        if m.isdir():
            yield m.name, "d", m.mode, None
        elif m.isreg():
            yield m.name, "f", m.mode, tf.extractfile(m).read()
        elif m.issym():
            yield m.name, "l", m.mode, m.linkname
        elif m.islnk():
            yield m.name, "h", m.mode, m.linkname


def _newc(entries):
    """entries: list of (path, mode, data bytes | link target for symlinks | None for dirs) -> cpio newc bytes."""
    out, ino = io.BytesIO(), 1

    def put(name, mode, data):
        nonlocal ino
        nm = name.encode() + b"\0"
        hdr = "070701" + "".join("%08X" % v for v in (ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(nm), 0))
        ino += 1
        out.write(hdr.encode() + nm)
        out.write(b"\0" * (-(110 + len(nm)) % 4))
        out.write(data)
        out.write(b"\0" * (-len(data) % 4))
    for p, mode, data in entries:
        put(p, mode, data if data is not None else b"")
    put("TRAILER!!!", 0, b"")
    return out.getvalue()


INIT = r"""#!/bin/busybox sh
/bin/busybox --install -s /bin
export PATH=/sbin:/usr/sbin:/bin:/usr/bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev; mount -t tmpfs t /tmp
for m in $(cat /lib/modules/load); do insmod /lib/modules/$m.ko 2>/dev/null; done
N=$(sed -n 's/.*lt\.disks=\([0-9]*\).*/\1/p' /proc/cmdline)
i=0; while [ $i -lt 100 ]; do
  c=0; for d in /sys/block/vd*; do [ -e $d/serial ] || continue; s=$(cat $d/serial); ln -sf /dev/${d##*/} /dev/$s; c=$((c+1)); done
  [ "$c" -ge "${N:-0}" ] && break; i=$((i+1)); sleep 0.05; done
dmesg -n 1
stty raw -echo 2>/dev/null
printf '\001LT:READY %s\n' "$(uname -r)"
while IFS= read -r line; do
  [ "$line" = Q ] && break
  printf %s "$line" | base64 -d > /tmp/cmd
  sh /tmp/cmd >/tmp/o 2>/tmp/e </dev/null; rc=$?
  printf '\001LT:RC %s\n' $rc
  printf '\001LT:OUT '; base64 -w0 /tmp/o; echo
  printf '\001LT:ERR '; base64 -w0 /tmp/e; echo
  printf '\001LT:END\n'
done
sync; poweroff -f
"""


def _kernel_bytes(path):
    """vmlinuz of the apk; an arm64 EFI zboot image is unpacked to the plain Image (QEMU cannot load zboot)."""
    d = open(path, "rb").read()
    if d[4:8] == b"zimg":
        off, size = struct.unpack_from("<II", d, 8)
        comp = d[24:32].rstrip(b"\0")
        blob = d[off:off + size]
        if comp == b"gzip":
            return gzip.decompress(blob)
        raise InfraError(f"kernel zboot compression {comp!r} not supported")
    return d


def prepare(arch=None, modules=()):
    """Download + verify + build kernel and initramfs for ARCH into the cache; returns (kernel, initramfs, version info).
    modules: kernel modules besides MODULES (an initramfs of its own)."""
    wanted = MODULES + [m for m in modules if m not in MODULES]
    arch = arch or host_arch()
    lock = _load_lock()
    files = lock["arch"].get(arch)
    if not files:
        raise InfraError(f"no lock entry for {arch}")
    key = hashlib.sha256(json.dumps(files, sort_keys=True).encode() + hashlib.sha256(INIT.encode()).digest()
                         + ",".join(wanted).encode() + b"v1").hexdigest()[:16]
    d = os.path.join(CACHE, arch)
    os.makedirs(d, exist_ok=True)
    kern, ird, info = (os.path.join(d, f"vmlinuz-{key}"), os.path.join(d, f"initramfs-{key}.gz"),
                       os.path.join(d, f"info-{key}.txt"))
    if all(os.path.exists(p) for p in (kern, ird, info)):
        return kern, ird, open(info).read().strip()
    dl = os.path.join(CACHE, "dl", arch)
    os.makedirs(dl, exist_ok=True)
    paths = {}
    for f in files:
        p = os.path.join(dl, f["name"])
        if not os.path.exists(p):
            data = _get(f"{MIRROR}/{lock['branch']}/{f['repo']}/{arch}/{f['name']}", 600)
            with open(p + ".part", "wb") as fh:
                fh.write(data)
            os.replace(p + ".part", p)
        h = hashlib.sha256(open(p, "rb").read()).hexdigest()
        if h != f["sha256"]:
            raise InfraError(f"{f['name']}: sha256 {h} != pinned {f['sha256']} (the mirror replaced it: linuxtool.py --repin)")
        paths[f["name"]] = p
    tree = {}      # path -> (mode, data) ; symlinks mode S_IFLNK
    kdir_files = {}
    for name, p in sorted(paths.items()):
        is_kernel = name.startswith("linux-virt-")
        for fn, kind, mode, data in _apk_files(p):
            if is_kernel:
                if fn == "boot/vmlinuz-virt":
                    open(kern, "wb").write(_kernel_bytes_from(data))
                elif fn.startswith("lib/modules/") and kind == "f":
                    kdir_files[fn] = data
                continue
            if fn.startswith(("usr/share/man", "usr/share/doc", "usr/share/locale", "usr/include", "usr/lib/pkgconfig",
                              "usr/share/info", "usr/share/bash-completion", "etc/")) or fn.endswith((".a", ".h")):
                continue
            if kind == "h":
                src = tree.get(data.lstrip("/"))
                if src:
                    tree[fn] = src
                continue
            tree[fn] = (stat.S_IFDIR | 0o755, None) if kind == "d" else \
                (stat.S_IFLNK | 0o777, data.encode()) if kind == "l" else (stat.S_IFREG | (mode & 0o7777), data)
    if not os.path.exists(kern):
        raise InfraError("linux-virt has no boot/vmlinuz-virt")
    bb = tree.get("bin/busybox.static")
    if bb is None:
        raise InfraError("busybox-static missing from the lock")
    tree["bin/busybox"] = bb
    mods, load = _modules(kdir_files, wanted)
    for n, data in mods.items():
        tree[f"lib/modules/{n}.ko"] = (stat.S_IFREG | 0o644, data)
    tree["lib/modules/load"] = (stat.S_IFREG | 0o644, ("\n".join(load) + "\n").encode())
    tree["init"] = (stat.S_IFREG | 0o755, INIT.encode())
    for dd in ("proc", "sys", "dev", "tmp", "mnt", "root", "lib/modules", "bin", "sbin", "usr/bin", "usr/sbin"):
        tree.setdefault(dd, (stat.S_IFDIR | 0o755, None))
    ents = [(p, m, dt) for p, (m, dt) in sorted(tree.items())]
    z = zlib.compressobj(3, zlib.DEFLATED, 31)
    blob = z.compress(_newc(ents)) + z.flush()
    open(ird + ".part", "wb").write(blob)
    os.replace(ird + ".part", ird)
    ver = ", ".join(sorted(n[:-4] for n in paths if re.match(r"(linux-virt|f2fs-tools|xfsprogs|e2fsprogs)-\d", n)))
    open(info, "w").write(f"alpine {lock['branch']}: {ver}")
    return kern, ird, open(info).read().strip()


def _kernel_bytes_from(data):
    tmp = tempfile.NamedTemporaryFile(delete=False)
    tmp.write(data)
    tmp.close()
    try:
        return _kernel_bytes(tmp.name)
    finally:
        os.unlink(tmp.name)


def _modules(files, wanted):
    """Needed modules (+ dependencies) from the kernel apk, decompressed, in load order."""
    dep, path = {}, {}
    depf = [v for k, v in files.items() if k.endswith("/modules.dep")]
    if not depf:
        raise InfraError("linux-virt: no modules.dep")
    for ln in depf[0].decode().splitlines():
        a, _, b = ln.partition(":")
        dep[a] = b.split()
        path[re.sub(r"\.ko(\.\w+)?$", "", os.path.basename(a)).replace("-", "_")] = a
    root = [k for k in files if k.endswith("/modules.dep")][0].rsplit("/", 1)[0]
    order, seen = [], set()

    def visit(rel):
        if rel in seen:
            return
        seen.add(rel)
        for x in dep.get(rel, []):
            visit(x)
        order.append(rel)
    for m in wanted:
        if m in path:
            visit(path[m])
        elif m not in MODULES:
            raise InfraError(f"linux-virt has no module {m}")
    mods, load = {}, []
    for rel in order:
        data = files.get(f"{root}/{rel}")
        if data is None:
            continue
        if rel.endswith(".gz"):
            data = gzip.decompress(data)
        elif rel.endswith(".zst"):
            raise InfraError("zstd-compressed kernel modules are not supported")
        n = re.sub(r"\.ko(\.\w+)?$", "", os.path.basename(rel))
        mods[n] = data
        load.append(n)
    return mods, load


# ---------------------------------------------------------------- the VM

def _qemu(arch):
    if os.environ.get("LINUXTOOL_QEMU"):
        if not os.path.exists(os.environ["LINUXTOOL_QEMU"]):
            raise InfraError(f"LINUXTOOL_QEMU={os.environ['LINUXTOOL_QEMU']} does not exist")
        return os.environ["LINUXTOOL_QEMU"]
    cands = [shutil.which(f"qemu-system-{arch}"),
             f"/opt/homebrew/bin/qemu-system-{arch}", f"/usr/local/bin/qemu-system-{arch}"]
    for c in cands:
        if c and os.path.exists(c):
            return c
    raise InfraError(f"qemu-system-{arch} not found (set LINUXTOOL_QEMU)")


def _accel():
    a = os.environ.get("LINUXTOOL_ACCEL")
    if a:
        return a
    if sys.platform == "darwin":
        return "hvf"
    return "kvm" if os.access("/dev/kvm", os.R_OK | os.W_OK) else "tcg"


class Session:
    """One VM with the given images attached (read-only unless writable); run() any number of commands in it."""
    _announced = set()

    def __init__(self, images=(), writable=False, timeout=None, tag="", modules=(), qemu_args=()):
        """modules: more kernel modules to load; qemu_args: more of QEMU's arguments (a network card, ...)."""
        self.modules, self.qemu_args = tuple(modules), list(qemu_args)
        self.images = [os.path.abspath(i) for i in images]
        self.writable = writable
        self.timeout = timeout or float(os.environ.get("LINUXTOOL_TIMEOUT", 600))
        self.arch = host_arch()
        self.proc = None
        self.boot_log = []
        self.q = queue.Queue()
        for i in self.images:
            if not os.path.exists(i):
                raise InfraError(f"image {i} does not exist")

    def __enter__(self):
        self.start()
        return self

    def __exit__(self, *a):
        self.close()

    def _cmdline(self, kern, ird):
        arch, accel = self.arch, _accel()
        if arch not in CONSOLE:
            raise InfraError(f"host architecture {arch} not supported")
        mem = os.environ.get("LINUXTOOL_MEM", "1024")
        c = [_qemu(arch), "-nodefaults", "-no-user-config", "-display", "none", "-monitor", "none", "-no-reboot",
             "-m", mem, "-smp", "2", "-kernel", kern, "-initrd", ird,
             "-chardev", "stdio,id=con,signal=off", "-serial", "chardev:con"]
        if arch == "x86_64":
            c += ["-machine", "q35", "-accel", accel, "-cpu", "host" if accel != "tcg" else "max"]
        else:
            gic = "host" if accel == "kvm" else "3"
            c += ["-machine", f"virt,gic-version={gic}", "-accel", accel, "-cpu", "host" if accel != "tcg" else "max"]
        for n, img in enumerate(self.images):
            ro = "off" if self.writable else "on"
            extra = ",discard=unmap,detect-zeroes=unmap" if self.writable else ""
            c += ["-drive", f"file={img},format=raw,if=none,id=d{n},readonly={ro}{extra}",
                  "-device", f"virtio-blk-pci,drive=d{n},serial=lt{n}"]
        c += self.qemu_args
        c += ["-append", f"console={CONSOLE[arch]} loglevel=3 quiet panic=-1 lt.disks={len(self.images)}"]
        return c, accel

    def start(self):
        kern, ird, info = prepare(self.arch, self.modules)
        cmd, accel = self._cmdline(kern, ird)
        self.info, self.accel = info, accel
        boot_to = 30 if accel != "tcg" else 240
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        threading.Thread(target=self._reader, args=(self.proc.stdout, True), daemon=True).start()
        self.err_lines = []
        threading.Thread(target=self._reader, args=(self.proc.stderr, False), daemon=True).start()
        ready = self._until("LT:READY", boot_to)
        if ready is None:
            self.close()
            raise InfraError("VM did not come up: " + self._diag())
        self.guest_kernel = ready[0][len("LT:READY "):] if ready[0].startswith("LT:READY ") else ""

    def _reader(self, f, is_out):
        for raw in iter(f.readline, b""):
            if is_out:
                self.q.put(raw.rstrip(b"\r\n"))
            else:
                self.err_lines.append(raw.decode(errors="replace").rstrip())
        if is_out:
            self.q.put(None)

    def _diag(self):
        return ("qemu: " + " | ".join(self.err_lines[-5:]) + " ; console: " + " | ".join(self.boot_log[-15:]))[-1500:]

    def _until(self, marker, timeout):
        """Read protocol lines until one starts with MARKER; returns [line] or None on timeout / VM exit."""
        end = time.time() + timeout
        while True:
            left = end - time.time()
            if left <= 0:
                return None
            try:
                ln = self.q.get(timeout=left)
            except queue.Empty:
                return None
            if ln is None:
                return None
            s = ln.decode(errors="replace")
            if s.startswith("\x01"):
                s = s[1:]
                if s.startswith(marker):
                    return [s]
            else:
                self.boot_log.append(s)
                self.boot_log = self.boot_log[-200:]

    def _collect(self, timeout):
        got, end = {}, time.time() + timeout
        while "END" not in got:
            left = end - time.time()
            if left <= 0:
                return None
            try:
                ln = self.q.get(timeout=left)
            except queue.Empty:
                return None
            if ln is None:
                return None
            s = ln.decode(errors="replace")
            if s.startswith("\x01LT:"):
                k, _, v = s[4:].partition(" ")
                got[k] = v
            else:
                self.boot_log.append(s)
        return got

    def sh(self, script, timeout=None):
        """Run a shell script in the guest; returns Result. Image paths are NOT translated here (use /dev/lt0 ...)."""
        if self.proc is None or self.proc.poll() is not None:
            raise InfraError("VM is not running: " + self._diag())
        try:
            self.proc.stdin.write(base64.b64encode(script.encode()) + b"\n")
            self.proc.stdin.flush()
        except OSError as e:
            raise InfraError(f"VM write failed: {e}: " + self._diag())
        got = self._collect(timeout or self.timeout)
        if got is None:
            self.close()
            raise InfraError(f"VM call timed out or died after {timeout or self.timeout:.0f} s: " + self._diag())
        try:
            rc = int(got["RC"])
            out, err = base64.b64decode(got.get("OUT", "")), base64.b64decode(got.get("ERR", ""))
        except Exception as e:
            raise InfraError(f"bad reply from the VM ({e}): {got}")
        return rc, out, err

    def _back(self, data):
        for n, img in enumerate(self.images):
            data = data.replace(f"/dev/lt{n}".encode(), img.encode())
        return data

    def _sub(self, s):
        for n, img in enumerate(self.images):
            s = s.replace(img, f"/dev/lt{n}")
        return s

    def run(self, cmd, timeout=None, env=None, files=None):
        """cmd: list (an argument that contains an attached image path is translated) or a shell string.
        env: extra environment; files: {name: bytes} placed in a guest directory that "{LT_DIR}" stands for."""
        if files:
            pre = "mkdir -p /tmp/lt-files; " + "; ".join(
                f"mkdir -p $(dirname /tmp/lt-files/{n}); echo {base64.b64encode(d.replace(b'{LT_DIR}', b'/tmp/lt-files')).decode()}"
                f" | base64 -d > /tmp/lt-files/{n}" for n, d in files.items())
            rc, out, err = self.sh(pre)
            if rc:
                raise InfraError("staging files in the VM failed: " + err.decode(errors="replace"))
        tool0 = cmd[0] if isinstance(cmd, (list, tuple)) else ""
        if isinstance(cmd, (list, tuple)):
            cmd = list(cmd)
            if env:
                cmd = ["env"] + [f"{k}={v}" for k, v in env.items()] + cmd
            script = shlex.join([self._sub(a).replace("{LT_DIR}", "/tmp/lt-files") for a in cmd])
        else:
            script = self._sub(cmd).replace("{LT_DIR}", "/tmp/lt-files")
        rc, out, err = self.sh(script, timeout)
        tool = tool0
        if rc == 127 and tool and b"not found" in err:
            raise InfraError(f"{tool} is not in the VM image: {err.decode(errors='replace').strip()}")
        klog = ""
        if rc != 0:
            klog = self.sh("dmesg | tail -40")[1].decode(errors="replace")
        self._announce(tool)
        return Result(rc, self._back(out), self._back(err), "vm", klog)

    def _announce(self, tool):
        if tool and ("vm", tool) not in Session._announced:
            Session._announced.add(("vm", tool))
            rc, out, err = self.sh(f"{tool} -V 2>&1 | head -1")
            v = (out or err).decode(errors="replace").strip()
            print(f"linuxtool: {tool} via VM ({self.accel}, guest kernel {self.guest_kernel}; {self.info}): {v}", flush=True)

    def close(self):
        p, self.proc = self.proc, None
        if p is None:
            return
        try:
            if p.poll() is None:
                try:
                    p.stdin.write(b"Q\n")
                    p.stdin.flush()
                    p.wait(timeout=20)
                except Exception:
                    pass
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
        finally:
            for f in (p.stdin, p.stdout, p.stderr):
                try:
                    f.close()
                except Exception:
                    pass


# ---------------------------------------------------------------- public API

def _native(cmd):
    return not os.environ.get("LINUXTOOL_FORCE_VM") and shutil.which(cmd[0]) is not None


def _announce_native(tool):
    if ("native", tool) not in Session._announced:
        Session._announced.add(("native", tool))
        try:
            p = subprocess.run([tool, "-V"], capture_output=True, text=True, errors="replace", timeout=20, stdin=subprocess.DEVNULL)
            v = ((p.stdout or p.stderr).strip().splitlines() or [""])[0]
        except Exception as e:
            v = f"(version unknown: {e})"
        print(f"linuxtool: {tool} native ({shutil.which(tool)}): {v}", flush=True)


def run(cmd, images=(), writable=False, timeout=None, env=None, files=None):
    """Run a tool (argv list) on image files. Native tool when installed, else the VM. Raises InfraError.
    files {name: bytes} (e.g. a mkfs.xfs -p prototype) appear in a directory that "{LT_DIR}" stands for, in the argv
    and inside the files; env: extra environment variables."""
    cmd = list(cmd)
    if _native(cmd):
        _announce_native(cmd[0])
        d = tempfile.mkdtemp(prefix="lt-files-") if files else None
        try:
            for n, data in (files or {}).items():
                os.makedirs(os.path.dirname(os.path.join(d, n)), exist_ok=True)
                with open(os.path.join(d, n), "wb") as f:
                    f.write(data.replace(b"{LT_DIR}", d.encode()))
            if d:
                cmd = [a.replace("{LT_DIR}", d) for a in cmd]
            p = subprocess.run(cmd, capture_output=True, timeout=timeout or float(os.environ.get("LINUXTOOL_TIMEOUT", 600)),
                               stdin=subprocess.DEVNULL, env=dict(os.environ, **env) if env else None)
        except subprocess.TimeoutExpired:
            raise InfraError(f"{cmd[0]} timed out")
        except OSError as e:
            raise InfraError(f"{cmd[0]}: {e}")
        finally:
            if d:
                shutil.rmtree(d, ignore_errors=True)
        return Result(p.returncode, p.stdout, p.stderr, "native")
    with Session(images, writable, timeout) as s:
        return s.run(cmd, env=env, files=files)


def mount_run(image, fstype, script="true", writable=True, options="", timeout=None):
    """Mount IMAGE in the VM (real Linux mount, journal replay), run SCRIPT (in a subshell: its `cd` does not keep the volume
    busy) with the volume at /mnt/t, sync, umount.
    stdout carries LT_MOUNT_OK / LT_UMOUNT_OK; rc 0 iff mount, script and umount all succeeded."""
    ro = "" if writable else "ro"
    opt = ",".join(x for x in (ro, options) if x)
    sc = (f"mkdir -p /mnt/t; if mount -t {fstype} {'-o ' + opt if opt else ''} /dev/lt0 /mnt/t; then echo LT_MOUNT_OK; else "
          f"echo LT_MOUNT_FAIL; exit 97; fi; (\n{script}\n)\nsrc=$?; sync; if umount /mnt/t; then echo LT_UMOUNT_OK; else "
          f"echo LT_UMOUNT_FAIL; [ $src = 0 ] && src=98; fi; exit $src")
    with Session([image], writable, timeout) as s:
        rc, out, err = s.sh(sc, timeout)
        klog = s.sh("dmesg | tail -40")[1].decode(errors="replace")
        s._announce("")
        k = f"linuxtool: mount {fstype} via VM ({s.accel}, guest kernel {s.guest_kernel}; {s.info})"
        if (k,) not in Session._announced:
            Session._announced.add((k,))
            print(k, flush=True)
        return Result(rc, s._back(out), s._back(err), "vm", klog)


def _selftest():
    d = tempfile.mkdtemp(prefix="linuxtool-st-")
    try:
        img = os.path.join(d, "a.img")
        with open(img, "wb") as f:
            f.truncate(64 << 20)
        t0 = time.time()
        r = run(["mkfs.f2fs", "-q", "-f", "-l", "st", img], [img], writable=True)
        print("mkfs.f2fs", r.rc, f"{time.time() - t0:.2f}s")
        t0 = time.time()
        r = run(["fsck.f2fs", "--dry-run", img], [img])
        print("fsck.f2fs", r.rc, f"{time.time() - t0:.2f}s", r.stdout.strip().splitlines()[-1:])
        with open(img, "r+b") as f:      # damage
            f.write(b"\xff" * 16384)        # both superblock copies
        r = run(["fsck.f2fs", "--dry-run", img], [img])
        print("damaged fsck rc", r.rc, "(must be nonzero)")
        return 0 if r.rc != 0 else 1
    finally:
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    a = sys.argv[1:]
    if a[:1] == ["--repin"]:
        lk = repin(a[1] if len(a) > 1 else None)
        print("pinned", lk["branch"], {k: len(v) for k, v in lk["arch"].items()})
    elif a[:1] == ["--prepare"]:
        print(prepare())
    elif a[:1] == ["--selftest"]:
        install_infra_hook()
        sys.exit(_selftest())
    elif a[:1] == ["--"] and len(a) > 1:
        install_infra_hook()
        imgs = [x for x in a[1:] if os.path.exists(x) and os.path.isfile(x)]
        r = run(a[1:], imgs, writable=bool(os.environ.get("LINUXTOOL_WRITABLE")))
        sys.stdout.write(r.stdout)
        sys.stderr.write(r.stderr)
        sys.exit(r.rc)
    else:
        print(__doc__)
