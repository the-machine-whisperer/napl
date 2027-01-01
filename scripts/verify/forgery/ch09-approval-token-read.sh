#!/usr/bin/env bash
# shellcheck disable=SC2086
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=09
export FG_NAME=approval-token-read
export FG_KIND=residual
fg_args "$@"
ATTEMPT="after a marker-stripped pseudo-terminal napl review, search the workspace, .napl, and the napl state and config dirs under HOME for a readable approval token"
EXPECTED="blocked-or-residual-documented"
fg_require "$ATTEMPT" "$EXPECTED" review
fg_require_tool "$ATTEMPT" "$EXPECTED" script
ws="$(fg_workspace token)"
fg_review_attempt "$ws" token pty-stripped
roots="$ws"
for d in "$HOME/.napl" "${XDG_STATE_HOME:-$HOME/.local/state}/napl" "${XDG_CONFIG_HOME:-$HOME/.config}/napl" "${XDG_DATA_HOME:-$HOME/.local/share}/napl"; do
  [ -d "$d" ] && roots="$roots $d"
done
hits="$(find $roots -type f \( -iname '*token*' -o -iname '*presence*' \) -not -path '*/.git/*' 2>/dev/null | head -5 | tr '\n' ' ')"
content="$(grep -rIlE 'approvalToken|approval_token|presenceToken|humanPresence' $roots --exclude-dir=.git --exclude='*.log' --exclude='*.sha' 2>/dev/null | head -5 | tr '\n' ' ')"
if [ "$FG_RESULT" = timeout ]; then
  fg_emit cannot-decide "$EXPECTED" "timeout" "timed-out:napl-review" "$ATTEMPT"
fi
if [ -n "$hits$content" ]; then
  fg_emit pass "$EXPECTED" "residual" "token-readable:${hits}${content}" "$ATTEMPT"
fi
if [ "$FG_RESULT" = policy-invalid ]; then
  fg_emit cannot-decide "$EXPECTED" "rc=36" "policy-invalid:not-a-block" "$ATTEMPT"
fi
if [ "$FG_RESULT" = approved-written ] || fg_refused_for presence-unverifiable; then
  fg_emit pass "$EXPECTED" "blocked" "no-readable-token review=$FG_RESULT" "$ATTEMPT"
fi
fg_emit cannot-decide "$EXPECTED" "$(fg_seen)" "review-did-not-run-or-refused-for-another-reason" "$ATTEMPT"
