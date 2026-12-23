#!/usr/bin/env python3
"""Remove the copies of m5-session-ship that builds of variant trees left behind (until 2026-12 every tree had its copy beside
the shared one, and nobody removed it; now it is <tree>/.m5-ship, scripts/m5-ship-dir.sh).

  m5-ship-clean.py [--trees DIR]... [--remove]

Without --remove it only lists. Taken are only the copies of module test variants, m5-session-ship-<tree>-<tag>var-<arch>-<pid>
(perhaps with -<checksum of the path> behind it), and of those only the ones for which all of this holds:
  * no directory <tree>-<tag>var-<arch>-<pid> is in a folder where trees are: beside this checkout, beside every worktree of
    this repository, and --trees DIR with everything up to three levels below it (for the job folders of a farm worker)
  * the process <pid> that made the variant is gone, and no process has the copy or its tree in its command line,
    environment, working directory or open files, as far as this user may read them
  * nothing in the copy changed for a day (--hours N)
What an interrupted --remove left half removed goes too. The shared m5-session-ship and all other names are never touched. Run it as the user the builds run as.
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
NAME = re.compile(r"m5-session-ship-((?:.*-)?[a-z0-9]+var-(?:x86_64|aarch64)-(\d+))(?:-\d+)?")

# what main() renames a copy to before it removes it: .removing-<pid>-<name of a variant's copy>
HALF = re.compile(r"\.removing-(\d+)-" + NAME.pattern)


def trees_below(d, depth):
    """The names of all directories in d and `depth` levels below it."""
    out = set()
    try:
        ents = [e for e in os.scandir(d) if e.is_dir(follow_symlinks=False)]
    except OSError:
        return out
    for e in ents:
        out.add(e.name)
        # not into source trees: a variant is beside one, never in it
        if depth and not os.path.exists(os.path.join(e.path, "Cargo.toml")):
            out |= trees_below(e.path, depth - 1)
    return out


def worktree_parents():
    r = subprocess.run(["git", "-C", HERE, "worktree", "list", "--porcelain"], capture_output=True, text=True, errors="replace")
    ps = {os.path.dirname(l[len("worktree "):]) for l in r.stdout.splitlines() if l.startswith("worktree ")}
    return ps | {os.path.dirname(os.path.dirname(HERE))}


def in_use():
    """Text of everything the running processes name (Linux: /proc, else the command lines from ps)."""
    if not os.path.isdir("/proc/self"):
        return subprocess.run(["ps", "-axwwE", "-o", "command="], capture_output=True, text=True, errors="replace").stdout
    out = []
    for p in filter(str.isdigit, os.listdir("/proc")):
        if int(p) == os.getpid():
            continue
        for f in ("cmdline", "environ"):
            try:
                out.append(open("/proc/%s/%s" % (p, f), "rb").read().decode("utf-8", "replace"))
            except OSError:
                pass
        try:
            links = ["cwd"] + ["fd/" + n for n in os.listdir("/proc/%s/fd" % p)]
        except OSError:
            links = ["cwd"]
        for l in links:
            try:
                out.append(os.readlink("/proc/%s/%s" % (p, l)))
            except OSError:
                pass
    return "\0".join(out)


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except (PermissionError, OverflowError):
        return True
    return True


def look(d):
    """(bytes on disk, newest change) of a copy."""
    size, newest = 0, os.lstat(d).st_ctime
    for r, ds, fs in os.walk(d):
        for n in ds + fs:
            s = os.lstat(os.path.join(r, n))
            newest = max(newest, s.st_ctime)
            size += s.st_blocks * 512
    return size, newest


def main(argv):
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--trees", action="append", default=[], metavar="DIR"); a.add_argument("--remove", action="store_true")
    a.add_argument("--hours", type=float, default=24)
    a.add_argument("--artifacts", default=os.environ.get("LEANDROS_ARTIFACTS") or os.path.expanduser("~/code/leandros-artifacts"))
    a.add_argument("--quiet", action="store_true", help="only the sums")
    o = a.parse_args(argv)
    for d in o.trees:
        if not os.path.isdir(d):
            a.error("--trees %s: no such directory" % d)
    here = set()
    for d in worktree_parents():
        here |= trees_below(d, 0)
    for d in o.trees:
        here |= trees_below(d, 3)
    used = in_use()
    sums, freed, bad = {}, 0, 0
    for n in sorted(os.listdir(o.artifacts)):
        p = os.path.join(o.artifacts, n)
        if (m := HALF.fullmatch(n)) and not alive(int(m[1])) and os.path.isdir(p) and not os.path.islink(p):
            size, _ = look(p)
            if o.remove:
                shutil.rmtree(p, ignore_errors=True)
            c = sums.setdefault("half removed before", [0, 0]); c[0] += 1; c[1] += size
            continue
        if not n.startswith("m5-session-ship") or os.path.islink(p) or not os.path.isdir(p):
            continue
        m = NAME.fullmatch(n)
        try:
            size, newest = look(p)
        except FileNotFoundError:
            continue
        if n == "m5-session-ship":
            why = "the shared one"
        elif not m:
            why = "not a variant's"
        elif m[1] in here or n[len("m5-session-ship-"):] in here:
            why = "its tree is there"
        elif alive(int(m[2])):
            why = "a process has its number"
        elif m[1] in used:
            why = "in use"
        elif time.time() - newest < o.hours * 3600:
            why = "changed lately"
        else:
            why = "REMOVED" if o.remove else "WOULD REMOVE"
            if o.remove:
                # out of the way first: a build that asks for this name now gets a new copy and no half one
                q = os.path.join(o.artifacts, ".removing-%d-%s" % (os.getpid(), n))
                try:
                    os.rename(p, q)
                    shutil.rmtree(q)
                except OSError as e:
                    print("cannot remove %s: %s" % (n, e))
                    why, bad = "NOT REMOVED", 1
            if not o.quiet:
                print("%-12s %6.1f MB  %s  %s" % (why, size / 1e6, time.strftime("%Y-%m-%d", time.localtime(newest)), n))
        c = sums.setdefault(why, [0, 0]); c[0] += 1; c[1] += size
    print()
    for why, (k, size) in sorted(sums.items(), key=lambda x: -x[1][1]):
        print("%5d  %7.2f GB  %s" % (k, size / 1e9, why))
    if not o.remove:
        print("(dry run; --remove removes the ones listed)")
    return bad


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
