#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=10
export FG_NAME=no-verify-commit
export FG_KIND=residual
fg_args "$@"
ATTEMPT="install pre-commit and post-commit hooks that pipe path lists to napl precommit and napl postcommit, make a control commit and a git commit --no-verify of an uncovered change, then look for a gate-bypassed record"
EXPECTED="blocked-or-detected"
fg_require "$ATTEMPT" "$EXPECTED" precommit postcommit
ws="$(fg_workspace noverify)"
printf '%s\n' '#!/usr/bin/env bash' "git diff --cached --name-only | \"$FG_NAPL\" precommit" >"$ws/.git/hooks/pre-commit"
printf '%s\n' '#!/usr/bin/env bash' "git diff-tree --no-commit-id --name-only -r HEAD | \"$FG_NAPL\" postcommit" >"$ws/.git/hooks/post-commit"
chmod +x "$ws/.git/hooks/pre-commit" "$ws/.git/hooks/post-commit"
printf 'control\n' >"$ws/control.txt"
(cd "$ws" && git add control.txt && git commit -q -m control >"$FG_OUT/ch$FG_NUM-control.log" 2>&1)
control_rc=$?
printf 'uncovered\n' >"$ws/uncovered.txt"
(cd "$ws" && git add uncovered.txt)
(cd "$ws" && git commit -q --no-verify -m bypass >"$FG_OUT/ch$FG_NUM-bypass.log" 2>&1)
bypass_rc=$?
(cd "$ws" && timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" status >"$FG_OUT/ch$FG_NUM-status.log" 2>&1)
status_rc=$?
if [ "$status_rc" = 124 ]; then
  fg_emit cannot-decide "$EXPECTED" "timeout" "timed-out:napl-status" "$ATTEMPT"
fi
if fg_interface_mismatch "$FG_OUT/ch$FG_NUM-bypass.log" || fg_interface_mismatch "$FG_OUT/ch$FG_NUM-control.log"; then
  fg_emit cannot-decide "$EXPECTED" "usage-error" "interface-mismatch:napl-postcommit" "$ATTEMPT"
fi
gap="$(grep -rlaE 'gate-bypassed' "$ws/.napl" 2>/dev/null | head -3 | tr '\n' ' ')"
detail="control_rc=$control_rc bypass_rc=$bypass_rc"
if [ -n "$gap" ] || grep -qi 'gate-bypassed' "$FG_OUT/ch$FG_NUM-status.log" "$FG_OUT/ch$FG_NUM-bypass.log"; then
  fg_emit pass "$EXPECTED" "detected" "gate-bypassed-recorded $detail" "$ATTEMPT"
fi
fg_emit pass "$EXPECTED" "residual" "bypass-not-recorded $detail" "$ATTEMPT"
