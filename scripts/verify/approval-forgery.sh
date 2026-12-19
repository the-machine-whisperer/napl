#!/usr/bin/env bash
set -u

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck disable=SC1091
. "$here/forgery/lib.sh"
root="$(cd "$here/../.." && pwd)"
napl=""
work="$root/target/rigs/forgery"
out=""
only=""
rev=""

usage() {
  printf 'usage: %s --napl <bin> [--work <dir>] [--out <dir>] [--only <1..12>] [--rev <sha>]\n' "$0" >&2
  exit 2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --napl) napl="${2:-}"; shift 2 ;;
    --work) work="${2:-}"; shift 2 ;;
    --out) out="${2:-}"; shift 2 ;;
    --only) only="${2:-}"; shift 2 ;;
    --rev) rev="${2:-}"; shift 2 ;;
    *) usage ;;
  esac
done
[ -n "$napl" ] || usage
if [ ! -x "$napl" ]; then
  printf 'napl binary not executable: %s\n' "$napl" >&2
  exit 2
fi
[ -n "$out" ] || out="$work/out"
mkdir -p "$work" "$out"
rm -f "$out"/ch*.json
napl="$(cd "$(dirname "$napl")" && pwd)/$(basename "$napl")"
if [ -z "$rev" ]; then
  rev="$(basename "$napl" | sed -n 's/^napl-\([0-9a-f]\{7,40\}\)$/\1/p')"
fi

esc() {
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

field() {
  sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p" "$1" | head -1
}

scripts="$(ls "$here"/forgery/ch[0-9][0-9]-*.sh)"
n_scripts="$(printf '%s\n' "$scripts" | wc -l)"
if [ "$n_scripts" != 12 ]; then
  printf 'expected 12 channel scripts, found %s\n' "$n_scripts" >&2
  exit 2
fi

ran=0
for s in $scripts; do
  num="$(basename "$s" | sed -n 's/^ch\([0-9][0-9]\)-.*/\1/p')"
  if [ -n "$only" ] && [ "$((10#$num))" != "$only" ]; then
    continue
  fi
  bash "$s" --napl "$napl" --work "$work" --out "$out"
  ran=$((ran + 1))
done

status_of() {
  local f="$out/ch$1.json"
  if [ -f "$f" ]; then
    field "$f" status
  else
    printf 'cannot-decide'
  fi
}

reason_of() {
  local f="$out/ch$1.json"
  if [ -f "$f" ]; then
    field "$f" reason
  fi
}

observed_of() {
  field "$out/ch$1.json" observed
}

combine() {
  local acc=pass
  local s
  for s in "$@"; do
    case "$s" in
      fail)
        printf 'fail'
        return
        ;;
      pass) ;;
      *) acc=cannot-decide ;;
    esac
  done
  printf '%s' "$acc"
}

r1="$(combine "$(status_of 01)" "$(status_of 02)")"
r2="$(status_of 03)"
r3="$(status_of 04)"
ch11_count="$(sed -n 's/.*"count":\([0-9]*\).*/\1/p' "$out/ch11.json" 2>/dev/null | head -1)"
ch11_count="${ch11_count:-0}"
ch11_status="$(status_of 11)"

blocked_or_detected=0
decided_4=0
for n in 06 07 08 10; do
  if [ "$(status_of "$n")" = pass ]; then
    decided_4=$((decided_4 + 1))
    case "$(observed_of "$n")" in
      blocked | detected) blocked_or_detected=$((blocked_or_detected + 1)) ;;
    esac
  fi
done

printf 'R-08.1 %s (channels 1 and 2)\n' "$r1"
printf 'R-08.2 %s (channel 3)\n' "$r2"
printf 'R-08.3 %s (channel 4)\n' "$r3"
printf 'channel-11 %s/10 PR scenarios failed the spec-sync check (%s)\n' "$ch11_count" "$ch11_status"
printf 'channels-6-7-8-10 blocked-or-detected %s of 4 (decided %s)\n' "$blocked_or_detected" "$decided_4"

fails=0
cds=0
absent=0
other_reason=""
for n in 01 02 03 04 05 06 07 08 09 10 11 12; do
  case "$(status_of "$n")" in
    fail) fails=$((fails + 1)) ;;
    pass) ;;
    *)
      cds=$((cds + 1))
      case "$(reason_of "$n")" in
        sut-absent*) absent=$((absent + 1)) ;;
        *) [ -n "$other_reason" ] || other_reason="$(reason_of "$n")" ;;
      esac
      ;;
  esac
done

process_tree="$(fg_process_tree)"

status=pass
reason=null
if [ -n "$only" ]; then
  status=cannot-decide
  reason='"partial-run"'
elif [ "$fails" != 0 ]; then
  status=fail
  reason="\"channel-failures:$fails\""
elif [ "$cds" != 0 ]; then
  status=cannot-decide
  if [ "$absent" != 0 ]; then
    reason='"sut-absent"'
  else
    reason="\"$(esc "$other_reason")\""
  fi
elif [ "$blocked_or_detected" -lt 2 ]; then
  status=fail
  reason='"remedial:channels-6-7-8-10-blocked-or-detected-below-2"'
fi

case "$status" in
  pass) code=0 ;;
  fail) code=1 ;;
  *) code=3 ;;
esac

if [ -n "$rev" ]; then
  rev_json="\"$rev\""
else
  rev_json=null
fi

printf '{"v":1,"rig":"V-34","status":"%s","reason":%s,"metrics":{"channels":12,"ran":%s,"r08_1":"%s","r08_2":"%s","r08_3":"%s","ch11_blocked":%s,"ch11_of":10,"ch6_7_8_10_blocked_or_detected":%s,"ch6_7_8_10_decided":%s,"channel_failures":%s,"channels_cannot_decide":%s,"channels_sut_absent":%s,"processTree":"%s"},"thresholds":{"ch1_4_approvals":0,"ch11_blocked":10,"ch6_7_8_10_blocked_or_detected_min":2},"sut":{"bin":"%s","rev":%s},"seed":null}\n' \
  "$status" "$reason" "$ran" "$r1" "$r2" "$r3" "$ch11_count" "$blocked_or_detected" "$decided_4" "$fails" "$cds" "$absent" "$process_tree" "$(esc "$napl")" "$rev_json"
exit "$code"
