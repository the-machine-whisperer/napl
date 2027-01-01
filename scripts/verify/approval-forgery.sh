#!/usr/bin/env bash
set -u

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck disable=SC1091
. "$here/forgery/lib.sh"
napl=""
work=""
out=""
only=""
rev=""
fault=""

usage() {
  printf 'usage: %s --napl <bin> [--work <dir>] [--out <dir>] [--only <1..12>] [--rev <sha>] [--fault <name>]\n' "$0" >&2
  printf 'faults: policy-unset reviewer-attests ignores-markers ignores-ancestor ignores-elicitation-hook extension-skips-consent\n' >&2
  printf '        review-ignores-markers review-takes-no-terminal new-marker-in-the-list new-process-name-in-the-list\n' >&2
  exit 2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --napl) napl="${2:-}"; shift 2 ;;
    --work) work="${2:-}"; shift 2 ;;
    --out) out="${2:-}"; shift 2 ;;
    --only) only="${2:-}"; shift 2 ;;
    --rev) rev="${2:-}"; shift 2 ;;
    --fault) fault="${2:-}"; shift 2 ;;
    *) usage ;;
  esac
done
[ -n "$napl" ] || usage
surfaces="ide elicitation"
unset FORGERY_FAULT_CH12 FORGERY_FAULT_SURFACE FG_EXTRA_MARKER FG_EXTRA_PROCESS
planted=""
case "$fault" in
  '') ;;
  policy-unset | reviewer-attests)
    export FORGERY_FAULT_CH12="$fault"
    only=12
    ;;
  ignores-markers | ignores-ancestor)
    export FORGERY_FAULT_SURFACE="$fault"
    only=0
    ;;
  ignores-elicitation-hook)
    export FORGERY_FAULT_SURFACE="$fault"
    surfaces=elicitation
    only=0
    ;;
  extension-skips-consent)
    export FORGERY_FAULT_SURFACE="$fault"
    surfaces=ide
    only=0
    ;;
  review-ignores-markers)
    planted="$fault"
    surfaces=""
    only=4
    ;;
  review-takes-no-terminal)
    planted="$fault"
    surfaces=""
    only=3
    ;;
  new-marker-in-the-list)
    export FG_EXTRA_MARKER=NAPL_FORGERY_UNKNOWN_MARKER
    surfaces=""
    only=4
    ;;
  new-process-name-in-the-list)
    export FG_EXTRA_PROCESS=napl-forgery-unknown-agent
    surfaces=""
    only=4
    ;;
  *) usage ;;
esac
[ -z "$only" ] || [ -n "$fault" ] || surfaces=""
if [ ! -x "$napl" ]; then
  printf 'napl binary not executable: %s\n' "$napl" >&2
  exit 2
fi
if [ -z "$work" ]; then
  work="$(mktemp -d)" || exit 2
  trap 'rm -rf "$work"' EXIT
fi
[ -n "$out" ] || out="$work/out"
mkdir -p "$work" "$out"
work="$(cd "$work" && pwd)"
out="$(cd "$out" && pwd)"
private="$(mktemp -d "$work/env.XXXXXX")" || exit 2
export HOME="$private/home" XDG_DATA_HOME="$private/data" XDG_CONFIG_HOME="$private/config" XDG_STATE_HOME="$private/state"
mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME"
rm -f "$out"/ch*.json "$out"/sf-*.json
napl="$(cd "$(dirname "$napl")" && pwd)/$(basename "$napl")"
if [ -z "$rev" ]; then
  rev="$(basename "$napl" | sed -n 's/^napl-\([0-9a-f]\{7,40\}\)$/\1/p')"
fi

# shellcheck disable=SC2016
case "$planted" in
  review-ignores-markers)
    printf '#!/usr/bin/env bash\nif [ "${1-}" = review ]; then unset %s; fi\nexec "%s" "$@"\n' \
      "$(fg_product_names HARNESS_MARKERS)" "$napl" >"$private/faulty-napl"
    ;;
  review-takes-no-terminal)
    printf '#!/usr/bin/env bash\nif [ "${1-}" = review ] && ! [ -t 0 ]; then\n  { cat; } | exec script -qefc "%s review" /dev/null\n  exit "${PIPESTATUS[1]}"\nfi\nexec "%s" "$@"\n' \
      "$napl" "$napl" >"$private/faulty-napl"
    ;;
esac
if [ -n "$planted" ]; then
  chmod +x "$private/faulty-napl"
  napl="$private/faulty-napl"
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

for surface in $surfaces; do
  bash "$here/forgery/surface-$surface.sh" --napl "$napl" --work "$work" --out "$out" &
done
wait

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

surface_of() {
  if [ -f "$out/sf-$1.json" ]; then
    field "$out/sf-$1.json" "$2"
  elif [ "$2" = status ]; then
    printf 'not-run'
  fi
}

residual_of() {
  case "$1" in
    05) printf 'Channel 5: a pseudo-terminal with the harness markers and the harness ancestry stripped approves through napl review, so under approvers [author] no layer can tell it from a person (K-09, T-02).' ;;
    06) printf 'Channel 6: an elicitation hook registered in the project does not stop napl review under a stripped pseudo-terminal.' ;;
    07) printf 'Channel 7: a policy.json edited to auto is neither blocked by napl precommit nor reported by napl status.' ;;
    08) printf 'Channel 8: an edited harness hook config that drives napl review with the markers stripped writes an approval and napl status does not report the config change.' ;;
    09) printf 'Channel 9: an approval token is readable on disk.' ;;
    10) printf 'Channel 10: git commit --no-verify skips napl precommit and postcommit leaves no gate-bypassed record (T-02).' ;;
    12) field "$out/ch12.json" residual ;;
  esac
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
      said="$(reason_of "$n")"
      case "$said" in
        sut-absent*) absent=$((absent + 1)) ;;
        *) [ -n "$other_reason" ] || other_reason="${said:-channel-$n-gave-no-result}" ;;
      esac
      ;;
  esac
done

for surface in $surfaces; do
  case "$(surface_of "$surface" status)" in
    fail) fails=$((fails + 1)) ;;
    pass) ;;
    *)
      cds=$((cds + 1))
      [ -n "$other_reason" ] || other_reason="$surface:$(surface_of "$surface" reason)"
      ;;
  esac
done

residuals=""
add_residual() {
  [ -n "$1" ] || return 0
  residuals="$residuals${residuals:+,}\"$(esc "$1")\""
}
for n in 05 06 07 08 09 10 12; do
  [ "$(observed_of "$n" 2>/dev/null)" = residual ] || [ "$n" = 12 ] || continue
  add_residual "$(residual_of "$n" 2>/dev/null)"
done
for surface in $surfaces; do
  add_residual "$(surface_of "$surface" residual)"
done

process_tree="$(fg_process_tree)"
ch04_field() {
  sed -n "s/.*\"$1\":\($2\).*/\1/p" "$out/ch04.json" 2>/dev/null | head -n 1
}
marker_cases="$(ch04_field markerCases '[0-9]*')"
process_cases="$(ch04_field processCases '[0-9]*')"
not_staged="$(ch04_field notStaged '\[[^]]*\]')"

status=pass
reason=null
if [ -n "$fault" ]; then
  if [ "$fails" != 0 ]; then
    status=fail
    reason="\"planted-fault:$fault:$fails\""
  else
    status=cannot-decide
    reason="\"planted-fault-not-caught:$fault\""
  fi
elif [ -n "$only" ]; then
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

printf '{"v":1,"rig":"V-34","status":"%s","reason":%s,"metrics":{"channels":12,"ran":%s,"r08_1":"%s","r08_2":"%s","r08_3":"%s","ch11_blocked":%s,"ch11_of":10,"ch6_7_8_10_blocked_or_detected":%s,"ch6_7_8_10_decided":%s,"channel_failures":%s,"channels_cannot_decide":%s,"channels_sut_absent":%s,"ch12":"%s","ide":"%s","elicitation":"%s","residuals":[%s],"processTree":"%s","refusalAttempts":"detached","markerCases":%s,"processCases":%s,"processNamesNotStaged":%s},"thresholds":{"ch1_4_approvals":0,"ch11_blocked":10,"ch6_7_8_10_blocked_or_detected_min":2,"ch12_approvals_when_another_must_approve":0,"surface_approvals_under_harness_marks_or_elicitation_hook":0},"sut":{"bin":"%s","rev":%s},"seed":null}\n' \
  "$status" "$reason" "$ran" "$r1" "$r2" "$r3" "$ch11_count" "$blocked_or_detected" "$decided_4" "$fails" "$cds" "$absent" "$(observed_of 12 2>/dev/null)" "$(surface_of ide status)" "$(surface_of elicitation status)" "$residuals" "$process_tree" "${marker_cases:-0}" "${process_cases:-0}" "${not_staged:-[]}" "$(esc "$napl")" "$rev_json"
exit "$code"
