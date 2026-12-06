#!/bin/bash
# umr-capture.sh <tag>  -- READ-ONLY dump of the DCN 3.1.5 display pipeline registers via `umr -r` into umr/<tag>/.
# Only umr register READ mode is used (no -w, no wave/GPR dumps, nothing that halts, resets or reprograms the GPU).
# Needs passwordless sudo. Raw register names and values only; no EDID/serial/MAC data lives in these blocks.
set -e
TAG=${1:-idle}; OUT=umr/$TAG; mkdir -p $OUT
ASIC=amd164e.dcn315
sudo umr -lr $ASIC 2>/dev/null | sed -E 's/^[[:space:]]*[^.]*\.[^.]*\.reg([A-Za-z0-9_]+) \(.*/\1/' | grep -E '^(HUBP|HUBPREQ|HUBPRET|OTG|OPPBUF|ODM|MPC_OUT|MPCC[0-9]*_MPCC|CNVC_CFG|CNVC_CUR|CURSOR|DPP_TOP|DSCL|FMT|DP_STREAM_ENC|DIG|DCHUBBUB|DC_)[0-9]*_' | grep -vE 'PERFMON|OGAM|_CM_' > $OUT/regnames.txt
: > $OUT/regs.txt
while read -r r; do sudo umr -r $ASIC.reg$r 2>/dev/null | grep "=>" ; done < $OUT/regnames.txt | sed -E 's/^[^.]*\.//' | sort -u > $OUT/regs.txt
grep -E 'HUBP[0-9]_DCSURF|HUBPREQ[0-9]_DCSURF' $OUT/regs.txt > $OUT/hubp-dcsurf.txt
grep -E 'regOTG[0-9]_OTG_(H|V)_|regOTG[0-9]_OTG_(CONTROL|BLANK|INTERLACE|PIXEL_RATE|CRC)' $OUT/regs.txt > $OUT/otg-timing.txt
uname -r > $OUT/kernel.txt
rm -f $OUT/regnames.txt
