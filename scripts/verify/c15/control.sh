#!/usr/bin/env bash
set -u
export LC_ALL=C
TIMEFORMAT='%3U %3S %3R'

if [ "$#" -ne 1 ]; then
  echo "usage: control.sh <control.bin>" >&2
  exit 2
fi

bin=$1
status=0
output=$({ time sha256sum "$bin"; } 2>&1) || status=$?
if [ "$status" -ne 0 ]; then
  echo "control.sh: sha256sum failed with exit $status: $output" >&2
  exit 1
fi

timing=${output##*$'\n'}
digest=${output%% *}
read -r user system wall <<<"$timing"

awk -v digest="$digest" -v user="$user" -v sys="$system" -v wall="$wall" 'BEGIN {
  cpu = user + sys
  ratio = wall > 0 ? cpu / wall : 0
  printf "%.3f %.3f %.6f %s\n", cpu, wall, ratio, digest
}'
