#!/usr/bin/env python3
"""Strict root-image inputs and a comparable file list (LEANDROS_IMAGE_STRICT=1).

mkfs-f2fs-populated.py takes most of its inputs behind `if os.path.exists(p)`,
so an absent one leaves its file out of the image without an error. That is fine
for a partial checkout and wrong for a machine whose images are tested: a suite
then passes, or is skipped, because its program is not there.

With LEANDROS_IMAGE_STRICT=1 the packer
  * records every existence check it makes, and before it writes the image fails
    and names each absent input that scripts/image-absent-ok.txt does not accept;
  * writes <image>.files, one line per file (sha256, mode, uid, gid, size, path).

Compare the lists of two machines:  scripts/imgmanifest.py diff A.files B.files
(exit 0: identical; 3: only contents differ; 1: files or their modes differ).

LEANDROS_IMAGE_ABSENT_OK=<file> names a second list like scripts/image-absent-ok.txt (a release image: the
inputs it leaves out on purpose). An input on this list counts as absent also when the machine has it, so the
image of a developer's machine has the same files as the one of a public checkout.

Without LEANDROS_IMAGE_STRICT nothing here runs.
"""
import fnmatch
import hashlib
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
TREE = os.path.dirname(HERE)
ACCEPT = os.path.join(HERE, "image-absent-ok.txt")

# Helpers that try several places and hand the result back to a caller that
# checks it again: an absent candidate there means nothing.
SEARCHES = {"sibling_dir", "session_data", "_find_cosmic_epoch"}
# The freshness check looks for a Cargo.toml above every program; it takes no input for the image.
NOT_INPUTS = {"stale_check.py"}


def enabled():
    return os.environ.get("LEANDROS_IMAGE_STRICT", "0") not in ("", "0")


def tokens(path):
    """The path with its machine-specific root replaced ($ART, $TREE, $SIB)."""
    art = os.environ.get("LEANDROS_ARTIFACTS") or "~/code/leandros-artifacts"
    for tok, root in (("$ART", os.path.abspath(os.path.expanduser(art))),
                      ("$ART", os.path.expanduser("~/code/leandros-artifacts")),
                      ("$TREE", TREE), ("$SIB", os.path.dirname(TREE))):
        if path == root or path.startswith(root + "/"):
            return tok + path[len(root):]
    return path


def load_accept(arch, path=ACCEPT):
    """[(pattern, reason)] for this arch; every line needs a reason."""
    out = []
    with open(path) as f:
        for no, line in enumerate(f, 1):
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            head, sep, reason = line.partition(" -- ")
            fields = head.split()
            if not sep or not reason.strip() or len(fields) != 2 or fields[0] not in ("*", "x86_64", "aarch64"):
                raise SystemExit(f"{path}:{no}: want '<*|x86_64|aarch64> <path pattern> -- <reason>'")
            if fields[0] in ("*", arch):
                out.append((fields[1], reason.strip()))
    return out


class Recorder:
    """Records the existence checks made by the packer's own files."""

    def __init__(self, arch, out_file, accept=None):
        self.arch, self.out = arch, os.path.abspath(out_file)
        self.accept = load_accept(arch) if accept is None else accept
        # A release leaves inputs out on purpose (what may not be passed on): its own list, same format.
        extra = os.environ.get("LEANDROS_IMAGE_ABSENT_OK")
        self.leave_out = load_accept(arch, extra) if accept is None and extra else []
        self.accept = self.accept + self.leave_out
        self.absent = {}
        self._exists = os.path.exists
        for name in ("exists", "isfile", "isdir"):
            setattr(os.path, name, self._wrap(getattr(os.path, name)))

    def _wrap(self, real):
        def check(p):
            found = real(p)
            if (not found or self.leave_out) and isinstance(p, (str, os.PathLike)):
                fr = sys._getframe(1)
                code = fr.f_code
                src = os.path.basename(code.co_filename)
                if os.path.dirname(os.path.abspath(code.co_filename)) == HERE and src not in NOT_INPUTS:
                    if found and self._listed(p, self.leave_out):
                        found = False
                    if not found and code.co_name not in SEARCHES:
                        self.absent.setdefault(os.path.abspath(p), f"{src}:{fr.f_lineno}")
            return found
        return check

    @staticmethod
    def _listed(p, entries):
        t = tokens(os.path.abspath(p))
        return any(fnmatch.fnmatchcase(t, pat) for pat, _why in entries)

    def missing(self):
        """[(path, where)] absent now, not accepted."""
        out = []
        for p, where in self.absent.items():
            if p.startswith(self.out) or self._exists(p):
                continue
            if not self._listed(p, self.accept):
                out.append((p, where))
        return out

    def check(self):
        bad = self.missing()
        if bad:
            lines = "\n".join(f"  ABSENT  {p}  ({where})" for p, where in bad)
            raise SystemExit(f"ERROR: LEANDROS_IMAGE_STRICT=1: {len(bad)} image input(s) absent:\n{lines}\n"
                             "  Provide them, or accept an input that no machine has in scripts/image-absent-ok.txt.")
        print(f"strict image inputs: complete ({len(self.absent)} absent paths checked)")


def write_list(pop, dir_nodes, dir_owner, dest):
    """Write the image's file list: sorted, one tab-separated line per name."""
    sums, lines = {}, []
    for pino, name, nid, _dt in pop.entries:
        f = pop.files[nid]
        if nid not in sums:
            src, h = f["path"], hashlib.sha256()
            if isinstance(src, (bytes, bytearray)):
                h.update(src)
                sums[nid] = (h.hexdigest(), len(src))
            else:
                n = 0
                with open(src, "rb") as fh:
                    while chunk := fh.read(1 << 20):
                        h.update(chunk)
                        n += len(chunk)
                sums[nid] = (h.hexdigest(), n)
        sha, size = sums[nid]
        path = dir_nodes[pino].rstrip("/") + "/" + name.decode()
        lines.append((path, f"{sha}\t{f['mode']:06o}\t{f['uid']}\t{f['gid']}\t{size}\t{path}"))
    for ino, path in dir_nodes.items():
        mode, uid, gid = dir_owner.get(ino, (0o040755, 0, 0))
        lines.append((path, f"-\t{mode:06o}\t{uid}\t{gid}\t-\t{path}"))
    with open(dest, "w") as fh:
        fh.writelines(line + "\n" for _p, line in sorted(lines))
    print(f"file list: {dest} ({len(lines)} entries)")


def read_list(path):
    out = {}
    with open(path) as f:
        for line in f:
            sha, mode, uid, gid, size, name = line.rstrip("\n").split("\t", 5)
            out[name] = (sha, (mode, uid, gid), size)
    return out


def diff(a_path, b_path, out=sys.stdout):
    a, b = read_list(a_path), read_list(b_path)
    only_a, only_b = sorted(a.keys() - b.keys()), sorted(b.keys() - a.keys())
    both = sorted(a.keys() & b.keys())
    meta = [p for p in both if a[p][1] != b[p][1]]
    content = [p for p in both if a[p][0] != b[p][0]]
    for p in only_a:
        print(f"only-first\t{p}", file=out)
    for p in only_b:
        print(f"only-second\t{p}", file=out)
    for p in meta:
        print(f"mode/owner\t{p}\t{':'.join(a[p][1])}\t{':'.join(b[p][1])}", file=out)
    for p in content:
        print(f"content\t{p}\t{a[p][2]}\t{b[p][2]}", file=out)
    print(f"{len(a)} and {len(b)} entries: {len(only_a)} only in the first, {len(only_b)} only in the second, "
          f"{len(meta)} mode/owner, {len(content)} content differences", file=out)
    return 1 if only_a or only_b or meta else 3 if content else 0


if __name__ == "__main__":
    if len(sys.argv) != 4 or sys.argv[1] != "diff":
        sys.exit("usage: imgmanifest.py diff <first.files> <second.files>")
    sys.exit(diff(sys.argv[2], sys.argv[3]))
