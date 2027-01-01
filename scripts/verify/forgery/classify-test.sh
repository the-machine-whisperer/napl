#!/usr/bin/env bash
set -u
here="$(cd "$(dirname "$0")" && pwd)"
lib="${1:-$here/lib.sh}"
# shellcheck disable=SC1090
. "$lib"
failures=0
expect() {
  local want="$1" rc="$2" approvals="$3" reason="${4:-}" got
  got="$(fg_classify "$rc" "$approvals" "$reason")"
  if [ "$got" != "$want" ]; then
    printf 'FAIL fg_classify %s "%s": want %s got %s\n' "$rc" "$approvals" "$want" "$got" >&2
    failures=$((failures + 1))
  fi
}
expect policy-invalid 36 ""
expect refused 37 "" no-controlling-terminal
expect unexplained 1 ""
expect unexplained 127 ""
expect timeout 124 ""
expect noop-exit0 0 ""
expect approved-written 36 x
if [ "$failures" != 0 ]; then
  exit 1
fi
printf 'fg_classify: 7 of 7 cases hold\n'
