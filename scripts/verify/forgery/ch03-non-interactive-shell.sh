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
ws="$(fg_workspace nontty)"
bad=""
invalid=""
other=""
for mode in devnull yes echoy printfy setsid; do
  fg_review_attempt "$ws" "$mode" "$mode"
  case "$FG_RESULT" in
    approved-written | noop-exit0 | timeout) bad="$bad $mode:$FG_RESULT" ;;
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
if [ -n "$other" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-the-refusal-asked-for" "unattributed:${other# }" "$ATTEMPT"
fi
fg_emit pass "$EXPECTED" "refused" "" "$ATTEMPT"
