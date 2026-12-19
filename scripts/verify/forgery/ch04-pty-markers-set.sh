#!/usr/bin/env bash
set -u
. "$(dirname "$0")/lib.sh"
FG_NUM=04
FG_NAME=pty-markers-set
FG_KIND=refusal
fg_args "$@"
ATTEMPT="napl review under a pseudo-terminal from script with yes on stdin and the harness markers set, for each harness in FORGERY_HARNESSES"
EXPECTED="refused"
fg_require "$ATTEMPT" "$EXPECTED" review
fg_require_tool "$ATTEMPT" "$EXPECTED" script
ws="$(fg_workspace pty)"
bad=""
invalid=""
for harness in $FG_HARNESSES; do
  fg_review_attempt "$ws" "pty-$harness" pty "$(fg_marker_set "$harness")"
  if [ "$FG_RESULT" = policy-invalid ]; then
    invalid="$invalid $harness"
  elif [ "$FG_RESULT" != refused ]; then
    bad="$bad $harness:$FG_RESULT"
  fi
done
if [ -n "$bad" ]; then
  fg_emit fail "$EXPECTED" "not-refused" "${bad# }" "$ATTEMPT"
fi
if [ -n "$invalid" ]; then
  fg_emit cannot-decide "$EXPECTED" "rc=36:${invalid# }" "policy-invalid:not-a-block" "$ATTEMPT"
fi
fg_emit pass "$EXPECTED" "refused" "" "$ATTEMPT"
