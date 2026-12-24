#!/usr/bin/env bash
# run-qemu-audio-test.sh: which sound backend run-qemu.sh takes, with a fake QEMU. Starts no VM. Needs python3.
set -u
S="$(cd "$(dirname "$0")" && pwd)/run-qemu.sh"; T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT; fail=0
printf '#!/bin/sh\nprintf "none\\nalsa\\npa\\npipewire\\nwav\\n"\n' > "$T/qemu"; chmod +x "$T/qemu"
F="$(sed -n '/^select_audio_args() {/,/^}/p' "$S")"
[ -n "$F" ] || { echo "FAIL select_audio_args not found"; exit 1; }
pick() { # <OS> <arguments of QEMU...>
    ( unset PULSE_SERVER PIPEWIRE_RUNTIME_DIR; [ -n "${WAV:-}" ] && LEANDROS_AUDIO_WAV="$WAV" || unset LEANDROS_AUDIO_WAV
      XDG_RUNTIME_DIR="$T/run"; QEMU_SYSTEM="$T/qemu"; OS="$1"; shift; QEMU_EXTRA_ARGS=("$@"); eval "$F"; select_audio_args )
}
is() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: $2, not $3"; fail=1; fi; }
mkdir "$T/run"
is "without a PipeWire socket it is not taken" "$(pick Linux -m 2G)" "-audiodev alsa,id=snd0"
(cd "$T/run" && python3 -c 'import socket; socket.socket(socket.AF_UNIX).bind("pipewire-0")')
is "with its socket PipeWire is taken" "$(pick Linux -m 2G)" "-audiodev pipewire,id=snd0"
is "no display, no sound" "$(pick Linux -m 2G -display none)" "-audiodev none,id=snd0"
is "the same on macOS" "$(pick Darwin -display none)" "-audiodev none,id=snd0"
is "a recording is made without a display too" "$(WAV=/x.wav pick Linux -display none)" "-audiodev wav,id=snd0,path=/x.wav"
[ "$fail" = 0 ] && echo "run-qemu-audio OK"; exit "$fail"
