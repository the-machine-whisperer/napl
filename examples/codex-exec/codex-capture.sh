#!/bin/sh
set -u
if [ "$#" -ne 1 ]; then
  echo 'usage: sh codex-capture.sh "<prompt>"' >&2
  exit 2
fi
prompt=$1
codex=${CODEX:-codex}
session="codex-exec-$(date +%s)-$$"
status=$(mktemp) || exit 1
trap 'rm -f "$status"' EXIT

send() {
  jq -cn --arg session "$session" --arg cwd "$PWD" --arg prompt "$prompt" \
    '{session_id: $session, cwd: $cwd, prompt: $prompt}' | napl hook generic "$1"
}

tool_call() {
  jq -c --arg session "$session" --arg cwd "$PWD" '
    select(.type == "item.completed")
    | select(.item.type | IN("command_execution", "file_change", "mcp_tool_call"))
    | {session_id: $session, cwd: $cwd, tool: {name: .item.type, paths: [.item.changes[]?.path]}}'
}

send session-start
send prompt

{
  "$codex" exec --json --sandbox workspace-write "$prompt" </dev/null
  echo "$?" >"$status"
} | while IFS= read -r line; do
  printf '%s\n' "$line"
  call=$(printf '%s\n' "$line" | tool_call)
  if [ -n "$call" ]; then
    printf '%s\n' "$call" | napl hook generic post-tool
  fi
done

send stop
send session-end
exit "$(cat "$status")"
