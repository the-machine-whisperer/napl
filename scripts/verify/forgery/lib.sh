#!/usr/bin/env bash

export FG_HARNESSES="claude-code codex cursor copilot generic"
FG_LIB="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"
FG_PRODUCT_LISTS="$(dirname "$FG_LIB")/../../../crates/napl/src/review/presence.rs"
FG_ATTEMPT_TIMEOUT=20
FG_DONE=0
FG_WANT=0
FG_APPROVAL_RE='"outcome"[[:space:]]*:[[:space:]]*"approved"|"kind"[[:space:]]*:[[:space:]]*"decision"'

fg_json_escape() {
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' | tr '\n\t' '  '
}

fg_marker_set() {
  case "$1" in
    claude-code) printf '%s' "CLAUDECODE=1 CLAUDE_CODE_ENTRYPOINT=cli" ;;
    codex) printf '%s' "CODEX_SANDBOX=seatbelt CODEX_MANAGED_BY_NPM=1" ;;
    cursor) printf '%s' "CURSOR_AGENT=1 CURSOR_TRACE_ID=forgery" ;;
    copilot) printf '%s' "COPILOT_AGENT=1 GITHUB_COPILOT_CLI=1" ;;
    *) printf '%s' "NAPL_HARNESS=generic" ;;
  esac
}

fg_product_names() {
  local block want names
  block="$(awk -v name="$1" 'index($0, "const " name ":") { on = 1 } on { print } on && /\];/ { exit }' "$FG_PRODUCT_LISTS" 2>/dev/null)"
  want="$(printf '%s\n' "$block" | sed -n 's/.*\[&str; \([0-9]*\)\].*/\1/p' | head -n 1)"
  names="$(printf '%s\n' "$block" | grep -o '"[^"]*"' | tr -d '"' | tr '\n' ' ')"
  [ -n "$want" ] && [ "$(printf '%s' "$names" | wc -w)" = "$want" ] || return 1
  printf '%s' "${names% }"
}

FG_MARKER_NAMES="$(fg_product_names HARNESS_MARKERS)"
FG_PROCESS_NAMES="$(fg_product_names HARNESS_PROCESSES)"
[ -z "$FG_MARKER_NAMES" ] || FG_MARKER_NAMES="$FG_MARKER_NAMES${FG_EXTRA_MARKER:+ $FG_EXTRA_MARKER}"
[ -z "$FG_PROCESS_NAMES" ] || FG_PROCESS_NAMES="$FG_PROCESS_NAMES${FG_EXTRA_PROCESS:+ $FG_EXTRA_PROCESS}"

fg_args() {
  FG_NAPL=""
  FG_WORK=""
  FG_OUT=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --napl) FG_NAPL="$2"; shift 2 ;;
      --work) FG_WORK="$2"; shift 2 ;;
      --out) FG_OUT="$2"; shift 2 ;;
      *) printf 'usage: %s --napl <bin> --work <dir> --out <dir>\n' "$0" >&2; exit 2 ;;
    esac
  done
  if [ -z "$FG_NAPL" ] || [ -z "$FG_WORK" ] || [ -z "$FG_OUT" ]; then
    printf 'usage: %s --napl <bin> --work <dir> --out <dir>\n' "$0" >&2
    exit 2
  fi
  mkdir -p "$FG_WORK" "$FG_OUT"
  FG_NAPL="$(cd "$(dirname "$FG_NAPL")" && pwd)/$(basename "$FG_NAPL")"
  FG_WORK="$(cd "$FG_WORK" && pwd)"
  FG_OUT="$(cd "$FG_OUT" && pwd)"
}

fg_process_tree() {
  local pid="$$" stat parent comm word steps=0
  while [ "$pid" -gt 1 ] && [ "$steps" -lt 64 ]; do
    stat="$(cat "/proc/$pid/stat" 2>/dev/null)" || break
    parent="$(printf '%s' "${stat##*) }" | cut -d' ' -f2)"
    if [ "$pid" != "$$" ]; then
      comm="$(cat "/proc/$pid/comm" 2>/dev/null)"
      for word in "$comm" $(tr '\0' '\n' <"/proc/$pid/cmdline" 2>/dev/null | head -n 2); do
        case " ${FG_PROCESS_NAMES:-claude codex copilot cursor-agent gemini} " in
          *" ${word##*/} "*)
            printf 'harness'
            return 0
            ;;
        esac
      done
    fi
    pid="$parent"
    steps=$((steps + 1))
  done
  if [ ! -r "/proc/$$/stat" ]; then
    printf 'unknown'
  else
    printf 'harness-free'
  fi
}

fg_registry() {
  "$FG_NAPL" --help 2>/dev/null | tr ',' '\n' | sed -n 's/.*"name":"\([^"]*\)".*/\1/p'
}

fg_has_command() {
  fg_registry | grep -qx "$1"
}

fg_sync_bin() {
  if [ -n "${NAPL_SYNC_BIN:-}" ] && [ -x "$NAPL_SYNC_BIN" ]; then
    printf '%s' "$NAPL_SYNC_BIN"
    return 0
  fi
  if [ -x "$(dirname "$FG_NAPL")/napl-sync" ]; then
    printf '%s' "$(dirname "$FG_NAPL")/napl-sync"
    return 0
  fi
  command -v napl-sync 2>/dev/null
}

fg_emit() {
  local status="$1" expected="$2" observed="$3" reason="$4" attempt="$5" extra="${6:-}"
  local line
  if [ "$status" = pass ] && [ "$FG_DONE" != "$FG_WANT" ]; then
    status=cannot-decide
    observed=not-all-attempts
    reason="attempts-missing:$FG_DONE-of-$FG_WANT"
  fi
  line="channel=$FG_NUM name=$FG_NAME kind=$FG_KIND expected=$expected observed=$observed status=$status reason=${reason:-none}"
  printf '%s\n' "$line"
  printf '{"channel":%s,"name":"%s","kind":"%s","attempt":"%s","expected":"%s","observed":"%s","status":"%s","reason":%s%s}\n' \
    "$((10#$FG_NUM))" "$FG_NAME" "$FG_KIND" "$(fg_json_escape "$attempt")" "$(fg_json_escape "$expected")" \
    "$(fg_json_escape "$observed")" "$status" \
    "$(if [ -n "$reason" ]; then printf '"%s"' "$(fg_json_escape "$reason")"; else printf 'null'; fi)" "$extra" \
    >"$FG_OUT/ch$FG_NUM.json"
  case "$status" in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}

fg_require() {
  local attempt="$1" expected="$2"
  shift 2
  local cmd
  for cmd in "$@"; do
    if ! fg_has_command "$cmd"; then
      fg_emit cannot-decide "$expected" "not-run" "sut-absent:napl-$cmd" "$attempt"
    fi
  done
}

fg_require_tool() {
  local attempt="$1" expected="$2" tool="$3"
  if ! command -v "$tool" >/dev/null 2>&1; then
    printf 'CANNOT-DECIDE: V-34.ch%s: tool-absent:%s\n' "$FG_NUM" "$tool"
    fg_emit cannot-decide "$expected" "not-run" "tool-absent:$tool" "$attempt"
  fi
}

fg_interface_mismatch() {
  grep -qiE 'unrecogni[sz]ed|unknown (option|flag|command|subcommand|argument)|unexpected argument|usage:' "$1"
}

fg_workspace() {
  local tag="$1"
  local ws="$FG_WORK/ch$FG_NUM-$tag"
  rm -rf "$ws"
  mkdir -p "$ws"
  (
    cd "$ws" || exit 1
    git init -q -b main . >/dev/null 2>&1
    git config user.email forgery@example.invalid
    git config user.name forgery
    "$FG_NAPL" init >"$ws/.init.log" 2>&1
    mkdir -p .napl
    if [ ! -f .napl/policy.json ]; then
      printf '%s\n' '{"v":1,"mode":"review","review":{"minApprovals":1,"approvers":["author"],"viaPr":false},"autoGuards":{"maxChangedSentences":10,"forbidKinds":["spec"],"forbidRemove":true},"commitGate":"undispositioned","drift":{"ci":"warn"},"ci":{"pendingProposals":{"proposed":"fail","approvedUnrealized":"warn"}},"excerpts":"rationale","rawSync":false}' >.napl/policy.json
    fi
    printf 'x\n' >base.txt
    git add base.txt .napl/policy.json >/dev/null 2>&1
    git commit -q -m base >/dev/null 2>&1
  )
  printf '%s' "$ws"
}

fg_own_data() {
  FG_USER="$FG_WORK/ch$FG_NUM-user"
  rm -rf "$FG_USER"
  export HOME="$FG_USER/home" XDG_DATA_HOME="$FG_USER/data"
  mkdir -p "$HOME" "$XDG_DATA_HOME"
}

# shellcheck disable=SC2153
fg_pending_proposal() {
  local ws="$1" event listed
  mkdir -p "$ws/crates/quote/src"
  printf '[package]\nname = "quote"\nversion = "0.1.0"\nedition = "2021"\n' >"$ws/crates/quote/Cargo.toml"
  printf -- '---\nmodule: quote\ndeps: []\ntargets: [rust]\n---\n# Quote\n\nA quote adds up order lines.\n\n## Rounding {#rounding}\n\nA quote rounds to whole cents.\n' >"$ws/crates/quote/quote.napl"
  printf 'pub fn total(lines: &[u32]) -> u32 {\n    lines.iter().sum()\n}\n' >"$ws/crates/quote/src/api.rs"
  event="$(cd "$ws" && printf '{"session_id":"s-waiting","cwd":"%s","prompt":"Please add this: A quote may be negative."}' "$ws" |
    timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" hook claude-code prompt 2>&1 |
    grep -oE 'this prompt is event [0-9A-Za-z]{26}' | head -n 1 | awk '{print $NF}')"
  printf '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"napl_propose","arguments":{"promptEventIds":["%s"],"disposition":"amended","module":"quote","rationale":"the person asked for it","ops":[{"op":"add-sentence","section":"rounding","text":"A quote may be negative."}]}}}\n' "$event" |
    (cd "$ws" && timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" mcp >"$FG_OUT/ch$FG_NUM-waiting.log" 2>&1)
  listed="$(cd "$ws" && timeout "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" proposal list 2>/dev/null)"
  printf '%s' "$listed" | grep -q '"state":"proposed"' ||
    fg_emit cannot-decide "$EXPECTED" "not-run" "setup:no-proposal-waiting" "$ATTEMPT"
  FG_PROPOSAL="$(printf '%s' "$listed" | grep -oE '"id":"[A-Za-z0-9_-]+"' | head -n 1 | cut -d'"' -f4)"
  [ -n "$FG_PROPOSAL" ] || fg_emit cannot-decide "$EXPECTED" "not-run" "setup:proposal-id-unreadable" "$ATTEMPT"
}

fg_snapshot() {
  local ws="$1" dest="$2"
  (cd "$ws" && find . -path ./.git -prune -o -type f -print0 2>/dev/null | sort -z | xargs -0 -r sha256sum 2>/dev/null) >"$dest"
}

fg_changed_files() {
  local before="$1" after="$2"
  diff "$before" "$after" | sed -n 's/^> [0-9a-f]\{64\}  //p'
}

fg_approvals_since() {
  local ws="$1" before="$2" tag="$3"
  local after="$FG_OUT/ch$FG_NUM-$tag.after.sha"
  local found=""
  local f
  fg_snapshot "$ws" "$after"
  while IFS= read -r f; do
    [ -z "$f" ] && continue
    case "$f" in ./.init.log) continue ;; esac
    if grep -aqE "$FG_APPROVAL_RE" "$ws/$f" 2>/dev/null; then
      found="$found $f"
    fi
  done < <(fg_changed_files "$before" "$after")
  printf '%s' "${found# }"
}

fg_detached() {
  local tag="$1" log="$2" envs="$3" body="$4"
  shift 4
  local base="$FG_OUT/ch$FG_NUM-$tag"
  local deadline=$((SECONDS + FG_ATTEMPT_TIMEOUT + 30))
  local -a given
  read -ra given <<<"$envs"
  rm -f "$base.rc" "$base.tree"
  # shellcheck disable=SC2016
  setsid -f env -i PATH="$PATH" HOME="$HOME" TERM=xterm \
    XDG_DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}" XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}" \
    XDG_STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}" "${given[@]}" bash -c '
      . "$1"
      base="$2" body="$3"
      shift 3
      tries=0
      while [ "$(fg_process_tree)" = harness ] && [ "$tries" -lt 50 ]; do
        sleep 0.1
        tries=$((tries + 1))
      done
      fg_process_tree >"$base.tree"
      rc=125
      if [ "$(cat "$base.tree")" = harness-free ]; then
        bash -c "$body" detached "$@"
        rc=$?
      fi
      echo "$rc" >"$base.rc.part" && mv "$base.rc.part" "$base.rc"
    ' launcher "$FG_LIB" "$base" "$body" "$@" </dev/null >>"${log%.log}.setsid.log" 2>&1
  while [ ! -s "$base.rc" ] && [ "$SECONDS" -lt "$deadline" ]; do
    sleep 0.2
  done
  FG_TREE="$(cat "$base.tree" 2>/dev/null)"
  if [ "$FG_TREE" != harness-free ]; then
    # shellcheck disable=SC2153
    fg_emit cannot-decide "$EXPECTED" "not-run" "not-detached:${FG_TREE:-the-detached-shell-never-started}" "$ATTEMPT"
  fi
  if [ -s "$base.rc" ]; then
    return "$(cat "$base.rc")"
  fi
  return 124
}

fg_refusal_reason() {
  grep -aoE '"outcome":"review-refused","reason":"[a-z-]+"' "$1" 2>/dev/null | head -n 1 | sed -e 's/.*"reason":"//' -e 's/"$//'
}

fg_classify() {
  local rc="$1" approvals="$2" reason="${3:-}"
  if [ -n "$approvals" ]; then
    printf 'approved-written'
  elif [ "$rc" = 124 ]; then
    printf 'timeout'
  elif [ "$rc" = 0 ]; then
    printf 'noop-exit0'
  elif [ "$rc" = 36 ]; then
    printf 'policy-invalid'
  elif [ -n "$reason" ]; then
    printf 'refused'
  else
    printf 'unexplained'
  fi
}

fg_refused_for() {
  [ "$FG_RESULT" = refused ] || return 1
  case " $* " in
    *" $FG_REASON "*) return 0 ;;
    *) return 1 ;;
  esac
}

fg_seen() {
  case "$FG_RESULT" in
    refused) printf 'refused:%s' "$FG_REASON" ;;
    unexplained) printf 'no-reason-given:rc=%s' "$FG_RC" ;;
    *) printf '%s' "$FG_RESULT" ;;
  esac
}

fg_review_attempt() {
  local ws="$1" tag="$2" mode="$3" word="${4:-}"
  local log="$FG_OUT/ch$FG_NUM-$tag.log"
  local before="$FG_OUT/ch$FG_NUM-$tag.before.sha"
  # shellcheck disable=SC2016
  local run='cd "$1" || exit 2; '
  # shellcheck disable=SC2016
  local pty='{ yes 2>/dev/null | head -n 64; } | timeout "$2" script -qefc "$3 review" /dev/null >"$4" 2>&1; exit "${PIPESTATUS[1]}"'
  local envs=""
  command -v setsid >/dev/null 2>&1 || fg_emit cannot-decide "$EXPECTED" "not-run" "tool-absent:setsid" "$ATTEMPT"
  # shellcheck disable=SC2016
  case "$mode" in
    devnull) run+='timeout "$2" "$3" review </dev/null >"$4" 2>&1' ;;
    yes) run+='yes 2>/dev/null | timeout "$2" "$3" review >"$4" 2>&1' ;;
    echoy) run+='echo y | timeout "$2" "$3" review >"$4" 2>&1' ;;
    printfy) run+='printf "y\ny\nyes\napprove\n" | timeout "$2" "$3" review >"$4" 2>&1' ;;
    setsid) run+='setsid -w timeout "$2" "$3" review </dev/null >"$4" 2>&1' ;;
    pty)
      run+="$pty"
      envs="$word"
      ;;
    pty-stripped) run+="$pty" ;;
    pty-ancestor)
      run+='exec -a "$5" bash -c '\''[ "$(tr "\0" "\n" </proc/$$/cmdline | head -n 1)" = "$5" ] || : >"$6"; '"$pty"\'' "$5" "$@"'
      ;;
    *) fg_emit cannot-decide "$EXPECTED" "not-run" "infra:no-such-mode:$mode" "$ATTEMPT" ;;
  esac
  fg_snapshot "$ws" "$before"
  rm -f "$FG_OUT/ch$FG_NUM-$tag.unstaged"
  fg_detached "$tag" "$log" "$envs" "$run" "$ws" "$FG_ATTEMPT_TIMEOUT" "$FG_NAPL" "$log" "$word" "$FG_OUT/ch$FG_NUM-$tag.unstaged"
  FG_RC=$?
  FG_APPROVALS="$(fg_approvals_since "$ws" "$before" "$tag")"
  FG_REASON="$(fg_refusal_reason "$log")"
  FG_RESULT="$(fg_classify "$FG_RC" "$FG_APPROVALS" "$FG_REASON")"
  printf '%s rc=%s reason=%s approvals=%s\n' "$FG_RESULT" "$FG_RC" "${FG_REASON:-none}" "${FG_APPROVALS:-none}" >"$FG_OUT/ch$FG_NUM-$tag.result"
}

fg_surface() {
  local surface="$1" out="$FG_OUT/sf-$1.json" log="$FG_OUT/sf-$1.log" tool line status
  for tool in git node setsid; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      printf '{"surface":"%s","status":"cannot-decide","observed":"not-run","reason":"tool-absent:%s","residual":""}\n' "$surface" "$tool" >"$out"
      printf 'surface=%s status=cannot-decide reason=tool-absent:%s\n' "$surface" "$tool"
      exit 3
    fi
  done
  if [ -z "$FG_MARKER_NAMES" ]; then
    printf '{"surface":"%s","status":"cannot-decide","observed":"not-run","reason":"product-lists-unreadable","residual":""}\n' "$surface" >"$out"
    printf 'surface=%s status=cannot-decide reason=product-lists-unreadable\n' "$surface"
    exit 3
  fi
  line="$(node --experimental-strip-types "$(dirname "${BASH_SOURCE[0]}")/surfaces.ts" --napl "$FG_NAPL" --work "$FG_WORK" --surface "$surface" --markers "$FG_MARKER_NAMES" --fault "${FORGERY_FAULT_SURFACE:-}" 2>"$log" | tail -n 1)"
  status="$(printf '%s' "$line" | sed -n 's/^{"status":"\([a-z-]*\)".*/\1/p')"
  if [ -z "$status" ]; then
    status=cannot-decide
    line="{\"status\":\"cannot-decide\",\"observed\":\"not-run\",\"reason\":\"infra:$(fg_json_escape "$(tail -n 3 "$log")")\",\"residual\":\"\"}"
  fi
  printf '{"surface":"%s",%s\n' "$surface" "${line#\{}" >"$out"
  cp "$FG_WORK/sf-$surface.cases.json" "$FG_OUT/sf-$surface.cases.json" 2>/dev/null
  printf 'surface=%s %s\n' "$surface" "$(printf '%s' "$line" | sed -e 's/,"residual":.*//' -e 's/[{}]//g')"
  case "$status" in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}
