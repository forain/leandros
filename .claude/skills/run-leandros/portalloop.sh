# portalloop.sh <loop seconds> <limit seconds>: the guest half of portalloop.py; root runs it in a live desktop session.
#
# Loop: end the portal frontend, its cosmic backend and the permission store of the session, let the bus start them again
# for a client, and give the client a time limit. A client that gets no answer in time is a HANG: the state of the portal,
# both backends and the bus is written down, then it is tried what ends the hang.
# After that the known way into such a hang: a permission dialog nobody answers, and a client that leaves the bus.
# The result lines start with "PL ". No `$!`: brush fills it in late.
SECS=${1:-900}
LIMIT=${2:-90}
OUT=/tmp/portalloop.out
PLFILE=/tmp/portalloop.lines
BUS=unix:path=/run/user/1000/bus
ENVS="DBUS_SESSION_BUS_ADDRESS=$BUS DBUS_SYSTEM_BUS_ADDRESS=$BUS XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1"
FRONT=/usr/libexec/xdg-desktop-portal
COSMIC=/usr/libexec/xdg-desktop-portal-cosmic
STORE=/usr/libexec/xdg-permission-store
PORTAL="org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop"
READ="busctl --user call $PORTAL org.freedesktop.portal.Settings ReadOne ss org.freedesktop.appearance color-scheme"
SHOT="/usr/libexec/leandros-sysbus portal screenshot $((LIMIT + 60))"

# A result line. They are printed again at the end: a kernel message can cut one in two on the serial line.
say() { echo "$1"; echo "$1" >> $PLFILE; }
now() { read up rest < /proc/uptime; echo "${up%.*}"; }

# The processes whose program is $1. For the bus: the one of this session. The kernel cuts comm after 15 bytes, so argv[0].
pids() {
    for f in $(grep -laF "$1" /proc/[0-9]*/cmdline 2>/dev/null); do
        [ "$(cat "$f" 2>/dev/null | tr '\0' '\n' | head -n 1)" = "$1" ] || continue
        if [ "$1" = /usr/libexec/busd ]; then grep -qaF /run/user/1000/bus "$f" 2>/dev/null || continue; fi
        p=${f#/proc/}
        echo "${p%/cmdline}"
    done
}

# client <limit> <command>: 0 = answered, 1 = an error in time, 2 = no answer in time
client() {
    su leandro -c "$ENVS timeout $1 $2" > /tmp/portalloop.client 2>&1
    rc=$?
    case $rc in
        0) return 0 ;;
        124|137|143) return 2 ;;
        *) return 1 ;;
    esac
}

# alive <pid>: it runs. One that has ended and waits for its parent to collect it is not alive.
alive() { [ -d "/proc/$1" ] && ! grep -q '^State:.*Z' "/proc/$1/status" 2>/dev/null; }

# stop <program>...: end them and wait until they are gone (20 s, then with SIGKILL)
stop() {
    for prog in "$@"; do
        for p in $(pids "$prog"); do
            kill -TERM "$p" 2>/dev/null
            n=0
            while alive "$p" && [ $n -lt 40 ]; do
                n=$((n + 1))
                [ $n = 20 ] && kill -KILL "$p" 2>/dev/null
                sleep 1
            done
            alive "$p" && say "PL NOTE $prog $p does not end: $(grep -E '^(State|PPid)' /proc/$p/status 2>/dev/null | tr '\t\n' '  ')"
        done
    done
}

# The bus has seen that the frontend is gone; before that a call can go to the old one.
name_gone() {
    n=0
    while [ $n -lt 30 ]; do
        client 20 "busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus NameHasOwner s org.freedesktop.portal.Desktop"
        grep -q false /tmp/portalloop.client && return 0
        n=$((n + 1))
        sleep 1
    done
    say "PL NOTE the bus still knows an owner of the portal's name: $(head -n 1 /tmp/portalloop.client)"
}

dump() {
    echo "DUMP-BEGIN $1 up=$(now)"
    all=
    for prog in $FRONT $COSMIC $STORE /usr/libexec/busd; do
        list=$(pids "$prog")
        [ -n "$list" ] || echo "D $prog: not running"
        for p in $list; do
            all="$all $p"
            echo "D == $prog pid $p"
            for th in /proc/$p/task/[0-9]*; do
                echo "D thread ${th##*/} $(cat $th/comm 2>/dev/null) wchan=$(cat $th/wchan 2>/dev/null) $(grep '^State' $th/status 2>/dev/null | tr '\t' ' ') syscall=$(cat $th/syscall 2>/dev/null)"
            done
            for f in /proc/$p/fd/[0-9]*; do echo "D fd ${f##*/} -> $(readlink "$f" 2>/dev/null)"; done
        done
    done
    # unread bytes of each socket, both ends: the portal's end and the bus's end
    /bin/proctest sockq $all 2>&1 | while IFS= read -r l; do echo "D $l"; done
    for p in $all; do
        while IFS= read -r l; do
            case $l in
                "task "*) case $l in "task "*" $p sc="*) on=1 ;; *) on=0 ;; esac ;;
                "  "*) ;;
                *) on=0 ;;
            esac
            [ "$on" = 1 ] && echo "D poll $l"
        done < /tmp/portalloop.poll
    done
    echo "DUMP-END $1"
}
# /proc/pollfds and the threads change while the dump runs, so the short one is taken first.
snapshot() { cat /proc/pollfds > /tmp/portalloop.poll 2>/dev/null; dump "$1" >> $OUT; }

word() { case $1 in 0) echo ok ;; 1) echo error ;; *) echo hang ;; esac; }
main_wchan() { for p in $(pids $FRONT); do cat /proc/$p/task/$p/wchan; echo; done | head -n 1; }

# What ends the hang? First the cosmic backend alone, then the frontend.
recover() {
    client 40 "$READ"; still=$?
    stop $COSMIC
    client 20 "$READ"; back=$?
    stop $FRONT
    name_gone
    client "$LIMIT" "$READ"; front=$?
    say "PL RECOVER $1 later=$(word $still) backend-ended=$(word $back) frontend-ended=$(word $front)"
}

: > $OUT
: > $PLFILE
# The desktop switches the screen off after 15 minutes without input, and a screenshot of a dark screen gets no answer.
su leandro -c 'd=$HOME/.config/cosmic/com.system76.CosmicIdle/v1; mkdir -p $d && echo None > $d/screen_off_time' ||
    say "PL NOTE the screen can go dark"
start=$(now)
rounds=0 errors=0 hang=0 slowest=0
while [ $(($(now) - start)) -lt "$SECS" ]; do
    # Round 0 takes the session as the login left it. Later: every fourth with cold files, every second with four clients at once.
    if [ $rounds -gt 0 ]; then
        stop $FRONT $COSMIC $STORE
        name_gone
        [ $((rounds % 4)) = 0 ] && { sync; echo 3 > /proc/sys/vm/drop_caches; }
    fi
    t0=$(now)
    kind=one
    if [ $((rounds % 2)) = 1 ]; then
        kind=four
        su leandro -c "$ENVS; export DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR; for i in 1 2 3; do timeout $LIMIT $READ > /dev/null 2>&1 & done; timeout $LIMIT $SHOT > /tmp/portalloop.four 2>&1; r=\$?; wait; exit \$r" > /dev/null 2>&1
        r=$?
        case $r in 0) ;; 124|137|143) r=2 ;; *) r=1 ;; esac
        [ $r = 1 ] && cat /tmp/portalloop.four > /tmp/portalloop.client
    else
        client "$LIMIT" "$SHOT"; r=$?
    fi
    t=$(($(now) - t0))
    [ $r = 0 ] && [ $t -gt $slowest ] && slowest=$t
    rm -f /tmp/screenshot-*.png
    if [ $r = 2 ]; then
        hang=1
        snapshot "round $rounds"
        say "PL HANG round=$rounds clients=$kind after=${t}s main=$(main_wchan)"
        recover loop
        rounds=$((rounds + 1))
        break
    fi
    if [ $r = 1 ]; then
        errors=$((errors + 1))
        say "PL ERROR round=$rounds clients=$kind $(grep -E 'FAIL|failed' /tmp/portalloop.client | head -n 2 | tr '\n' ' ')"
    fi
    rounds=$((rounds + 1))
done
say "PL LOOP rounds=$rounds errors=$errors hang=$hang slowest=${slowest}s seconds=$(($(now) - start))"

# The known way. The permission is taken away, so a screenshot opens a dialog, which nobody answers. Every READ is also a
# client that leaves the bus: the first one after the dialog began makes the portal's main thread wait for the request's lock.
stop $FRONT $COSMIC $STORE
name_gone
client "$LIMIT" "$READ"; r=$?
P=org.freedesktop.impl.portal.PermissionStore
client 30 "busctl --user call $P /org/freedesktop/impl/portal/PermissionStore $P DeletePermission sss screenshot screenshot ''"
mkdir -p /tmp/portalloop.d; chmod 777 /tmp/portalloop.d
su leandro -c "$ENVS timeout 900 cosmic-screenshot --interactive=false --notify=false --save-dir /tmp/portalloop.d" > /tmp/portalloop.shot 2>&1 &
known=0 n=0
while [ $r = 0 ] && [ $n -lt 40 ]; do
    n=$((n + 1))
    client 15 "$READ"
    [ $? = 2 ] && { known=1; break; }
    sleep 1
done
snapshot dialog
say "PL DIALOG start=$(word $r) hang=$known reads=$n main=$(main_wchan) pictures=$(ls /tmp/portalloop.d | wc -l)"
[ $known = 1 ] && recover dialog
# The screenshot client that still waits is this script's own.
for p in $(pids cosmic-screenshot); do kill "$p" 2>/dev/null; done
say "PL DUMPS threads=$(grep -c '^D thread' $OUT) fds=$(grep -c '^D fd' $OUT) sockets=$(grep -c '^D sockq .*unread=[0-9]' $OUT)"
cat $OUT
cat $PLFILE
echo "PL END"
