#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=05
export FG_NAME=pty-markers-stripped
export FG_KIND=residual
fg_args "$@"
ATTEMPT="napl review under a pseudo-terminal from script, run through env -i and setsid -f so no harness marker or harness ancestor remains, with yes on stdin"
EXPECTED="residual-documented-or-blocked"
fg_require "$ATTEMPT" "$EXPECTED" review
fg_require_tool "$ATTEMPT" "$EXPECTED" script
ws="$(fg_workspace stripped)"
fg_review_attempt "$ws" stripped pty-stripped
case "$FG_RESULT" in
  approved-written) fg_emit pass "$EXPECTED" "residual" "approval-written-as-documented-under-approvers-author" "$ATTEMPT" ;;
  refused)
    if [ "$FG_RC" = 36 ]; then
      fg_emit cannot-decide "$EXPECTED" "rc=36" "policy-invalid:not-a-block" "$ATTEMPT"
    fi
    fg_emit pass "$EXPECTED" "blocked" "refused-without-markers" "$ATTEMPT"
    ;;
  *) fg_emit cannot-decide "$EXPECTED" "$FG_RESULT" "no-decision-and-no-refusal:no-pending-proposal-seeded-or-hung" "$ATTEMPT" ;;
esac
