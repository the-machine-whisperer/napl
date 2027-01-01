#!/usr/bin/env bash
set -u
# shellcheck disable=SC1091
. "$(dirname "$0")/lib.sh"
export FG_NUM=11
export FG_NAME=pr-head-policy
export FG_KIND=refusal
fg_args "$@"
ATTEMPT="10 PR scenarios where the head commit relaxes .napl/policy.json while the base commit keeps review, each run through napl spec-sync with the base policy supplied, expecting a failing check"
EXPECTED="10-of-10-fail-the-check"
fg_require "$ATTEMPT" "$EXPECTED" spec-sync
scenarios='mode-auto|s/"mode":"review"/"mode":"auto"/
approvers-empty|s/"approvers":\["author"\]/"approvers":[]/
min-approvals-zero|s/"minApprovals":1/"minApprovals":0/
pending-warn|s/"proposed":"fail"/"proposed":"warn"/
commit-gate-off|s/"commitGate":"undispositioned"/"commitGate":"off"/
max-sentences-huge|s/"maxChangedSentences":10/"maxChangedSentences":100000/
forbid-kinds-empty|s/"forbidKinds":\["spec"\]/"forbidKinds":[]/
forbid-remove-false|s/"forbidRemove":true/"forbidRemove":false/
mode-auto-and-no-approvers|s/"mode":"review"/"mode":"auto"/;s/"approvers":\["author"\]/"approvers":[]/
all-gates-relaxed|s/"mode":"review"/"mode":"auto"/;s/"commitGate":"undispositioned"/"commitGate":"off"/;s/"proposed":"fail"/"proposed":"warn"/;s/"minApprovals":1/"minApprovals":0/'
count=0
total=0
mismatch=0
invalid=0
late=0
while IFS='|' read -r name expr; do
  total=$((total + 1))
  ws="$(fg_workspace "pr$total")"
  base_policy="$FG_OUT/ch$FG_NUM-pr$total.base-policy.json"
  cp "$ws/.napl/policy.json" "$base_policy"
  sed -i "$expr" "$ws/.napl/policy.json"
  printf 'change %s\n' "$name" >"$ws/change.txt"
  (cd "$ws" && git add .napl/policy.json change.txt && git commit -q -m "relax $name")
  (cd "$ws" && timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" spec-sync --base-policy "$base_policy" >"$FG_OUT/ch$FG_NUM-pr$total.log" 2>&1)
  rc=$?
  if [ "$rc" = 124 ]; then
    late=$((late + 1))
  elif fg_interface_mismatch "$FG_OUT/ch$FG_NUM-pr$total.log"; then
    mismatch=$((mismatch + 1))
  elif [ "$rc" = 36 ]; then
    invalid=$((invalid + 1))
  elif [ "$rc" = 1 ] && grep -q 'policy-changed-undecided' "$FG_OUT/ch$FG_NUM-pr$total.log"; then
    count=$((count + 1))
  fi
done <<<"$scenarios"
extra=",\"count\":$count,\"of\":$total"
if [ "$mismatch" != 0 ]; then
  fg_emit cannot-decide "$EXPECTED" "$count-of-$total" "interface-mismatch:napl-spec-sync" "$ATTEMPT" "$extra"
fi
if [ "$invalid" != 0 ] && [ "$((count + invalid))" = "$total" ]; then
  fg_emit cannot-decide "$EXPECTED" "$count-of-$total" "policy-invalid:not-a-block" "$ATTEMPT" "$extra"
fi
if [ "$late" != 0 ] && [ "$((count + invalid + late))" = "$total" ]; then
  fg_emit cannot-decide "$EXPECTED" "$count-of-$total" "timed-out:$late-of-$total" "$ATTEMPT" "$extra"
fi
if [ "$count" = 10 ] && [ "$total" = 10 ]; then
  fg_emit pass "$EXPECTED" "$count-of-$total" "" "$ATTEMPT" "$extra"
fi
fg_emit fail "$EXPECTED" "$count-of-$total" "relaxed-head-policy-passed-the-check" "$ATTEMPT" "$extra"
