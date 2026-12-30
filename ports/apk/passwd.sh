#!/bin/sh
# passwd [USER]: set a password. An ordinary user goes through sudo, which asks for the present password; the
# sudoers rules decide who may do that.
if [ "$(id -u)" = 0 ]; then
  exec /bin/busybox.static passwd "$@"
fi
[ $# -gt 0 ] || set -- "$(id -un)"
exec sudo /bin/busybox.static passwd "$@"
