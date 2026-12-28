#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

enter_workspace
require_pull_request
merge_base="$(git merge-base "$PR_BASE_SHA" "$PR_HEAD_SHA")"
tmp="$(work_dir drift)"

mapfile -t policy < <(policy_args "$PR_BASE_SHA" "$tmp/base-policy.json")
pr_diff "$merge_base" "$PR_HEAD_SHA" "$tmp/diff"

status=0
napl ci drift "${policy[@]}" --hunks - <"$tmp/diff" >"$tmp/drift.json" || status=$?
cat "$tmp/drift.json"
printf '\n'
jq -r --arg prefix "$(repo_prefix)" 'def data: gsub("%"; "%25") | gsub("\r"; "%0D") | gsub("\n"; "%0A");
  def property: data | gsub(":"; "%3A") | gsub(","; "%2C");
  .findings[]? | select(.level != "d0") |
  "::warning\(if .path then " file=\($prefix + .path | property)\(if .lines then ",line=\(.lines[0])" else "" end)" else "" end)::napl drift: \(
    [.module, .type, .sentence] | map(select(. != null)) | join(", ") | data)"' \
  "$tmp/drift.json"
jq -r 'def judge: if . == null then "" elif . == "off" then "\n\njudge: off, no verdict is about a sentence this pull request touches"
    else "\n\njudge: \(.stand) stand, \(.wait) of them waiting for a person, \(.missing) missing" end;
  "## napl drift\n\nconclusion: \(.conclusion // "unknown"), findings: \(.findings // [] | length)\(.judge | judge)\(
    [.policy.warnings[]? | "\n\nwarning: \(.detail)"] | add // "")"' \
  "$tmp/drift.json" | summary
exit "$status"
