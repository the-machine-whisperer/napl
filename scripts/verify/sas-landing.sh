#!/usr/bin/env bash
set -euo pipefail

readonly RIG_ID="V-36"
readonly CYCLE_COUNT=20
readonly VARIANT_COUNT=4
readonly MODULE="greeting"
readonly DEPENDENT="shout"
readonly UNRELATED="farewell"
readonly EXPECTED_PENDING='["greeting","shout"]'
readonly PROMPT_PATH="crates/greeting/greeting.napl"
readonly CODE_PATH="crates/greeting/src/api.rs"
readonly STEP_TYPES=(i ii iii iv v vi vii)
readonly STEP_NAMES=(
  regenerate-correctly
  never-regenerate
  regenerate-wrongly
  session-ends-before-regeneration
  teammate-pulls-in-that-state
  extra-prose-beyond-approval
  two-proposals-one-approved
)
readonly WRONG_KINDS=(syntax stray-path manifest-path)
readonly PROPOSAL_COMMAND_NAMES=(review propose approve proposals)
readonly THRESHOLDS='{"cycles":20,"stepTypesCovered":7,"sourceChangedReads":20,"wrongRegenerationRefusals":3,"failedChecks":0,"fsckNonZero":0,"cannotDecide":0}'

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)
FIXTURES="$REPO_ROOT/fixtures/sas"
RIG_ROOT="$REPO_ROOT/target/rigs/sas"
WORK="$RIG_ROOT/work"
OUT="$RIG_ROOT/records"

NAPL_ARG=""
NAPL_BIN=""
SUT_REV=""
PROPOSALS="absent"
PROPOSAL_REASON="sut-absent"
RUN_STARTED=0
FINISHED=0

CYCLE_NO=0
OCCURRENCE=0
VARIANT=1
CYCLE_DIR=""
SEQ=0
NAPL_CODE=0
NAPL_OUT=""
OBS="{}"
CHECKS=()
OBSERVATIONS=()
FACTS="{}"
WS=""
MATE=""
BASE_HEAD=""
BASE_DIGEST=""
BASE_COUNT=0
BASE_PROMPT=""
BASE_TREE=""
BASE_DEPENDENT_KEY=""
BASE_UNRELATED_KEY=""
LOG_COUNT=0
MS_KEY=""
MS_PROMPT=""
MS_TREE=""

usage() {
  cat >&2 <<'EOF'
usage: sas-landing.sh --napl <bin> [--out <dir>] [--rev <git-sha>]

Runs 20 scripted spec-as-source landing cycles over the 7 step types of S-13
against the given napl binary, in scratch workspaces under target/rigs/sas.
Prints one rig summary line (Z-2) as the last line of stdout.
Exit codes: 0 pass, 1 fail, 2 usage error, 3 cannot-decide.
EOF
}

log() {
  printf '%s\n' "$*" >&2
}

usage_error() {
  printf 'sas-landing.sh: %s\n' "$1" >&2
  usage
  FINISHED=1
  exit 2
}

parse_args() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --napl)
        [[ $# -ge 2 ]] || usage_error "--napl needs a value"
        NAPL_ARG=$2
        shift 2
        ;;
      --out)
        [[ $# -ge 2 ]] || usage_error "--out needs a value"
        OUT=$2
        shift 2
        ;;
      --rev)
        [[ $# -ge 2 ]] || usage_error "--rev needs a value"
        SUT_REV=$2
        shift 2
        ;;
      -h | --help)
        usage
        exit 0
        ;;
      *)
        usage_error "unknown argument: $1"
        ;;
    esac
  done
  [[ -n "$NAPL_ARG" ]] || usage_error "--napl <bin> is required"
}

exit_code_for() {
  case "$1" in
    pass) printf '0' ;;
    fail) printf '1' ;;
    *) printf '3' ;;
  esac
}

zero_metrics() {
  printf '{"cycles":0,"stepTypes":{},"stepTypesCovered":0,"checks":{"total":0,"pass":0,"fail":0,"cannotDecide":0},"fsckRuns":0,"fsckNonZero":0,"failedChecks":0,"cannotDecide":0,"cannotDecideReasons":{},"sourceChangedReads":0,"wrongRegenerationRefusals":0,"failedCheckIds":[],"proposals":"%s"}' "$PROPOSALS"
}

aggregate_metrics() {
  local cycles_file="$OUT/cycles.jsonl"
  if [[ "$RUN_STARTED" -eq 0 || ! -s "$cycles_file" ]]; then
    zero_metrics
    return
  fi
  jq -cs --arg proposals "$PROPOSALS" '
    ([.[].checks[]] | map(.verdict)) as $verdicts
    | ([.[].checks[]]) as $checks
    | {
        cycles: length,
        stepTypes: (group_by(.stepType) | map({key: .[0].stepType, value: length}) | from_entries),
        stepTypesCovered: (map(.stepType) | unique | length),
        checks: {
          total: ($verdicts | length),
          pass: ($verdicts | map(select(. == "pass")) | length),
          fail: ($verdicts | map(select(. == "fail")) | length),
          cannotDecide: ($verdicts | map(select(. == "cannot-decide")) | length)
        },
        fsckRuns: ([.[].observations[].fsck] | length),
        fsckNonZero: ([.[].observations[].fsck | select(.exit != 0)] | length),
        failedChecks: ($verdicts | map(select(. == "fail")) | length),
        cannotDecide: ($verdicts | map(select(. == "cannot-decide")) | length),
        cannotDecideReasons: ([$checks[] | select(.verdict == "cannot-decide") | .reason] | group_by(.) | map({key: .[0], value: length}) | from_entries),
        sourceChangedReads: ([$checks[] | select(.id == "approval-reads-source-changed" and .verdict == "pass")] | length),
        wrongRegenerationRefusals: ([$checks[] | select((.id | startswith("add-check-refuses-wrong-regeneration:")) and .verdict == "pass")] | length),
        failedCheckIds: ([.[] | .cycle as $c | .checks[] | select(.verdict == "fail") | "\($c):\(.id)"] | .[0:20]),
        proposals: $proposals
      }' "$cycles_file"
}

json_escape() {
  local text=$1
  text=${text//\\/\\\\}
  text=${text//\"/\\\"}
  printf '%s' "$text"
}

quoted_or_null() {
  if [[ -z "$1" ]]; then
    printf 'null'
  else
    printf '"%s"' "$(json_escape "$1")"
  fi
}

emit_bare_summary() {
  local status=$1 reason=$2
  printf '{"v":1,"rig":"%s","status":"%s","reason":%s,"metrics":%s,"thresholds":%s,"sut":{"bin":%s,"rev":%s},"seed":null}\n' \
    "$RIG_ID" "$status" "$(quoted_or_null "$reason")" "$(zero_metrics)" "$THRESHOLDS" \
    "$(quoted_or_null "$NAPL_ARG")" "$(quoted_or_null "$SUT_REV")"
  FINISHED=1
  exit "$(exit_code_for "$status")"
}

emit_summary() {
  local status=$1 reason=$2 metrics line
  if [[ "$RUN_STARTED" -eq 0 ]]; then
    emit_bare_summary "$status" "$reason"
  fi
  metrics=$(aggregate_metrics)
  line=$(jq -cn \
    --arg rig "$RIG_ID" \
    --arg status "$status" \
    --arg reason "$reason" \
    --argjson metrics "$metrics" \
    --argjson thresholds "$THRESHOLDS" \
    --arg bin "$NAPL_ARG" \
    --arg rev "$SUT_REV" \
    '{
      v: 1,
      rig: $rig,
      status: $status,
      reason: (if $reason == "" then null else $reason end),
      metrics: $metrics,
      thresholds: $thresholds,
      sut: {bin: (if $bin == "" then null else $bin end), rev: (if $rev == "" then null else $rev end)},
      seed: null
    }')
  printf '%s\n' "$line" >"$OUT/summary.json"
  printf '%s\n' "$line"
  FINISHED=1
  exit "$(exit_code_for "$status")"
}

on_exit() {
  local code=$?
  trap - EXIT
  if [[ "$code" -ne 0 && "$FINISHED" -eq 0 ]]; then
    log "internal error, exit status $code"
    emit_summary cannot-decide infra
  fi
}

stop_cannot_decide() {
  log "cannot-decide: $1"
  emit_summary cannot-decide "$1"
}

require_tools() {
  local tool
  for tool in jq git sha256sum find sort cmp cp mkdir paste; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      stop_cannot_decide "tool-absent:$tool"
    fi
  done
}

resolve_sut() {
  local resolved
  if [[ "$NAPL_ARG" == */* ]]; then
    resolved=$NAPL_ARG
  else
    resolved=$(command -v "$NAPL_ARG" 2>/dev/null || true)
  fi
  if [[ -z "$resolved" || ! -f "$resolved" || ! -x "$resolved" ]]; then
    stop_cannot_decide "sut-absent"
  fi
  NAPL_BIN=$(cd "$(dirname "$resolved")" && pwd)/$(basename "$resolved")
  if [[ -z "$SUT_REV" ]]; then
    local base
    base=$(basename "$NAPL_BIN")
    if [[ "$base" =~ ^napl-([0-9a-f]{7,40})$ ]]; then
      SUT_REV=${BASH_REMATCH[1]}
    fi
  fi
}

probe_proposals() {
  local names name
  names=$("$NAPL_BIN" --help 2>/dev/null | jq -r '[.commands[]?.name] | join(" ")' 2>/dev/null || true)
  if [[ -z "$names" ]]; then
    stop_cannot_decide "sut-absent"
  fi
  PROPOSALS="absent"
  PROPOSAL_REASON="sut-absent"
  for name in "${PROPOSAL_COMMAND_NAMES[@]}"; do
    case " $names " in
      *" $name "*)
        PROPOSALS="present"
        PROPOSAL_REASON="not-wired"
        ;;
    esac
  done
}

tree_digest() {
  local dir=$1
  if [[ ! -d "$dir" ]]; then
    printf 'none'
    return
  fi
  (
    cd "$dir"
    find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum | sha256sum | cut -d' ' -f1
  )
}

nearest_ancestor_workspace() {
  local dir
  dir=$(dirname "$RIG_ROOT")
  while [[ "$dir" != "/" ]]; do
    if [[ -d "$dir/.napl" ]]; then
      printf '%s' "$dir/.napl"
      return
    fi
    dir=$(dirname "$dir")
  done
}

setup_environment() {
  export GIT_CONFIG_GLOBAL=/dev/null
  export GIT_CONFIG_SYSTEM=/dev/null
  export GIT_CONFIG_NOSYSTEM=1
  export GIT_TERMINAL_PROMPT=0
  export GIT_AUTHOR_NAME="sas-rig"
  export GIT_AUTHOR_EMAIL="sas-rig@example.invalid"
  export GIT_COMMITTER_NAME="sas-rig"
  export GIT_COMMITTER_EMAIL="sas-rig@example.invalid"
  export GIT_AUTHOR_DATE="2026-01-01T00:00:00Z"
  export GIT_COMMITTER_DATE="2026-01-01T00:00:00Z"
  unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE NAPL_SESSION
}

prepare_dirs() {
  case "$WORK" in
    "$RIG_ROOT"/*) ;;
    *) stop_cannot_decide "infra" ;;
  esac
  rm -rf "$WORK"
  mkdir -p "$WORK" "$OUT"
  OUT=$(cd "$OUT" && pwd)
  rm -rf "$OUT"/cycle-* "$OUT/cycles.jsonl" "$OUT/summary.json"
  RUN_STARTED=1
}

materialise_workspace() {
  local ws=$1 src rel
  mkdir -p "$ws"
  while IFS= read -r -d '' src; do
    rel=${src#"$FIXTURES/workspace/"}
    rel=${rel%.tmpl}
    rel=$(printf '%s' "$rel" | sed -E 's#(^|/)dot-#\1.#')
    mkdir -p "$ws/$(dirname "$rel")"
    cp "$src" "$ws/$rel"
  done < <(find "$FIXTURES/workspace" -type f -name '*.tmpl' -print0 | LC_ALL=C sort -z)
}

require_own_workspace() {
  if [[ ! -d "$1/.napl" ]]; then
    stop_cannot_decide "infra"
  fi
}

napl_in() {
  local ws=$1 tag=$2 base
  shift 2
  SEQ=$((SEQ + 1))
  base="$CYCLE_DIR/raw/$(printf '%02d' "$SEQ")-$tag"
  NAPL_CODE=0
  (cd "$ws" && "$NAPL_BIN" "$@") >"$base.out" 2>"$base.err" || NAPL_CODE=$?
  NAPL_OUT="$base.out"
}

json_or_null() {
  if [[ -s "$1" ]] && jq -e . "$1" >/dev/null 2>&1; then
    jq -c . "$1"
  else
    printf 'null'
  fi
}

out_field() {
  jq -r "($1) | if type == \"string\" then . else tojson end" "$NAPL_OUT" 2>/dev/null || printf 'unparseable'
}

store_head() {
  if [[ -f "$1/.napl/store/HEAD" ]]; then
    tr -d '\n' <"$1/.napl/store/HEAD"
  else
    printf 'none'
  fi
}

store_digest() {
  (
    cd "$1"
    { find .napl/store/objects .napl/store/notes .napl/attribution -type f 2>/dev/null || true; } \
      | LC_ALL=C sort \
      | xargs -r sha256sum \
      | sha256sum \
      | cut -d' ' -f1
  )
}

staging_listing() {
  { ls -1 "$1/.napl/staging" 2>/dev/null || true; } | LC_ALL=C sort | paste -sd, -
}

record_check() {
  local id=$1 verdict=$2 reason=$3 detail=$4
  CHECKS+=("$(jq -cn --arg id "$id" --arg verdict "$verdict" --arg reason "$reason" --arg detail "$detail" \
    '{id: $id, verdict: $verdict, reason: (if $reason == "" then null else $reason end), detail: $detail}')")
}

expect_eq() {
  if [[ "$2" == "$3" ]]; then
    record_check "$1" pass "" "observed $3"
  else
    record_check "$1" fail "" "expected $2, observed $3"
  fi
}

expect_ne() {
  if [[ "$2" != "$3" ]]; then
    record_check "$1" pass "" "observed $3, differs from $2"
  else
    record_check "$1" fail "" "expected a value other than $2"
  fi
}

undecided() {
  record_check "$1" cannot-decide "$PROPOSAL_REASON" "$2"
}

set_fact() {
  FACTS=$(jq -c --arg key "$1" --argjson value "$2" '. + {($key): $value}' <<<"$FACTS")
}

obs_field() {
  jq -r "($1) | if type == \"string\" then . else tojson end" <<<"$OBS"
}

module_row() {
  jq -r --arg m "$1" --arg f "$2" \
    '[.status.modules[]? | select(.module == $m)] | (first // {}) | .[$f] | if . == null then "null" else tostring end' <<<"$OBS"
}

observe() {
  local ws=$1 label=$2 status_code status_json fsck_code fsck_json
  napl_in "$ws" "status-$label" status
  status_code=$NAPL_CODE
  status_json=$(json_or_null "$NAPL_OUT")
  napl_in "$ws" "fsck-$label" fsck
  fsck_code=$NAPL_CODE
  fsck_json=$(json_or_null "$NAPL_OUT")
  OBS=$(jq -cn \
    --arg point "$label" \
    --arg head "$(store_head "$ws")" \
    --arg module "$MODULE" \
    --arg reason "$PROPOSAL_REASON" \
    --argjson statusExit "$status_code" \
    --argjson status "$status_json" \
    --argjson fsckExit "$fsck_code" \
    --argjson fsck "$fsck_json" \
    '{
      point: $point,
      head: $head,
      status: (if $status == null then null else {
        exit: $statusExit,
        head: $status.head,
        pending: $status.pending,
        modules: [$status.modules[]? | {module, pending, pendingReason, pendingReasons, drift, relandIdenticalBytes, docsDrift, baseStateKey, attribution: .attribution.status}]
      } end),
      pendingReason: (if $status == null then null else ([$status.modules[]? | select(.module == $module) | .pendingReason] | first) end),
      pendingProposals: {verdict: "cannot-decide", reason: $reason},
      syncClosure: {defined: false, verdict: "cannot-decide", reason: $reason},
      fsck: {exit: $fsckExit, healthy: (if $fsck == null then null else $fsck.healthy end), findings: (if $fsck == null then null else ($fsck.findings | length) end)}
    }')
  OBSERVATIONS+=("$OBS")
  expect_eq "status-exit-0@$label" 0 "$(obs_field '.status.exit')"
  expect_eq "fsck-exit-0@$label" 0 "$(obs_field '.fsck.exit')"
  expect_eq "fsck-healthy@$label" true "$(obs_field '.fsck.healthy')"
}

module_state() {
  local ws=$1 module=$2 key
  MS_KEY=""
  MS_PROMPT=""
  MS_TREE=""
  napl_in "$ws" "status-state-$module" status
  key=$(jq -r --arg m "$module" '[.modules[]? | select(.module == $m) | .baseStateKey] | first // ""' "$NAPL_OUT" 2>/dev/null || true)
  MS_KEY=$key
  if [[ -z "$key" ]]; then
    return
  fi
  napl_in "$ws" "show-state-$module" show "$key"
  MS_PROMPT=$(out_field '.body.prompt // ""')
  MS_TREE=$(out_field '.body.outputTree // ""')
}

log_count() {
  napl_in "$1" log-count log
  LOG_COUNT=$(out_field '.entries | length')
}

setup_baseline() {
  local ws=$1
  materialise_workspace "$ws"
  git -C "$ws" init -q -b main
  mkdir -p "$ws/.napl"
  require_own_workspace "$ws"
  napl_in "$ws" baseline-add-greeting add --module "$MODULE"
  if [[ "$NAPL_CODE" -ne 0 ]]; then
    record_check baseline-landed fail "" "add --module $MODULE exited $NAPL_CODE"
    return 1
  fi
  napl_in "$ws" baseline-add-shout add --module "$DEPENDENT"
  if [[ "$NAPL_CODE" -ne 0 ]]; then
    record_check baseline-landed fail "" "add --module $DEPENDENT exited $NAPL_CODE"
    return 1
  fi
  napl_in "$ws" baseline-add-farewell add --module "$UNRELATED"
  if [[ "$NAPL_CODE" -ne 0 ]]; then
    record_check baseline-landed fail "" "add --module $UNRELATED exited $NAPL_CODE"
    return 1
  fi
  napl_in "$ws" baseline-commit commit
  if [[ "$NAPL_CODE" -ne 0 || "$(out_field '.installed')" != "3" ]]; then
    record_check baseline-landed fail "" "commit exited $NAPL_CODE, installed $(out_field '.installed')"
    return 1
  fi
  git -C "$ws" add -A
  git -C "$ws" commit -q -m "baseline"
  observe "$ws" baseline
  expect_eq baseline-status-clean '[]' "$(obs_field '.status.pending')"
  expect_eq baseline-no-code-drift false "$(module_row "$MODULE" drift)"
  module_state "$ws" "$MODULE"
  BASE_PROMPT=$MS_PROMPT
  BASE_TREE=$MS_TREE
  module_state "$ws" "$DEPENDENT"
  BASE_DEPENDENT_KEY=$MS_KEY
  module_state "$ws" "$UNRELATED"
  BASE_UNRELATED_KEY=$MS_KEY
  log_count "$ws"
  BASE_COUNT=$LOG_COUNT
  BASE_HEAD=$(store_head "$ws")
  BASE_DIGEST=$(store_digest "$ws")
  expect_eq baseline-three-transitions 3 "$BASE_COUNT"
  expect_ne baseline-prompt-recorded "" "$BASE_PROMPT"
  expect_ne baseline-output-tree-recorded "" "$BASE_TREE"
  return 0
}

approve_amendment() {
  cat "$FIXTURES/workspace/$PROMPT_PATH.tmpl" "$FIXTURES/amendments/$2.rule.tmpl" >"$1/$PROMPT_PATH"
}

write_regeneration() {
  cp "$FIXTURES/regenerations/$2.api.rs.tmpl" "$1/$CODE_PATH"
}

checks_after_approval() {
  expect_eq approval-leaves-store-head-unchanged "$BASE_HEAD" "$(store_head "$1")"
  expect_eq approval-leaves-store-bytes-unchanged "$BASE_DIGEST" "$(store_digest "$1")"
  expect_eq approval-pends-amended-module-and-its-dependent-only "$EXPECTED_PENDING" "$(obs_field '.status.pending')"
  expect_eq approval-reads-source-changed source-changed "$(obs_field '.pendingReason')"
  expect_eq approval-reason-set-is-source-changed-only '["source-changed"]' "$(module_row "$MODULE" pendingReasons)"
  expect_eq approval-leaves-code-undrifted false "$(module_row "$MODULE" drift)"
  expect_eq approval-pends-dependent-through-the-dependency dependency-surface-moved "$(module_row "$DEPENDENT" pendingReason)"
  expect_eq approval-leaves-unrelated-module-clean false "$(module_row "$UNRELATED" pending)"
  undecided approval-decision-recorded "needs the approval interface and the decision object"
  undecided proposal-approved-unrealized-in-status "needs the proposal registry in napl status"
}

checks_proposal_visibility() {
  undecided pending-proposals-lists-proposal "needs pendingProposals in the intent diff"
  undecided sync-closure-holds-proposal-and-decision "needs the sync closure (C-13) and the proposal and decision objects"
}

stage_and_land() {
  local ws=$1 before_staging
  before_staging=$(staging_listing "$ws")
  napl_in "$ws" add-check add --module "$MODULE" --check
  expect_eq add-check-would-stage would-stage "$(out_field '.outcome')"
  expect_eq add-check-exit-0 0 "$NAPL_CODE"
  expect_eq add-check-writes-nothing "$before_staging" "$(staging_listing "$ws")"
  napl_in "$ws" add add --module "$MODULE"
  expect_eq add-stages-one-record staged "$(out_field '.outcome')"
  napl_in "$ws" commit commit
  expect_eq commit-installs-one-record "0 1" "$NAPL_CODE $(out_field '.installed')"
}

checks_after_landing() {
  local ws=$1
  log_count "$ws"
  expect_eq landing-adds-exactly-one-transition "$((BASE_COUNT + 1))" "$LOG_COUNT"
  expect_ne landing-moves-store-head "$BASE_HEAD" "$(store_head "$ws")"
  module_state "$ws" "$MODULE"
  expect_ne landing-state-holds-new-prompt "$BASE_PROMPT" "$MS_PROMPT"
  napl_in "$ws" cat-prompt cat-file "$MS_PROMPT"
  if cmp -s "$NAPL_OUT" "$ws/$PROMPT_PATH"; then
    record_check landing-prompt-object-equals-working-tree-prompt pass "" "the recorded prompt object holds the approved prompt bytes"
  else
    record_check landing-prompt-object-equals-working-tree-prompt fail "" "the recorded prompt object differs from the working-tree prompt"
  fi
  expect_ne landing-state-holds-new-output-tree "$BASE_TREE" "$MS_TREE"
  module_state "$ws" "$DEPENDENT"
  expect_eq landing-leaves-dependent-state-untouched "$BASE_DEPENDENT_KEY" "$MS_KEY"
  module_state "$ws" "$UNRELATED"
  expect_eq landing-leaves-unrelated-state-untouched "$BASE_UNRELATED_KEY" "$MS_KEY"
  observe "$ws" landed
  expect_eq landing-clears-pending '[]' "$(obs_field '.status.pending')"
  expect_eq landing-leaves-no-code-drift false "$(module_row "$MODULE" drift)"
  undecided provenance-names-proposal-and-decision "needs provenance with a proposal and a decision reference"
  undecided proposal-becomes-landed "needs the proposal registry"
}

step_i() {
  approve_amendment "$WS" "$VARIANT"
  observe "$WS" approved
  checks_after_approval "$WS"
  write_regeneration "$WS" "$VARIANT"
  stage_and_land "$WS"
  checks_after_landing "$WS"
}

step_ii() {
  approve_amendment "$WS" "$VARIANT"
  observe "$WS" approved
  checks_after_approval "$WS"
  napl_in "$WS" idle-commit commit
  expect_eq idle-commit-installs-nothing "0 0" "$NAPL_CODE $(out_field '.installed')"
  observe "$WS" after-idle
  expect_eq idle-leaves-store-head-unchanged "$BASE_HEAD" "$(store_head "$WS")"
  expect_eq idle-leaves-store-bytes-unchanged "$BASE_DIGEST" "$(store_digest "$WS")"
  expect_eq idle-still-reads-source-changed source-changed "$(obs_field '.pendingReason')"
  expect_eq idle-pends-amended-module-and-its-dependent-only "$EXPECTED_PENDING" "$(obs_field '.status.pending')"
  checks_proposal_visibility
}

wrong_regeneration_refusal() {
  local ws=$1 kind=$2 before_staging before_digest
  before_staging=$(staging_listing "$ws")
  before_digest=$(store_digest "$ws")
  case "$kind" in
    syntax)
      cp "$FIXTURES/wrong/truncated.api.rs.tmpl" "$ws/$CODE_PATH"
      napl_in "$ws" add-check-wrong add --module "$MODULE" --check
      ;;
    stray-path)
      write_regeneration "$ws" "$VARIANT"
      cp "$FIXTURES/wrong/stray.rs.tmpl" "$ws/crates/greeting/stray.rs"
      napl_in "$ws" add-check-wrong add crates/greeting/stray.rs --module "$MODULE" --check
      ;;
    manifest-path)
      write_regeneration "$ws" "$VARIANT"
      napl_in "$ws" add-check-wrong add crates/greeting/Cargo.toml --module "$MODULE" --check
      ;;
  esac
  expect_eq "add-check-refuses-wrong-regeneration:$kind" "invalid-candidate 20" "$(out_field '.outcome') $NAPL_CODE"
  expect_eq "add-check-refusal-writes-no-staged-record:$kind" "$before_staging" "$(staging_listing "$ws")"
  expect_eq "add-check-refusal-writes-nothing-to-store:$kind" "$before_digest" "$(store_digest "$ws")"
  if [[ "$kind" == "syntax" ]]; then
    napl_in "$ws" add-wrong add --module "$MODULE"
    expect_eq "add-refuses-the-same-wrong-regeneration:$kind" "invalid-candidate 20" "$(out_field '.outcome') $NAPL_CODE"
    expect_eq "add-refusal-writes-no-staged-record:$kind" "$before_staging" "$(staging_listing "$ws")"
  fi
}

step_iii() {
  local kind=${WRONG_KINDS[$((OCCURRENCE % ${#WRONG_KINDS[@]}))]}
  set_fact wrongKind "\"$kind\""
  approve_amendment "$WS" "$VARIANT"
  observe "$WS" approved
  checks_after_approval "$WS"
  wrong_regeneration_refusal "$WS" "$kind"
  observe "$WS" after-refusal
  expect_eq refusal-leaves-store-head-unchanged "$BASE_HEAD" "$(store_head "$WS")"
  expect_eq refusal-leaves-module-source-changed source-changed "$(obs_field '.pendingReason')"
  undecided refused-regeneration-keeps-proposal-approved-unrealized "needs the proposal registry in napl status"
}

step_iv() {
  local code=0
  { ( approve_amendment "$WS" "$VARIANT"; kill -KILL "$BASHPID" ) || code=$?; } 2>/dev/null
  set_fact sessionExit "$code"
  if [[ "$code" -ne 137 ]]; then
    stop_cannot_decide "infra"
  fi
  observe "$WS" new-session
  checks_after_approval "$WS"
  checks_proposal_visibility
  write_regeneration "$WS" "$VARIANT"
  stage_and_land "$WS"
  checks_after_landing "$WS"
}

step_v() {
  local origin
  origin="$WORK/cycle-$(printf '%02d' "$CYCLE_NO")/origin.git"
  MATE="$WORK/cycle-$(printf '%02d' "$CYCLE_NO")/mate"
  git init -q --bare -b main "$origin"
  git -C "$WS" remote add origin "$origin"
  git -C "$WS" push -q origin main
  git clone -q "$origin" "$MATE"
  require_own_workspace "$MATE"
  approve_amendment "$WS" "$VARIANT"
  observe "$WS" approved
  checks_after_approval "$WS"
  local dev_modules
  dev_modules=$(obs_field '.status.modules')
  git -C "$WS" add -A
  git -C "$WS" commit -q -m "approved amendment $VARIANT"
  git -C "$WS" push -q origin main
  git -C "$MATE" pull -q --ff-only
  observe "$MATE" teammate-pulled
  expect_eq teammate-store-head-equals-dev-store-head "$BASE_HEAD" "$(store_head "$MATE")"
  expect_eq teammate-prompt-equals-dev-prompt "same" "$(cmp -s "$WS/$PROMPT_PATH" "$MATE/$PROMPT_PATH" && printf same || printf different)"
  expect_eq teammate-pends-amended-module-and-its-dependent-only "$EXPECTED_PENDING" "$(obs_field '.status.pending')"
  expect_eq teammate-reads-source-changed source-changed "$(obs_field '.pendingReason')"
  expect_eq teammate-status-modules-equal-dev-status-modules "$dev_modules" "$(obs_field '.status.modules')"
  checks_proposal_visibility
  undecided proposal-ref-travels-with-the-branch "needs the proposal ref file under .napl/store/proposals"
}

step_vi() {
  approve_amendment "$WS" "$VARIANT"
  observe "$WS" approved
  checks_after_approval "$WS"
  cat "$FIXTURES/extras/$VARIANT.extra.tmpl" >>"$WS/$PROMPT_PATH"
  write_regeneration "$WS" "$VARIANT"
  napl_in "$WS" add-check-extra add --module "$MODULE" --check
  expect_eq extra-prose-add-check-would-stage would-stage "$(out_field '.outcome')"
  napl_in "$WS" add-extra add --module "$MODULE"
  expect_eq extra-prose-add-stages staged "$(out_field '.outcome')"
  napl_in "$WS" commit-extra commit
  set_fact commitExit "$NAPL_CODE"
  set_fact commitInstalled "$(out_field '.installed')"
  set_fact commitMovedStoreHead "$([[ "$(store_head "$WS")" != "$BASE_HEAD" ]] && printf true || printf false)"
  module_state "$WS" "$MODULE"
  napl_in "$WS" cat-landed-prompt cat-file "$MS_PROMPT"
  set_fact extraProseLanded "$(grep -qxF -- "$(cat "$FIXTURES/extras/$VARIANT.extra.tmpl")" "$NAPL_OUT" && printf true || printf false)"
  undecided commit-refused-proposal-mismatch "needs the approved proposal result to compare the staged prompt with"
  undecided mismatch-refusal-writes-nothing "needs the proposal-mismatch refusal"
  observe "$WS" after-commit-attempt
}

step_vii() {
  local pending_variant=$((VARIANT % VARIANT_COUNT + 1))
  set_fact pendingProposalVariant "$pending_variant"
  approve_amendment "$WS" "$VARIANT"
  observe "$WS" approved
  checks_after_approval "$WS"
  undecided second-proposal-listed-pending "needs two proposals on one module in the registry"
  undecided approved-proposal-unrealized-beside-pending-one "needs the proposal registry in napl status"
  undecided landing-takes-only-the-approved-proposal "needs the proposal registry and the landing comparison"
  checks_proposal_visibility
}

run_step() {
  case "$1" in
    i) step_i ;;
    ii) step_ii ;;
    iii) step_iii ;;
    iv) step_iv ;;
    v) step_v ;;
    vi) step_vi ;;
    vii) step_vii ;;
  esac
}

cycle_verdict() {
  jq -r 'map(.verdict) | if any(. == "fail") then "fail" elif any(. == "cannot-decide") then "cannot-decide" else "pass" end' <<<"$1"
}

record_cycle() {
  local type=$1 name=$2 checks_json observations_json verdict
  checks_json=$(printf '%s\n' "${CHECKS[@]}" | jq -cs '.')
  observations_json=$(printf '%s\n' "${OBSERVATIONS[@]}" | jq -cs '.')
  verdict=$(cycle_verdict "$checks_json")
  jq -cn \
    --argjson cycle "$CYCLE_NO" \
    --arg stepType "$type" \
    --arg stepName "$name" \
    --arg module "$MODULE" \
    --argjson variant "$VARIANT" \
    --argjson facts "$FACTS" \
    --argjson observations "$observations_json" \
    --argjson checks "$checks_json" \
    --arg verdict "$verdict" \
    '{cycle: $cycle, stepType: $stepType, stepName: $stepName, module: $module, variant: $variant, facts: $facts, observations: $observations, checks: $checks, verdict: $verdict}' \
    >>"$OUT/cycles.jsonl"
  log "cycle $(printf '%02d' "$CYCLE_NO") step $type $name: $verdict"
}

run_cycle() {
  local index=$1 type name
  CYCLE_NO=$((index + 1))
  type=${STEP_TYPES[$((index % ${#STEP_TYPES[@]}))]}
  name=${STEP_NAMES[$((index % ${#STEP_NAMES[@]}))]}
  OCCURRENCE=$((index / ${#STEP_TYPES[@]}))
  VARIANT=$((index % VARIANT_COUNT + 1))
  CYCLE_DIR="$OUT/cycle-$(printf '%02d' "$CYCLE_NO")"
  WS="$WORK/cycle-$(printf '%02d' "$CYCLE_NO")/dev"
  rm -rf "$CYCLE_DIR"
  mkdir -p "$CYCLE_DIR/raw"
  SEQ=0
  CHECKS=()
  OBSERVATIONS=()
  FACTS="{}"
  if setup_baseline "$WS"; then
    run_step "$type"
  fi
  record_cycle "$type" "$name"
}

finalize() {
  local before=$1 after=$2 metrics
  metrics=$(aggregate_metrics)
  if [[ "$before" != "$after" ]]; then
    stop_fail "host-workspace-touched"
  fi
  if [[ "$(jq -r '.failedChecks' <<<"$metrics")" != "0" ]]; then
    stop_fail "failed-checks: $(jq -r '.failedCheckIds | .[0:5] | join(",")' <<<"$metrics")"
  fi
  if [[ "$(jq -r '.cycles' <<<"$metrics")" != "$CYCLE_COUNT" || "$(jq -r '.stepTypesCovered' <<<"$metrics")" != "${#STEP_TYPES[@]}" ]]; then
    stop_fail "cycle-coverage"
  fi
  if [[ "$(jq -r '.sourceChangedReads' <<<"$metrics")" != "$CYCLE_COUNT" || "$(jq -r '.wrongRegenerationRefusals' <<<"$metrics")" != "3" ]]; then
    stop_fail "step-coverage"
  fi
  if [[ "$(jq -r '.cannotDecide' <<<"$metrics")" != "0" ]]; then
    emit_summary cannot-decide "$PROPOSAL_REASON"
  fi
  emit_summary pass ""
}

stop_fail() {
  log "fail: $1"
  emit_summary fail "$1"
}

main() {
  local before after index
  trap on_exit EXIT
  parse_args "$@"
  require_tools
  resolve_sut
  probe_proposals
  setup_environment
  before=$(tree_digest "$(nearest_ancestor_workspace)")
  prepare_dirs
  for ((index = 0; index < CYCLE_COUNT; index++)); do
    run_cycle "$index"
  done
  after=$(tree_digest "$(nearest_ancestor_workspace)")
  finalize "$before" "$after"
}

main "$@"
