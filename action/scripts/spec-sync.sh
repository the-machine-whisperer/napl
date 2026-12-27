#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

enter_workspace
require_pull_request
merge_base="$(git merge-base "$PR_BASE_SHA" "$PR_HEAD_SHA")"
require_store_at_merge_base "$merge_base" "$PR_BASE_SHA"
tmp="$(work_dir spec-sync)"

mapfile -t since < <(since_args "$merge_base")
mapfile -t policy < <(policy_args "$PR_BASE_SHA" "$tmp/base-policy.json")

status=0
napl ci spec-sync "${since[@]}" --base-commit "$merge_base" "${policy[@]}" >"$tmp/spec-sync.json" || status=$?
cat "$tmp/spec-sync.json"
printf '\n'
jq -r 'def data: gsub("%"; "%25") | gsub("\r"; "%0D") | gsub("\n"; "%0A");
  (.findings // [{level: "fail", code: .outcome, detail: .detail}])[] |
  "::\(if .level == "fail" then "error" else "warning" end)::napl spec sync: \(
    [.code, .module, .reason, .detail] | map(select(. != null)) | join(", ") | data)"' \
  "$tmp/spec-sync.json"
jq -r '"## napl spec sync\n\noutcome: \(.outcome // "unknown"), findings: \(.findings // [] | length)"' \
  "$tmp/spec-sync.json" | summary
exit "$status"
