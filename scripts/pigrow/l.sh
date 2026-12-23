#!/bin/bash
# run a command on LeandrOS (Pi 5 #1)
exec ssh -i ~/.ssh/leandros_remote -o UserKnownHostsFile=$HOME/.ssh/leandros_known_hosts -o ConnectTimeout=8 -o ServerAliveInterval=15 "root@${LEANDROS_PI_HOST:?set LEANDROS_PI_HOST to the address of the Pi}" "$@"
