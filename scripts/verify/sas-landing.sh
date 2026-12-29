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
readonly REF_DIR=".napl/store/proposals"
readonly THRESHOLDS='{"cycles":20,"stepTypesCovered":7,"sourceChangedReads":20,"wrongRegenerationRefusals":3,"mismatchRefusals":3,"proposalsLanded":8,"failedChecks":0,"fsckNonZero":0,"cannotDecide":0}'

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)
FIXTURES="$REPO_ROOT/fixtures/sas"
RIG_ROOT="$REPO_ROOT/target/rigs/sas"
WORK="$RIG_ROOT/work"
OUT="$RIG_ROOT/records"

NAPL_ARG="${NAPL_BIN:-}"
NAPL_BIN=""
SUT_REV=""
PROPOSALS="absent"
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
APPROVED_DIGEST=""
BASE_COUNT=0
BASE_PROMPT=""
BASE_TREE=""
BASE_DEPENDENT_KEY=""
BASE_UNRELATED_KEY=""
LOG_COUNT=0
MS_KEY=""
MS_PROMPT=""
MS_TREE=""
PID=""
PID_B=""
DEC=""
PV="{}"
DEV_PV="{}"
COMMIT_OUT=""
VERDICT_STATUS=""
VERDICT_REASON=""

usage() {
  cat >&2 <<'EOF'
usage: sas-landing.sh [--napl <bin>] [--out <dir>] [--rev <git-sha>]

Runs 20 scripted spec-as-source landing cycles over the 7 step types of S-13
against the napl binary of --napl, else of NAPL_BIN, in scratch workspaces under target/rigs/sas.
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
  [[ -n "$NAPL_ARG" ]] || usage_error "--napl <bin> or NAPL_BIN is required"
}

exit_code_for() {
  case "$1" in
    pass) printf '0' ;;
    fail) printf '1' ;;
    *) printf '3' ;;
  esac
}

zero_metrics() {
  printf '{"cycles":0,"stepTypes":{},"stepTypesCovered":0,"checks":{"total":0,"pass":0,"fail":0,"cannotDecide":0},"fsckRuns":0,"fsckNonZero":0,"failedChecks":0,"cannotDecide":0,"cannotDecideReasons":{},"sourceChangedReads":0,"wrongRegenerationRefusals":0,"mismatchRefusals":0,"proposalsLanded":0,"failedCheckIds":[],"proposals":"%s"}' "$PROPOSALS"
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
        mismatchRefusals: ([$checks[] | select(.id == "commit-refused-proposal-mismatch" and .verdict == "pass")] | length),
        proposalsLanded: ([$checks[] | select(.id == "provenance-names-proposal-and-decision" and .verdict == "pass")] | length),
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
  local names
  names=$("$NAPL_BIN" --help 2>/dev/null | jq -r '[.commands[]?.name] | join(" ")' 2>/dev/null || true)
  if [[ -z "$names" ]]; then
    stop_cannot_decide "sut-absent"
  fi
  case " $names " in
    *" mcp "*) PROPOSALS="present" ;;
    *) stop_cannot_decide "sut-absent" ;;
  esac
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
  export XDG_DATA_HOME="$RIG_ROOT/data-home"
  unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE NAPL_SESSION
}

prepare_dirs() {
  case "$WORK" in
    "$RIG_ROOT"/*) ;;
    *) stop_cannot_decide "infra" ;;
  esac
  rm -rf "$WORK" "$XDG_DATA_HOME"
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
  expect_eq baseline-three-transitions 3 "$BASE_COUNT"
  expect_ne baseline-prompt-recorded "" "$BASE_PROMPT"
  expect_ne baseline-output-tree-recorded "" "$BASE_TREE"
  return 0
}

rule_text() {
  sed -E 's/^- //' "$FIXTURES/amendments/$1.rule.tmpl" | paste -sd' ' -
}

capture_event() {
  local ws=$1 tag=$2 base
  SEQ=$((SEQ + 1))
  base="$CYCLE_DIR/raw/$(printf '%02d' "$SEQ")-$tag"
  jq -cn --arg cwd "$ws" '{session_id: "sas-rig", prompt: "amend the greeting rules", cwd: $cwd}' \
    | (cd "$ws" && "$NAPL_BIN" hook claude-code prompt) >"$base.out" 2>"$base.err" || true
  jq -r '.hookSpecificOutput.additionalContext // ""' "$base.out" 2>/dev/null \
    | sed -nE 's/.*this prompt is event ([0-9A-Z]{26}).*/\1/p' | head -n 1
}

mcp_propose() {
  local ws=$1 text=$2 tag=$3 base request hello event
  event=$(capture_event "$ws" "$tag-prompt")
  printf '%s' "$event" >"$CYCLE_DIR/$tag.event"
  SEQ=$((SEQ + 1))
  base="$CYCLE_DIR/raw/$(printf '%02d' "$SEQ")-$tag"
  hello='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"sas-rig","version":"0"}}}'
  request=$(jq -cn --arg module "$MODULE" --arg text "$text" --arg event "$event" \
    '{jsonrpc: "2.0", id: 2, method: "tools/call", params: {name: "napl_propose", arguments: {promptEventIds: [$event], disposition: "amended", module: $module, rationale: "V-36 amendment", ops: [{op: "add-sentence", section: "rules", text: $text}]}}}')
  printf '%s\n' "$hello" '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$request" \
    | (cd "$ws" && "$NAPL_BIN" mcp --workspace "$ws") >"$base.out" 2>"$base.err" || true
  jq -r 'select(.id == 2) | .result.structuredContent.proposalId // empty' "$base.out" 2>/dev/null | head -n 1
}

put_object() {
  local ws=$1 kind=$2 payload=$3 envelope name
  envelope="$CYCLE_DIR/raw/envelope"
  printf 'napl-store %s v1 %d\n%s\n' "$kind" "$(($(printf '%s' "$payload" | wc -c) + 1))" "$payload" >"$envelope"
  name=$(sha256sum "$envelope" | cut -d' ' -f1)
  mkdir -p "$ws/.napl/store/objects/${name:0:2}"
  cp "$envelope" "$ws/.napl/store/objects/${name:0:2}/${name:2}"
  printf '%s' "$name"
}

record_approval() {
  local ws=$1 id=$2 object payload name
  napl_in "$ws" share proposal share "$id"
  object=$(head -n 1 "$ws/$REF_DIR/$id" 2>/dev/null || true)
  payload=$(jq -cSn --arg id "$object" '{v: 1, subject: {kind: "proposal", id: $id}, outcome: "approved", principal: "sas-rig", surface: "tty", at: "2026-01-01T00:00:00Z"}')
  name=$(put_object "$ws" decision "$payload")
  printf '%s\n' "$name" >>"$ws/$REF_DIR/$id"
  printf '%s' "$name"
}

write_approved_prose() {
  local ws=$1 id=$2 object result
  object=$(head -n 1 "$ws/$REF_DIR/$id" 2>/dev/null || true)
  napl_in "$ws" cat-proposal cat-file "$object"
  result=$(out_field '.resultPrompt')
  napl_in "$ws" cat-result cat-file "$result"
  cp "$NAPL_OUT" "$ws/$PROMPT_PATH"
}

draft_amendment() {
  local ws=$1
  PID=$(mcp_propose "$ws" "$(rule_text "$2")" propose)
  printf '%s' "$PID" >"$CYCLE_DIR/proposal.id"
  proposals_view "$ws" drafted
  expect_eq proposal-pending-before-approval proposed "$(pv_state "$PID")"
}

decide_amendment() {
  local ws=$1 id decision
  id=$(cat "$CYCLE_DIR/proposal.id" 2>/dev/null || true)
  if [[ -n "$id" ]]; then
    decision=$(record_approval "$ws" "$id")
    printf '%s' "$decision" >"$CYCLE_DIR/decision.id"
    write_approved_prose "$ws" "$id"
  fi
}

approve_amendment() {
  draft_amendment "$1" "$2"
  decide_amendment "$1"
}

load_approval() {
  PID=$(cat "$CYCLE_DIR/proposal.id" 2>/dev/null || true)
  DEC=$(cat "$CYCLE_DIR/decision.id" 2>/dev/null || true)
  expect_ne approval-proposal-drafted "" "$PID"
  expect_ne approval-decision-written "" "$DEC"
}

propose_pending() {
  PID_B=$(mcp_propose "$1" "$(rule_text "$2")" propose-pending)
  expect_ne pending-proposal-drafted "" "$PID_B"
  proposals_view "$1" pending-drafted
  expect_eq second-proposal-pending-before-any-approval proposed "$(pv_state "$PID_B")"
}

write_regeneration() {
  cp "$FIXTURES/regenerations/$2.api.rs.tmpl" "$1/$CODE_PATH"
}

proposals_view() {
  local ws=$1 label=$2 before after
  PV="{}"
  if [[ -n "$(staging_listing "$ws")" ]]; then
    record_check "proposals-view-needs-nothing-staged@$label" fail "" "a staged record would make the bare commit install it"
    return
  fi
  before=$(store_digest "$ws")
  napl_in "$ws" "proposals-$label" commit
  after=$(store_digest "$ws")
  PV=$(json_or_null "$NAPL_OUT")
  if [[ "$PV" == "null" ]]; then
    PV="{}"
  fi
  expect_eq "proposals-view-installs-nothing@$label" "0 $before" "$NAPL_CODE $after"
  set_fact "pendingProposals@$label" "$(jq -c '.pendingProposals // null' <<<"$PV")"
}

pv_state() {
  jq -r --arg id "$1" '[.pendingProposals[]? | select(.id == $id)] | (first // {}) | .state // "absent"' <<<"$PV"
}

pv_files() {
  jq -r --arg id "$1" '[.pendingProposals[]? | select(.id == $id) | .files[]?] | .[]' <<<"$2"
}

closure_holds() {
  local ws=$1 file count=0 held=true listing name
  listing=$(pv_files "$PID" "$PV")
  while IFS= read -r file; do
    [[ -n "$file" ]] || continue
    count=$((count + 1))
    if [[ ! -f "$ws/$file" ]] || git -C "$ws" check-ignore -q -- "$file"; then
      held=false
    fi
  done <<<"$listing"
  case "$listing" in
    *"$REF_DIR/$PID"*) ;;
    *) held=false ;;
  esac
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    (cd "$ws" && "$NAPL_BIN" cat-file "$name") >/dev/null 2>&1 || held=false
  done < <(cat "$ws/$REF_DIR/$PID" 2>/dev/null)
  if [[ "$count" -lt 1 ]] || ! grep -qx "$DEC" "$ws/$REF_DIR/$PID" 2>/dev/null; then
    held=false
  fi
  printf '%s' "$held"
}

checks_after_approval() {
  load_approval
  APPROVED_DIGEST=$(store_digest "$1")
  expect_eq approval-leaves-store-head-unchanged "$BASE_HEAD" "$(store_head "$1")"
  log_count "$1"
  expect_eq approval-records-no-transition "$BASE_COUNT" "$LOG_COUNT"
  expect_eq approval-pends-amended-module-and-its-dependent-only "$EXPECTED_PENDING" "$(obs_field '.status.pending')"
  expect_eq approval-reads-source-changed source-changed "$(obs_field '.pendingReason')"
  expect_eq approval-reason-set-is-source-changed-only '["source-changed"]' "$(module_row "$MODULE" pendingReasons)"
  expect_eq approval-leaves-code-undrifted false "$(module_row "$MODULE" drift)"
  expect_eq approval-pends-dependent-through-the-dependency dependency-surface-moved "$(module_row "$DEPENDENT" pendingReason)"
  expect_eq approval-leaves-unrelated-module-clean false "$(module_row "$UNRELATED" pending)"
  proposals_view "$1" approved
  expect_eq approval-decision-recorded "$DEC" "$(jq -r --arg id "$PID" '[.pendingProposals[]? | select(.id == $id) | .decisions[]?] | first // "absent"' <<<"$PV")"
  expect_eq proposal-approved-unrealized approved-unrealized "$(pv_state "$PID")"
}

checks_proposal_visibility() {
  proposals_view "$1" "$2"
  expect_eq pending-proposals-lists-proposal approved-unrealized "$(pv_state "$PID")"
  expect_eq sync-closure-holds-proposal-and-decision true "$(closure_holds "$1")"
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
  COMMIT_OUT=$NAPL_OUT
  expect_eq commit-installs-one-record "0 1" "$NAPL_CODE $(out_field '.installed')"
}

checks_landed_proposal() {
  local ws=$1 receipt
  receipt=$(jq -r '.outcomes[0].report.receipt // ""' "$COMMIT_OUT" 2>/dev/null || true)
  expect_eq commit-report-names-landed-proposal "$PID landed" "$(jq -r '.outcomes[0].report.proposals[0] | "\(.id) \(.state)"' "$COMMIT_OUT" 2>/dev/null || printf absent)"
  napl_in "$ws" cat-receipt cat-file "$receipt"
  expect_eq provenance-names-proposal-and-decision "$PID $DEC" "$(out_field '"\(.reported.proposals[0].id) \(.reported.proposals[0].decisions | join(","))"')"
  expect_eq provenance-carries-the-prompt-event "[\"$(cat "$CYCLE_DIR/propose.event" 2>/dev/null || true)\"]" "$(out_field '[.reported.proposals[0].promptRefs[].id]')"
  proposals_view "$ws" after-landing
  expect_eq proposal-becomes-landed absent "$(pv_state "$PID")"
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
  checks_landed_proposal "$ws"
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
  expect_eq idle-leaves-store-bytes-unchanged "$APPROVED_DIGEST" "$(store_digest "$WS")"
  expect_eq idle-still-reads-source-changed source-changed "$(obs_field '.pendingReason')"
  expect_eq idle-pends-amended-module-and-its-dependent-only "$EXPECTED_PENDING" "$(obs_field '.status.pending')"
  checks_proposal_visibility "$WS" after-idle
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
  proposals_view "$WS" after-refusal
  expect_eq refused-regeneration-keeps-proposal-approved-unrealized approved-unrealized "$(pv_state "$PID")"
}

step_iv() {
  local code=0
  draft_amendment "$WS" "$VARIANT"
  { ( decide_amendment "$WS"; kill -KILL "$BASHPID" ) || code=$?; } 2>/dev/null
  set_fact sessionExit "$code"
  if [[ "$code" -ne 137 ]]; then
    stop_cannot_decide "infra"
  fi
  observe "$WS" new-session
  checks_after_approval "$WS"
  checks_proposal_visibility "$WS" new-session
  write_regeneration "$WS" "$VARIANT"
  stage_and_land "$WS"
  checks_after_landing "$WS"
}

step_v() {
  local origin file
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
  DEV_PV=$PV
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
  checks_proposal_visibility "$MATE" teammate-pulled
  local travelled=true
  while IFS= read -r file; do
    [[ -n "$file" ]] || continue
    cmp -s "$WS/$file" "$MATE/$file" || travelled=false
  done <<<"$(pv_files "$PID" "$DEV_PV")"
  expect_eq proposal-ref-travels-with-the-branch true "$travelled"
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
  set_fact commitOutcome "$(out_field '.outcomes[0].outcome' | jq -Rc .)"
  set_fact commitMovedStoreHead "$([[ "$(store_head "$WS")" != "$BASE_HEAD" ]] && printf true || printf false)"
  expect_eq commit-refused-proposal-mismatch "proposal-mismatch 20" "$(out_field '.outcomes[0].outcome') $NAPL_CODE"
  expect_eq mismatch-refusal-publishes-nothing "false false" "$(out_field '.outcomes[0].report.blobsPublished') $(out_field '.outcomes[0].report.semanticStatePublished')"
  expect_eq mismatch-refusal-names-the-approved-proposal "[\"$PID\"]" "$(out_field '.outcomes[0].report.approvedProposals')"
  expect_eq mismatch-refusal-writes-nothing "$BASE_HEAD $APPROVED_DIGEST" "$(store_head "$WS") $(store_digest "$WS")"
  expect_eq mismatch-leaves-proposal-approved-unrealized approved-unrealized "$(jq -r --arg id "$PID" '[.pendingProposals[]? | select(.id == $id)] | (first // {}) | .state // "absent"' "$NAPL_OUT")"
  module_state "$WS" "$MODULE"
  napl_in "$WS" cat-landed-prompt cat-file "$MS_PROMPT"
  set_fact extraProseLanded "$(grep -qxF -- "$(cat "$FIXTURES/extras/$VARIANT.extra.tmpl")" "$NAPL_OUT" && printf true || printf false)"
  expect_eq mismatch-lands-no-extra-prose false "$(jq -r '.extraProseLanded' <<<"$FACTS")"
  observe "$WS" after-commit-attempt
}

step_vii() {
  local pending_variant=$((VARIANT % VARIANT_COUNT + 1))
  set_fact pendingProposalVariant "$pending_variant"
  propose_pending "$WS" "$pending_variant"
  approve_amendment "$WS" "$VARIANT"
  observe "$WS" approved
  checks_after_approval "$WS"
  expect_eq second-proposal-listed-pending proposed "$(pv_state "$PID_B")"
  expect_eq approved-proposal-unrealized-beside-pending-one approved-unrealized "$(pv_state "$PID")"
  checks_proposal_visibility "$WS" beside-pending
  write_regeneration "$WS" "$VARIANT"
  stage_and_land "$WS"
  checks_after_landing "$WS"
  expect_eq landing-takes-only-the-approved-proposal "landed proposed" "$(jq -r '.outcomes[0].report.proposals[0].state' "$COMMIT_OUT") $(pv_state "$PID_B")"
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

judge() {
  local before=$1 after=$2 metrics
  VERDICT_STATUS=fail
  metrics=$(aggregate_metrics)
  if [[ "$before" != "$after" ]]; then
    VERDICT_REASON="host-workspace-touched"
  elif [[ "$(jq -r '.failedChecks' <<<"$metrics")" != "0" ]]; then
    VERDICT_REASON="failed-checks: $(jq -r '.failedCheckIds | .[0:5] | join(",")' <<<"$metrics")"
  elif [[ "$(jq -r '.cannotDecide' <<<"$metrics")" != "0" ]]; then
    VERDICT_STATUS=cannot-decide
    VERDICT_REASON="undecided-checks"
  elif [[ "$(jq -r '.cycles' <<<"$metrics")" != "$CYCLE_COUNT" || "$(jq -r '.stepTypesCovered' <<<"$metrics")" != "${#STEP_TYPES[@]}" ]]; then
    VERDICT_REASON="cycle-coverage"
  elif [[ "$(jq -r '.sourceChangedReads' <<<"$metrics")" != "$CYCLE_COUNT" || "$(jq -r '.wrongRegenerationRefusals' <<<"$metrics")" != "3" ]]; then
    VERDICT_REASON="step-coverage"
  elif [[ "$(jq -r '.mismatchRefusals' <<<"$metrics")" != "$(jq -r '.stepTypes.vi // 0' <<<"$metrics")" ]]; then
    VERDICT_REASON="mismatch-coverage"
  elif [[ "$(jq -r '.proposalsLanded' <<<"$metrics")" != "$(jq -r '(.stepTypes.i // 0) + (.stepTypes.iv // 0) + (.stepTypes.vii // 0)' <<<"$metrics")" ]]; then
    VERDICT_REASON="landing-coverage"
  else
    VERDICT_STATUS=pass
    VERDICT_REASON=""
  fi
}

main() {
  local before after index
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
  judge "$before" "$after"
  if [[ "$VERDICT_STATUS" == "fail" ]]; then
    log "fail: $VERDICT_REASON"
  fi
}

trap 'code=$?; trap - EXIT; if [[ "$code" -ne 0 && "$FINISHED" -eq 0 ]]; then log "internal error, exit status $code"; emit_summary cannot-decide infra; fi' EXIT
main "$@"
emit_summary "$VERDICT_STATUS" "$VERDICT_REASON"
