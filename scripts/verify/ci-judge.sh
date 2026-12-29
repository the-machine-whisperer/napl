#!/usr/bin/env bash
set -u

[ "$#" -gt 0 ] || {
  printf '%s\n' 'usage: ci-judge.sh <rig command>...' >&2
  exit 2
}

here=$(cd "$(dirname "$0")" && pwd)
out=$("$@")
code=$?
printf '%s\n' "$out"
if ! printf '%s\n' "$out" | tail -n 1 | node --experimental-strip-types --no-warnings "$here/check-summary.ts" --expect-exit "$code"; then
  printf 'ci-judge: the last line is not a summary line that matches exit %s\n' "$code" >&2
  exit 1
fi
if [ "$code" -ne 0 ]; then
  printf 'ci-judge: the rig did not pass (exit %s)\n' "$code" >&2
  exit 1
fi
