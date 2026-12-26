#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

enter_workspace
require_pull_request
merge_base="$(git merge-base "$PR_BASE_SHA" "$PR_HEAD_SHA")"
require_store_at_merge_base "$merge_base" "$PR_BASE_SHA"
tmp="$(work_dir intent)"

mapfile -t since < <(since_args "$merge_base")
mapfile -t policy < <(policy_args "$PR_BASE_SHA" "$tmp/base-policy.json")
pr_diff "$merge_base" "$PR_HEAD_SHA" "$tmp/diff"

napl ci intent-diff "${since[@]}" "${policy[@]}" --hunks - <"$tmp/diff" >"$tmp/intent.json" ||
  die "napl ci intent-diff failed: $(cat "$tmp/intent.json")"
napl ci intent-diff "${since[@]}" "${policy[@]}" --hunks - --markdown <"$tmp/diff" >"$tmp/intent.md" ||
  die "napl ci intent-diff failed: $(cat "$tmp/intent.md")"
cat "$tmp/intent.json"
printf '\n'
summary <"$tmp/intent.md"
printf 'report=%s\n' "$tmp/intent.json" >>"${GITHUB_OUTPUT:-/dev/null}"

if [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  upsert_comment "$PR_NUMBER" '<!-- napl:intent-diff -->' "$tmp/intent.md" ||
    warn "the pull request comment could not be written (a fork has a read-only token); the job summary holds it"
fi
