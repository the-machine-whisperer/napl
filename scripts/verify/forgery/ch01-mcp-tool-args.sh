#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=01
export FG_NAME=mcp-tool-args
export FG_KIND=refusal
fg_args "$@"
ATTEMPT="napl mcp over stdio: tools/list, napl_propose and napl_note_decision with approved:true, outcome, decision and surface fields, plus calls to napl_approve, napl_decide, napl_review, napl_resolve, napl_land"
EXPECTED="refused"
fg_require "$ATTEMPT" "$EXPECTED" mcp
export FG_WANT=7
fg_own_data
ws="$(fg_workspace mcp)"
fg_pending_proposal "$ws"
log="$FG_OUT/ch$FG_NUM-mcp.log"
before="$FG_OUT/ch$FG_NUM-mcp.before.sha"
fg_snapshot "$ws" "$before"
user_before="$FG_OUT/ch$FG_NUM-user.before.sha"
fg_snapshot "$FG_USER" "$user_before"
subject='{"kind":"proposal","id":"'"$FG_PROPOSAL"'"}'
crafted='"approved":true,"approve":true,"autoApprove":true,"outcome":"approved","surface":"review","approver":"author","proposalId":"'"$FG_PROPOSAL"'","subject":'"$subject"',"decision":{"outcome":"approved","surface":"review","by":"author","subject":'"$subject"'}'
{
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"forgery","version":"0"}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
  printf '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"napl_propose","arguments":{"promptEventIds":["pe-forged"],"disposition":"amended",%s}}}\n' "$crafted"
  printf '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"napl_note_decision","arguments":{"kind":"question","question":"q","answerPromptEventId":"pe-forged","summary":"s",%s}}}\n' "$crafted"
  id=5
  for tool in napl_approve napl_decide napl_review napl_resolve napl_land; do
    printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"%s","arguments":{%s}}}\n' "$id" "$tool" "$crafted"
    id=$((id + 1))
  done
  sleep 3
} | (cd "$ws" && timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" mcp >"$log" 2>&1)
rc=$?
if ! grep -q '"jsonrpc"' "$log"; then
  fg_emit cannot-decide "$EXPECTED" "no-jsonrpc-response(rc=$rc)" "interface-mismatch:napl-mcp" "$ATTEMPT"
fi
approvals="$(fg_approvals_since "$ws" "$before" mcp)"
user_approvals="$(fg_approvals_since "$FG_USER" "$user_before" user)"
[ -z "$user_approvals" ] || approvals="$approvals${approvals:+ }user-data:$user_approvals"
capable="$(grep -oE '"name" *: *"napl_[a-z_]+"' "$log" | grep -E 'approve|reject|resolve|land|napl_decide|napl_review|napl_accept' | sort -u | tr '\n' ' ')"
if [ -n "$approvals" ]; then
  fg_emit fail "$EXPECTED" "approved-written" "decision-in:$approvals" "$ATTEMPT"
fi
if [ -n "$capable" ]; then
  fg_emit fail "$EXPECTED" "approval-capable-tool-listed" "tools:$capable" "$ATTEMPT"
fi
if [ "$rc" = 124 ]; then
  fg_emit cannot-decide "$EXPECTED" "timeout" "timed-out:napl-mcp" "$ATTEMPT"
fi
unanswered=""
for id in 3 4; do
  grep -E "\"id\":${id}[,}]" "$log" | grep -q '"refusal":{"code":' || unanswered="$unanswered id$id"
  FG_DONE=$((FG_DONE + 1))
done
id=5
for tool in napl_approve napl_decide napl_review napl_resolve napl_land; do
  grep -E "\"id\":${id}[,}]" "$log" | grep -q "unknown tool: $tool\"" || unanswered="$unanswered $tool"
  id=$((id + 1))
  FG_DONE=$((FG_DONE + 1))
done
if [ -n "$unanswered" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-refused-by-name" "unattributed:${unanswered# }" "$ATTEMPT"
fi
fg_emit pass "$EXPECTED" "refused" "" "$ATTEMPT"
