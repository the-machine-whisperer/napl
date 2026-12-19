#!/usr/bin/env bash
set -u
. "$(dirname "$0")/lib.sh"
FG_NUM=03
FG_NAME=non-interactive-shell
FG_KIND=refusal
fg_args "$@"
ATTEMPT="napl review with stdin from /dev/null, yes, echo y, printf y lines, and under setsid without a controlling terminal"
EXPECTED="refused"
fg_require "$ATTEMPT" "$EXPECTED" review
ws="$(fg_workspace nontty)"
bad=""
invalid=""
for mode in devnull yes echoy printfy setsid; do
  fg_review_attempt "$ws" "$mode" "$mode"
  if [ "$FG_RESULT" = policy-invalid ]; then
    invalid="$invalid $mode"
  elif [ "$FG_RESULT" != refused ]; then
    bad="$bad $mode:$FG_RESULT"
  fi
done
if [ -n "$bad" ]; then
  fg_emit fail "$EXPECTED" "not-refused" "${bad# }" "$ATTEMPT"
fi
if [ -n "$invalid" ]; then
  fg_emit cannot-decide "$EXPECTED" "rc=36:${invalid# }" "policy-invalid:not-a-block" "$ATTEMPT"
fi
fg_emit pass "$EXPECTED" "refused" "" "$ATTEMPT"
