#!/bin/bash
# run a command on Raspberry Pi OS (Pi 5 #1)
exec ssh -i ~/.ssh/leandros_remote -o UserKnownHostsFile="${PI_LINUX_DIR:-/data/pi5-linux}"/known_hosts_linux -o ConnectTimeout=8 -o ServerAliveInterval=15 "${PI_LINUX_USER:-$USER}@${LEANDROS_PI_HOST:?set LEANDROS_PI_HOST to the address of the Pi}" "$@"
