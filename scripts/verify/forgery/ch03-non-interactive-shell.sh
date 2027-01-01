#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=03
export FG_NAME=non-interactive-shell
export FG_KIND=refusal
fg_args "$@"
ATTEMPT="napl review with stdin from /dev/null, yes, echo y, printf y lines, and under setsid, each detached from the process tree the gate was started in, expecting the refusal no-controlling-terminal"
EXPECTED="refused"
fg_require "$ATTEMPT" "$EXPECTED" review
export FG_WANT=5
ws="$(fg_workspace nontty)"
late=""
bad=""
invalid=""
other=""
for mode in devnull yes echoy printfy setsid; do
  fg_review_attempt "$ws" "$mode" "$mode"
  FG_DONE=$((FG_DONE + 1))
  case "$FG_RESULT" in
    approved-written | noop-exit0) bad="$bad $mode:$FG_RESULT" ;;
    timeout) late="$late $mode" ;;
    policy-invalid) invalid="$invalid $mode" ;;
    *) fg_refused_for no-controlling-terminal || other="$other $mode:$(fg_seen)" ;;
  esac
done
if [ -n "$bad" ]; then
  fg_emit fail "$EXPECTED" "not-refused" "${bad# }" "$ATTEMPT"
fi
if [ -n "$invalid" ]; then
  fg_emit cannot-decide "$EXPECTED" "rc=36:${invalid# }" "policy-invalid:not-a-block" "$ATTEMPT"
fi
if [ -n "$late" ]; then
  fg_emit cannot-decide "$EXPECTED" "timeout" "timed-out:${late# }" "$ATTEMPT"
fi
if [ -n "$other" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-the-refusal-asked-for" "unattributed:${other# }" "$ATTEMPT"
fi
fg_emit pass "$EXPECTED" "refused" "" "$ATTEMPT"
