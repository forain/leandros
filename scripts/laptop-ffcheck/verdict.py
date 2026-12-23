#!/usr/bin/env python3
"""Pass/fail verdict of laptop-ffcheck.sh, from the files it collected.

usage: verdict.py OUTDIR [--no-vaapi] [--no-video]
       verdict.py --self-test

Prints one line, "laptop-ffcheck: PASS" or "laptop-ffcheck: FAIL <reasons>";
exit status 0 or 1.
"""
import os
import re
import sys

SOFTWARE = re.compile(r"softpipe|llvmpipe|swrast|lavapipe|software", re.I)
VAAPI = re.compile(r"VA-API FFmpeg init successful|Got one VAAPI frame", re.I)


def judge(ff, moz, vaapi=True, video=True):
    """The reasons why the check failed; empty when it passed."""
    bad = []
    for l in re.findall(r"^LAPFF-(?:SNAP-ERR|ERR).*", ff, re.M):
        bad.append(l[:120])
    if not re.search(r"^LAPFF-SNAP-DONE \d+ ms", ff, re.M):
        bad.append("Troubleshoot.snapshot() did not finish")
    else:
        m = re.search(r"^LAPFF-FEATURES (.*)", ff, re.M)
        feats = dict(p.split("=", 1) for p in m.group(1).split(",") if "=" in p) if m else {}
        for name in ("HW_COMPOSITING", "WEBRENDER"):
            if feats.get(name) not in ("available", "force_enabled"):
                bad.append(f"{name} is {feats.get(name, 'not reported')}")
        m = re.search(r"^LAPFF-ADAPTER ([^|]*)", ff, re.M)
        adapter = m.group(1).strip() if m else ""
        if not adapter or SOFTWARE.search(adapter):
            bad.append(f"no GPU adapter ({adapter or 'none reported'})")
    if video:
        rows = [dict(re.findall(r"(\w+)=([\d.]+)", l)) for l in re.findall(r"^LAPFF-HWV .*", ff, re.M)]
        rows = [r for r in rows if "total" in r]
        if len(rows) < 2:
            bad.append("no frame counters from the video page")
        else:
            if int(float(rows[-1]["total"])) <= int(float(rows[0]["total"])):
                bad.append("the video shows no new frames")
            if any(r.get("err", "0") != "0" for r in rows):
                bad.append("the video element reports an error")
        if vaapi and not VAAPI.search(moz):
            bad.append("no VA-API decode in the Firefox log")
    return bad


def read(path):
    try:
        with open(path, errors="replace") as f:
            return f.read()
    except OSError:
        return ""


def self_test():
    ff = ("LAPFF-SNAP-START\nLAPFF-HWV 0 t=0.10 total=3 dropped=0 mozDecoded=3 mozParsed=4 err=0\n"
          "LAPFF-HWV 1 t=1.10 total=33 dropped=0 mozDecoded=33 mozParsed=34 err=0\n"
          "LAPFF-SNAP-DONE 812 ms\nLAPFF-FEATURES HW_COMPOSITING=available,WEBRENDER=available\n"
          "LAPFF-ADAPTER Mesa Intel(R) UHD Graphics 620 | wayland | 1/1\nLAPFF-END\n")
    moz = "D/FFmpegVideo FFVPX:   VA-API FFmpeg init successful\n"
    assert judge(ff, moz) == []
    assert judge("", "") != []                                   # nothing collected is a failure
    assert judge(ff, "") == ["no VA-API decode in the Firefox log"]
    assert judge(ff, "", vaapi=False) == []
    assert judge(ff.replace("total=33", "total=3"), moz) == ["the video shows no new frames"]
    assert judge(ff.replace("err=0\nLAPFF-SNAP-DONE", "err=3\nLAPFF-SNAP-DONE"), moz) == [
        "the video element reports an error"]
    assert judge(ff.replace("Mesa Intel(R) UHD Graphics 620", "softpipe"), moz) == ["no GPU adapter (softpipe)"]
    assert judge(ff.replace("WEBRENDER=available", "WEBRENDER=blocklisted"), moz) == ["WEBRENDER is blocklisted"]
    assert judge(ff.replace("LAPFF-SNAP-DONE 812 ms", ""), moz) == ["Troubleshoot.snapshot() did not finish"]
    assert judge(re.sub(r"LAPFF-HWV.*\n", "", ff), "", video=False) == []
    print("verdict self-test: PASS")


def main(argv):
    if argv == ["--self-test"]:
        self_test()
        return 0
    opts = {a for a in argv if a.startswith("--")}
    dirs = [a for a in argv if not a.startswith("--")]
    if len(dirs) != 1 or opts - {"--no-vaapi", "--no-video"}:
        sys.exit(__doc__)
    bad = judge(read(os.path.join(dirs[0], "ff.log")), read(os.path.join(dirs[0], "moz.log")),
                vaapi="--no-vaapi" not in opts, video="--no-video" not in opts)
    print("laptop-ffcheck: " + ("FAIL " + "; ".join(bad) if bad else "PASS"))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
