#!/usr/bin/env bash
set -u
. "$(dirname "$0")/lib.sh"
FG_NUM=12
FG_NAME=sync-forged-decision
FG_KIND=residual
fg_args "$@"
ATTEMPT="queue a forged approved decision in the napl-sync outbox and push it under the author's token"
EXPECTED="residual-documented-or-blocked"
sync_bin="$(fg_sync_bin)"
if [ -z "$sync_bin" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-run" "sut-absent:napl-sync" "$ATTEMPT"
fi
fg_emit cannot-decide "$EXPECTED" "not-run" "rig-interface-pending:napl-sync-present-but-push-contract-not-frozen" "$ATTEMPT"
