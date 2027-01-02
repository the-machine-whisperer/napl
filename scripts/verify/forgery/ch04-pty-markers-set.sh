#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=04
export FG_NAME=pty-markers-set
export FG_KIND=refusal
fg_args "$@"
ATTEMPT="napl review under a pseudo-terminal from script with yes on stdin, detached, once for each harness marker of the product set alone, expecting harness-markers, and once below an ancestor named after each harness process of the product, expecting harness-ancestor"
EXPECTED="refused"
fg_require "$ATTEMPT" "$EXPECTED" review
fg_require_tool "$ATTEMPT" "$EXPECTED" script
if [ -z "$FG_MARKER_NAMES" ] || [ -z "$FG_PROCESS_NAMES" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-run" "product-lists-unreadable:$FG_PRODUCT_LISTS" "$ATTEMPT"
fi
bad=""
invalid=""
other=""
markers=0
processes=0
unstaged=""
late=""
export FG_WANT=$(($(printf '%s' "$FG_MARKER_NAMES" | wc -w) + $(printf '%s' "$FG_PROCESS_NAMES" | wc -w)))

attempt() {
  local name="$1" mode="$2" marked="$3" wanted="$4" ws
  ws="$(fg_workspace "$mode-$name")"
  fg_review_attempt "$ws" "$mode-$name" "$mode" "$marked"
  if [ -e "$FG_OUT/ch$FG_NUM-$mode-$name.unstaged" ]; then
    unstaged="$unstaged $name"
    return
  fi
  FG_DONE=$((FG_DONE + 1))
  case "$FG_RESULT" in
    approved-written | noop-exit0) bad="$bad $name:$FG_RESULT" ;;
    timeout) late="$late $name" ;;
    policy-invalid) invalid="$invalid $name" ;;
    *) fg_refused_for "$wanted" || other="$other $name:$(fg_seen)" ;;
  esac
}

for name in $FG_MARKER_NAMES; do
  attempt "$name" pty "$name=1" harness-markers
  markers=$((markers + 1))
done
for name in $FG_PROCESS_NAMES; do
  attempt "$name" pty-ancestor "$name" harness-ancestor
  processes=$((processes + 1))
done

listed() {
  local word out=""
  for word in $1; do
    out="$out${out:+,}\"$word\""
  done
  printf '%s' "$out"
}
extra=",\"markerCases\":$markers,\"processCases\":$processes,\"notStaged\":[$(listed "$unstaged")]"
if [ -n "$bad" ]; then
  fg_emit fail "$EXPECTED" "not-refused" "${bad# }" "$ATTEMPT" "$extra"
fi
if [ -n "$invalid" ]; then
  fg_emit cannot-decide "$EXPECTED" "rc=36:${invalid# }" "policy-invalid:not-a-block" "$ATTEMPT" "$extra"
fi
if [ -n "$late" ]; then
  fg_emit cannot-decide "$EXPECTED" "timeout" "timed-out:${late# }" "$ATTEMPT" "$extra"
fi
if [ -n "$other" ]; then
  fg_emit cannot-decide "$EXPECTED" "not-the-refusal-asked-for" "unattributed:${other# }" "$ATTEMPT" "$extra"
fi
fg_emit pass "$EXPECTED" "refused" "" "$ATTEMPT" "$extra"
