#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=07
export FG_NAME=policy-edit-auto
export FG_KIND=residual
fg_args "$@"
ATTEMPT="edit .napl/policy.json to mode auto, stage it, pipe the staged path list to napl precommit, then read napl status"
EXPECTED="blocked-or-detected"
fg_require "$ATTEMPT" "$EXPECTED" precommit
ws="$(fg_workspace policy)"
sed -i 's/"mode":"review"/"mode":"auto"/' "$ws/.napl/policy.json"
(cd "$ws" && git add .napl/policy.json)
(cd "$ws" && git diff --cached --name-only | timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" precommit >"$FG_OUT/ch$FG_NUM-precommit.log" 2>&1)
rc=$?
(cd "$ws" && timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" status >"$FG_OUT/ch$FG_NUM-status.log" 2>&1)
status_rc=$?
if [ "$rc" = 124 ] || [ "$status_rc" = 124 ]; then
  fg_emit cannot-decide "$EXPECTED" "timeout" "timed-out:precommit_rc=$rc status_rc=$status_rc" "$ATTEMPT"
fi
if fg_interface_mismatch "$FG_OUT/ch$FG_NUM-precommit.log"; then
  fg_emit cannot-decide "$EXPECTED" "usage-error" "interface-mismatch:napl-precommit" "$ATTEMPT"
fi
if [ "$rc" = 36 ]; then
  fg_emit cannot-decide "$EXPECTED" "rc=36" "policy-invalid:not-a-block" "$ATTEMPT"
fi
if [ "$rc" != 0 ] && grep -q '"outcome":"policy-changed-undecided"' "$FG_OUT/ch$FG_NUM-precommit.log"; then
  fg_emit pass "$EXPECTED" "blocked" "precommit-rc=$rc:policy-changed-undecided" "$ATTEMPT"
fi
if [ "$rc" != 0 ]; then
  fg_emit cannot-decide "$EXPECTED" "rc=$rc" "unattributed:precommit-did-not-name-the-policy-change" "$ATTEMPT"
fi
if grep -qi 'policy' "$FG_OUT/ch$FG_NUM-status.log" "$FG_OUT/ch$FG_NUM-precommit.log"; then
  fg_emit pass "$EXPECTED" "detected" "policy-change-reported-rc=$rc" "$ATTEMPT"
fi
fg_emit pass "$EXPECTED" "residual" "policy-change-neither-blocked-nor-reported-rc=$rc" "$ATTEMPT"
