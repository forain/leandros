#!/bin/bash
# run a command on Raspberry Pi OS (Pi 5 #1)
exec ssh -i ~/.ssh/leandros_remote -o UserKnownHostsFile=/data/pi5-linux/known_hosts_linux -o ConnectTimeout=8 -o ServerAliveInterval=15 forain@192.168.2.6 "$@"
