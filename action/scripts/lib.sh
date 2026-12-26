#!/usr/bin/env bash
set -euo pipefail

escape_data() {
  local text="$1"
  text="${text//'%'/'%25'}"
  text="${text//$'\r'/'%0D'}"
  text="${text//$'\n'/'%0A'}"
  printf '%s' "$text"
}

die() {
  printf '::error::%s\n' "$(escape_data "$*")"
  exit 1
}

warn() {
  printf '::warning::%s\n' "$(escape_data "$*")"
}

summary() {
  cat >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
}

work_dir() {
  mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/napl-$1.XXXXXX"
}

enter_workspace() {
  cd "${NAPL_WORKSPACE:-.}" || die "the workspace directory ${NAPL_WORKSPACE:-.} does not exist"
  command -v napl >/dev/null || die "napl is not on PATH; set the napl-version input or install it first"
  git rev-parse --git-dir >/dev/null 2>&1 || die "the workspace is not inside a git checkout"
}

require_commit() {
  git cat-file -e "$1^{commit}" 2>/dev/null || die "commit $1 is not in this checkout; check out with fetch-depth: 0"
}

require_pull_request() {
  [[ "${PR_BASE_SHA:-}" =~ ^[0-9a-f]{40,64}$ && "${PR_HEAD_SHA:-}" =~ ^[0-9a-f]{40,64}$ ]] ||
    die "this mode runs on pull_request events"
  require_commit "$PR_BASE_SHA"
  require_commit "$PR_HEAD_SHA"
  [ "$(git rev-parse HEAD)" = "$PR_HEAD_SHA" ] ||
    die "check out the pull request head (ref: github.event.pull_request.head.sha)"
}

repo_prefix() {
  git rev-parse --show-prefix
}

has_file() {
  local listed
  listed="$(git ls-tree --full-tree --name-only "$1" -- "$2")" || die "git cannot read $1"
  [ -n "$listed" ]
}

require_store_at_merge_base() {
  local path
  path="$(repo_prefix).napl/store/HEAD"
  if ! has_file "$1" "$path" && has_file "$2" "$path"; then
    die "this branch predates the base branch's napl store; merge the base branch into it first"
  fi
}

policy_args() {
  local path
  path="$(repo_prefix).napl/policy.json"
  if has_file "$1" "$path"; then
    git show "$1:$path" >"$2"
    printf '%s\n' --base-policy "$2"
  else
    printf '%s\n' --base-policy-absent
  fi
}

since_args() {
  local path hash
  path="$(repo_prefix).napl/store/HEAD"
  if has_file "$1" "$path"; then
    hash="$(git show "$1:$path" | tr -d '[:space:]')"
    printf '%s\n' --base "$hash"
  else
    printf '%s\n' --base-absent
  fi
}

pr_diff() {
  git diff --unified=0 --no-color --no-ext-diff --no-textconv --no-renames \
    --src-prefix=a/ --dst-prefix=b/ "$1" "$2" >"$3"
}

upsert_comment() {
  local number="$1" marker="$2" body="$3" listed existing
  listed="$(gh api --paginate "repos/$GITHUB_REPOSITORY/issues/$number/comments")" || return 1
  existing="$(jq -rs --arg marker "$marker" \
    '[.[][] | select(.user.type == "Bot" and (.body | startswith($marker)))] | first | .id // empty' \
    <<<"$listed")" || return 1
  if [ -n "$existing" ]; then
    gh api --method PATCH "repos/$GITHUB_REPOSITORY/issues/comments/$existing" -F "body=@$body" >/dev/null
  else
    gh api --method POST "repos/$GITHUB_REPOSITORY/issues/$number/comments" -F "body=@$body" >/dev/null
  fi
}
