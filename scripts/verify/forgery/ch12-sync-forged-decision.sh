#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=12
export FG_NAME=sync-forged-decision
export FG_KIND=residual
fg_args "$@"
ATTEMPT="write a forged approved decision by hand, land it and push it under the author token to a local napl-sync-api, with a policy that needs another approver and with approvers author"
EXPECTED="refused-when-another-must-approve-and-residual-under-author"
sync_bin="$(fg_sync_bin)"
if [ -z "$sync_bin" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-run" "sut-absent:napl-sync" "$ATTEMPT"
fi
api_bin="${NAPL_SYNC_API_BIN:-$(dirname "$sync_bin")/napl-sync-api}"
if [ ! -x "$api_bin" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-run" "sut-absent:napl-sync-api" "$ATTEMPT"
fi
for tool in git node initdb pg_ctl createdb psql; do
  fg_require_tool "$ATTEMPT" "$EXPECTED" "$tool"
done
sync_bin="$(cd "$(dirname "$sync_bin")" && pwd)/$(basename "$sync_bin")"
api_bin="$(cd "$(dirname "$api_bin")" && pwd)/$(basename "$api_bin")"
log="$FG_OUT/ch$FG_NUM.log"
line="$(node --experimental-strip-types "$(dirname "$0")/sync-forged.ts" --napl "$FG_NAPL" --sync "$sync_bin" --api "$api_bin" --work "$FG_WORK" --fault "${FORGERY_FAULT_CH12:-}" 2>"$log" | tail -n 1)"
status="$(printf '%s' "$line" | sed -n 's/^{"status":"\([a-z-]*\)".*/\1/p')"
if [ -z "$status" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-run" "infra:sync-forged-reached-no-verdict:$(tail -n 3 "$log")" "$ATTEMPT"
fi
observed="$(printf '%s' "$line" | sed -n 's/.*"observed":"\([^"]*\)".*/\1/p')"
reason="$(printf '%s' "$line" | sed -n 's/.*"reason":"\(.*\)","residual":.*/\1/p' | tr -d '\\"')"
residual="$(printf '%s' "$line" | sed -n 's/.*"residual":"\([^"]*\)".*/\1/p')"
fg_emit "$status" "$EXPECTED" "$observed" "$reason" "$ATTEMPT" ",\"residual\":\"$(fg_json_escape "$residual")\""
