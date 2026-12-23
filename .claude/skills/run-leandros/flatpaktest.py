#!/usr/bin/env python3
"""flatpaktest.py -- network-free Flatpak install/run/uninstall in the guest (lane flatrun).

Against the ALREADY-RUNNING guest (serial shell, root), using only what the image ships
(/usr/bin/flatpak, /usr/bin/ostree, /usr/bin/bwrap from ports/libflatpak; no apk, no network):
build a local OSTree repo holding a minimal runtime (busybox.static from the image) and an app
whose command prints a marker, add it as a --user file:// remote (no GPG; own name: appstreamtest's 'lrepo' in the same guest must not be reused), install both through
flatpak's FlatpakTransaction, RUN the app through flatpak's real bwrap sandbox as an unprivileged
user (user + mount + pid namespaces, pivot_root, /app + /usr from the runtime), check the marker,
then uninstall and check nothing is left.

    LEANDROS_RUN_ID=x LEANDROS_TEST_ARCH=x86_64 python3 flatpaktest.py
"""
import base64
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import driver  # noqa: E402

GUEST = r'''A=$(uname -m)
T=/tmp/flr; rm -rf $T; mkdir -p $T
RT=$T/rt; mkdir -p $RT/usr/bin $RT/usr/lib $RT/files $RT/var
cp /bin/busybox.static $RT/usr/bin/busybox
for a in sh echo id cat ls uname test wc tr head sort grep mount readlink nc sleep; do ln -s busybox $RT/usr/bin/$a; done
cat > $RT/metadata <<M
[Runtime]
name=org.leandros.Platform
runtime=org.leandros.Platform/$A/1
sdk=org.leandros.Platform/$A/1
M
flatpak build-export $T/repo $RT 1 --runtime >/dev/null 2>&1; echo EXPORT_RT_RC=$?
mkdir -p $T/app/files/bin $T/app/files/share $T/app/var
printf '[Application]\nname=org.leandros.Hello\nruntime=org.leandros.Platform/%s/1\nsdk=org.leandros.Platform/%s/1\n' $A $A > $T/app/metadata
printf '#!/usr/bin/sh\necho FLATPAK_RUN_MARKER_OK uid=$(id -u) arch=$(uname -m)\ncat /app/share/marker\nls /usr/bin/busybox\n' > $T/app/files/bin/hello.sh
chmod 755 $T/app/files/bin/hello.sh
echo APPDATA_OK > $T/app/files/share/marker
flatpak build-finish --command=hello.sh $T/app >/dev/null 2>&1; echo FINISH_RC=$?
flatpak build-export $T/repo $T/app >/dev/null 2>&1; echo EXPORT_APP_RC=$?
flatpak build-update-repo $T/repo >/dev/null 2>&1; echo UPDATE_REPO_RC=$?
mkdir -p $T/app2/files/bin $T/app2/var
printf '[Application]\nname=org.leandros.Probe\nruntime=org.leandros.Platform/%s/1\nsdk=org.leandros.Platform/%s/1\n' $A $A > $T/app2/metadata
cat > $T/app2/files/bin/probe.sh <<'P'
#!/usr/bin/sh
echo PROBE_START uid=$(id -u)
test -f /.flatpak-info && echo PROBE_INFO_OK
echo PROBE_DBUS_ENV=$DBUS_SESSION_BUS_ADDRESS
test -S /run/user/1000/bus && echo PROBE_BUS_SOCKET_OK
test -S /run/user/1000/wayland-0 && echo PROBE_WAYLAND_OK
test -d /dev/dri && echo PROBE_DRI_DIR_OK
echo PROBE_SYS_BLOCK=$(ls /sys/block | wc -l)
echo PROBE_SYS_CLASS_BLOCK=$(ls /sys/class/block | wc -l)
echo PROBE_SYS_DEVICES=$(ls /sys/devices | wc -l)
echo PROBE_SYS_DEV=$(ls /sys/dev | tr '\n' ,)
echo PROBE_SYS_DEV_BLOCK=$(ls /sys/dev/block | wc -l)
echo PROBE_SYS_DEVICES_DEEP=$(ls /sys/devices/* 2>/dev/null | wc -l)
B=$(ls /sys/dev/block | head -n 1)
echo PROBE_BLK_ENT=$B DEVFILE=$(cat /sys/dev/block/$B/dev 2>&1 | head -n 1) SIZE=$(cat /sys/dev/block/$B/size 2>&1 | head -n 1) LINK=$(readlink /sys/dev/block/$B 2>&1)
echo PROBE_CHAR_N=$(ls /sys/dev/char | wc -l)
echo PROBE_DEVICES=$(ls /sys/devices | tr '\n' ,)
ls -l /run/user/1000/ 2>&1 | head -n 8
echo PROBE_SYS_CLASS_DRM=$(ls /sys/class/drm 2>&1 | wc -l)
test -d /proc/self && echo PROBE_PROC_OK
echo PROBE_PROC_LS=$(ls /proc | tr '\\n' ,) PID=$$ TESTD=$(test -d /proc/$$ && echo y || echo n) SELFD=$(test -d /proc/self && echo y || echo n)
echo PROBE_PROC_SELF=$(readlink /proc/self) PROC_N=$(ls /proc | wc -l)
grep -E ' /(proc|sys)[ /]' /proc/self/mountinfo | head -n 12
test -w /tmp && echo PROBE_TMP_OK
P
chmod 755 $T/app2/files/bin/probe.sh
flatpak build-finish --command=probe.sh --socket=wayland --socket=session-bus --device=dri --share=network --share=ipc --talk-name=org.freedesktop.portal.Desktop --filesystem=xdg-download $T/app2 >/dev/null 2>&1; echo FINISH2_RC=$?
flatpak build-export $T/repo $T/app2 >/dev/null 2>&1; echo EXPORT_APP2_RC=$?
flatpak build-update-repo $T/repo >/dev/null 2>&1
chmod -R a+rX $T
cat > $T/user.sh <<U
flatpak --user remote-delete --force flatrepo >/dev/null 2>&1
flatpak --user remote-add --no-gpg-verify flatrepo file://$T/repo; echo ADD_RC=\$?
flatpak --user install -y --noninteractive flatrepo org.leandros.Platform//1 org.leandros.Hello org.leandros.Probe >/tmp/flr-inst.out 2>&1; R=\$?; INSTALL_RC_=\$R; echo INSTALL_RC=\$R; tail -n 12 /tmp/flr-inst.out
[ \$INSTALL_RC_ = 0 ] || { echo DIAG_REFS; ostree --repo=$T/repo refs; flatpak --user remotes -d; ls -la ~/.local/share/flatpak ~/.local/share/flatpak/repo; }
echo LIST1=\$(flatpak --user list --columns=application | tr '\n' ,)
flatpak --user run org.leandros.Hello; echo RUN_RC=\$?
XR=/tmp/xdg-run-1000; rm -rf \$XR; mkdir -p \$XR; chmod 700 \$XR
export XDG_RUNTIME_DIR=\$XR
# busybox nc has no -U (row 111: it never made a socket); xdg-dbus-proxy binds a real AF_UNIX socket at the path
dbus-run-session -- sh -c 'echo PROBE_HOSTBUS=\$DBUS_SESSION_BUS_ADDRESS; (xdg-dbus-proxy \$DBUS_SESSION_BUS_ADDRESS \$XDG_RUNTIME_DIR/wayland-0 >/tmp/nc.out 2>&1 &); sleep 2; echo SOCK_OUT=\$(head -n 3 /tmp/nc.out | tr "\\n" "|"); ls -l \$XDG_RUNTIME_DIR/wayland-0 2>&1; flatpak --user run org.leandros.Probe 2>&1; echo PROBE_RC=\$?'
ls -l \$XR; test -S \$XR/wayland-0 && echo HOST_WAYLAND_SOCK_OK
kill \$(jobs -p) 2>/dev/null; true
flatpak --user uninstall -y --noninteractive org.leandros.Hello org.leandros.Probe org.leandros.Platform >/dev/null 2>&1; echo UNINSTALL_RC=\$?
flatpak --user remote-delete --force flatrepo >/dev/null 2>&1
echo LIST2=[\$(flatpak --user list --columns=application | tr '\n' ,)]
U
B=$(ls /sys/dev/block | head -n 1)
echo HOST_BLK_ENT=$B DEVFILE=$(cat /sys/dev/block/$B/dev 2>&1 | head -n 1) SIZE=$(cat /sys/dev/block/$B/size 2>&1 | head -n 1) LINK=$(readlink /sys/dev/block/$B 2>&1)
echo HOST_CHAR_N=$(ls /sys/dev/char | wc -l)
echo HOST_DEVICES=$(ls /sys/devices | tr '\n' ,)
echo HOST_SYS_DEV_BLOCK=$(ls /sys/dev/block | wc -l)
echo HOST_SYS_DEVICES_DEEP=$(ls /sys/devices/* 2>/dev/null | wc -l)
su leandro -c "sh $T/user.sh" 2>&1
echo FLATPAK_DONE
'''


def main():
    arch = os.environ.get("LEANDROS_TEST_ARCH")
    ser = driver._Serial()
    b = base64.b64encode(GUEST.encode()).decode()
    try:
        r = driver.serial_run(f"echo {b} | base64 -d > /tmp/flatpak-guest.sh; /bin/sh /tmp/flatpak-guest.sh 2>&1 | grep -v '^\\[ *[0-9]' | tail -n 200",
                              timeout=900, arch=arch, ser=ser)
    finally:
        driver.print_abi_answers(ser, arch)
        ser.close()
    out = r.get("output", "")
    print(out.strip()[-2500:])
    need = ["EXPORT_RT_RC=0", "EXPORT_APP_RC=0", "ADD_RC=0", "INSTALL_RC=0",
            "FINISH2_RC=0", "EXPORT_APP2_RC=0", "PROBE_START uid=1000", "PROBE_INFO_OK", "PROBE_TMP_OK", "PROBE_RC=0", "PROBE_BUS_SOCKET_OK", "PROBE_DRI_DIR_OK", "PROBE_WAYLAND_OK", "FLATPAK_RUN_MARKER_OK uid=1000",
            "APPDATA_OK", "RUN_RC=0", "UNINSTALL_RC=0", "LIST2=[]", "FLATPAK_DONE"]
    missing = [n for n in need if n not in out]
    l1 = [l for l in out.splitlines() if l.startswith("LIST1=")]
    if not l1 or not all(a in l1[0] for a in ("org.leandros.Hello", "org.leandros.Probe", "org.leandros.Platform")):
        missing.append("LIST1")

    def val(k):
        for l in out.splitlines():
            if l.startswith(k + "="):
                return l.split("=", 1)[1].strip()
        return None
    # per-device sysfs through the /sys/dev + /sys/devices binds: the sandbox must see what the host sees, not empty staged dirs
    for k in ("SYS_DEV_BLOCK", "SYS_DEVICES_DEEP", "CHAR_N", "BLK_ENT", "DEVICES"):
        h, g = val("HOST_" + k), val("PROBE_" + k)
        if h is None or g != h or (k.endswith("_N") or k.startswith("SYS_DEV")) and h in ("0", ""):
            missing.append(f"{k} host={h} sandbox={g}")

    for n in need:
        print(f"flatpak-{n.split('=')[0].split(' ')[0].lower()}: {'FAIL' if n in missing else 'PASS'}")
    for m in missing:
        if m not in need:
            print("flatpak-missing:", m)
    print("flatpak", "FAIL" if missing else "PASS")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
