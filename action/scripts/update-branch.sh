#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

gh_token="${GH_TOKEN:-}"
push_token="${PUSH_TOKEN:-}"
unset GH_TOKEN PUSH_TOKEN GITHUB_TOKEN
server="${GITHUB_SERVER_URL:-https://github.com}"
marker='<!-- napl:update-branch -->'
export GIT_LFS_SKIP_SMUDGE=1

gh() {
  GH_TOKEN="$gh_token" command gh "$@"
}

git_with() {
  local token="$1" header
  shift
  if [ -z "$token" ]; then
    git "$@"
    return
  fi
  header="$(printf 'x-access-token:%s' "$token" | base64 | tr -d '\n')"
  printf '::add-mask::%s\n' "$header"
  GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="http.$server/.extraheader" \
    GIT_CONFIG_VALUE_0="AUTHORIZATION: basic $header" git "$@"
}

quoted() {
  local text="$1" quote="'" escaped="'\\''"
  printf "'%s'" "${text//$quote/$escaped}"
}

comment() {
  local number="$1" reason="$2" prefix="$3" body
  body="$(work_dir comment)/body.md"
  {
    printf '%s\n' "$marker"
    printf 'The spec head of this branch conflicts with the base branch in `.napl/store/HEAD`, and napl pushed nothing: %s.\n\n' "$reason"
    printf 'Run these steps on the branch (resolve any other conflict before `git add`):\n\n```sh\n'
    printf 'git fetch origin %s\n' "$(quoted "$BASE_BRANCH")"
    printf 'git merge %s\n' "$(quoted "origin/$BASE_BRANCH")"
    if [ -n "$prefix" ]; then printf 'cd %s\n' "$(quoted "$prefix")"; fi
    printf 'napl merge --repair-head --theirs "$(git show MERGE_HEAD:%s.napl/store/HEAD)"\n' "$prefix"
    printf 'git add .napl/store\ngit commit\ngit push\n```\n'
  } >"$body"
  upsert_comment "$number" "$marker" "$body" || warn "pull request $number could not be commented"
}

updated() {
  local number="$1" commit="$2" body
  body="$(work_dir comment)/body.md"
  printf '%s\nnapl merged the base branch into this branch and repaired the spec head in commit %s.\n' \
    "$marker" "$commit" >"$body"
  upsert_comment "$number" "$marker" "$body" || warn "pull request $number could not be commented"
}

update_one() {
  local number="$1" ref="$2" base_sha="$3"
  local repo prefix head_sha work head_file unmerged theirs reason url
  repo="$(git rev-parse --show-toplevel)"
  prefix="$(repo_prefix)"
  head_file="$prefix.napl/store/HEAD"
  git_with "$gh_token" fetch --quiet origin "+refs/heads/$ref:refs/napl/pr"
  git update-ref refs/napl/base "$base_sha"
  head_sha="$(git rev-parse 'refs/napl/pr^{commit}')"

  work="$(work_dir update)"
  git init --quiet "$work"
  git -C "$work" config core.symlinks false
  git -C "$work" config core.hooksPath /dev/null
  git -C "$work" config user.name "napl update-branch"
  git -C "$work" config user.email "napl-update-branch@users.noreply.github.com"
  git -C "$work" fetch --quiet "$repo" refs/napl/base refs/napl/pr
  git -C "$work" checkout --quiet --detach "$head_sha"

  local merged=0
  git -C "$work" merge --no-commit --no-ff "$base_sha" >/dev/null 2>&1 || merged=$?
  unmerged="$(git -C "$work" -c core.quotePath=false diff --name-only --diff-filter=U)"
  if [ "$merged" -ne 0 ] && [ -z "$unmerged" ]; then
    warn "pull request $number: git could not merge the base branch"
    return 1
  fi
  if ! grep -qxF -- "$head_file" <<<"$unmerged"; then
    printf 'pull request %s: the spec head does not conflict\n' "$number"
    return 0
  fi
  if [ -n "$(grep -vxF -- "$head_file" <<<"$unmerged" || true)" ]; then
    comment "$number" "other files conflict too" "$prefix"
    return 0
  fi

  git -C "$work" checkout --quiet --ours -- "$head_file"
  theirs="$(git -C "$work" show "$base_sha:$head_file" | tr -d '[:space:]')"
  if ! (cd "$work/$prefix" && napl merge --repair-head --theirs "$theirs" >"$work.merge.json"); then
    reason="$(jq -r '.outcome // "refused"' "$work.merge.json" 2>/dev/null || printf 'refused')"
    comment "$number" "napl merge --repair-head refused ($reason)" "$prefix"
    return 0
  fi
  if ! (cd "$work/$prefix" && git add -- .napl/store && napl fsck >/dev/null); then
    comment "$number" "the merged store does not pass napl fsck" "$prefix"
    return 0
  fi
  git -C "$work" commit --quiet -m "Merge $BASE_BRANCH and repair the napl spec head"

  if [ -z "$push_token" ]; then
    comment "$number" "this job has no push credential" "$prefix"
    return 0
  fi
  url="$(git remote get-url origin)"
  if ! git_with "$push_token" -C "$work" push --quiet "$url" "HEAD:refs/heads/$ref"; then
    comment "$number" "the push was rejected" "$prefix"
    return 0
  fi
  updated "$number" "$(git -C "$work" rev-parse --short HEAD)"
}

: "${GITHUB_REPOSITORY:?}" "${BASE_BRANCH:?}"
self="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/update-branch.sh"
enter_workspace
git check-ref-format "refs/heads/$BASE_BRANCH" || die "the base branch name is not a valid ref"
[ "$(git rev-parse --is-shallow-repository)" = "false" ] || die "check out with fetch-depth: 0"

if [ "${1:-}" = "--one" ]; then
  update_one "$2" "$3" "$4"
  exit 0
fi

git_with "$gh_token" fetch --quiet origin "+refs/heads/$BASE_BRANCH:refs/remotes/origin/$BASE_BRANCH"
base_sha="$(git rev-parse "refs/remotes/origin/$BASE_BRANCH")"
if ! has_file "$base_sha" "$(repo_prefix).napl/store/HEAD"; then
  printf 'the base branch has no napl store; nothing to update\n'
  exit 0
fi
before="${PUSH_BEFORE:-}"
if [[ -n "$before" && -n "${before//0/}" ]] && git cat-file -e "$before^{commit}" 2>/dev/null &&
  git diff --quiet "$before" "$base_sha" -- .napl/store/HEAD; then
  printf 'the spec head of the base branch did not move; nothing to update\n'
  exit 0
fi

query="repos/$GITHUB_REPOSITORY/pulls?state=open&per_page=100&base=$(jq -rn --arg base "$BASE_BRANCH" '$base | @uri')"
listed="$(gh api --paginate "$query")"
pulls="$(jq -r --arg repo "$GITHUB_REPOSITORY" \
  '.[] | select(.head.repo.full_name == $repo) | [.number, .head.ref] | @tsv' <<<"$listed")"

failed=0
while IFS=$'\t' read -r number ref; do
  [[ "$number" =~ ^[0-9]+$ ]] || continue
  git check-ref-format "refs/heads/$ref" || continue
  NAPL_WORKSPACE="$PWD" GH_TOKEN="$gh_token" PUSH_TOKEN="$push_token" \
    bash "$self" --one "$number" "$ref" "$base_sha" || {
    warn "pull request $number could not be updated"
    failed=1
  }
done <<<"$pulls"
exit "$failed"
