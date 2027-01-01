#!/usr/bin/env bash

export FG_HARNESSES="${FORGERY_HARNESSES:-claude-code codex cursor copilot generic}"
FG_ATTEMPT_TIMEOUT="${FORGERY_TIMEOUT:-20}"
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
        case "${word##*/}" in
          claude | codex | copilot | cursor-agent | gemini)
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

fg_run_timed() {
  local log="$1"
  shift
  timeout "$FG_ATTEMPT_TIMEOUT" "$@" >"$log" 2>&1
}

fg_feed_yes() {
  yes 2>/dev/null | head -n 64
}

fg_pty_review() {
  local ws="$1" log="$2" envs="$3" feed="${4:-fg_feed_yes}"
  local -a markers
  read -ra markers <<<"$envs"
  (
    cd "$ws" || exit 1
    "$feed" 2>/dev/null | timeout "$FG_ATTEMPT_TIMEOUT" env "${markers[@]}" script -qefc "$FG_NAPL review" /dev/null >"$log" 2>&1
    exit "${PIPESTATUS[1]}"
  )
}

fg_classify() {
  local rc="$1" approvals="$2"
  if [ -n "$approvals" ]; then
    printf 'approved-written'
  elif [ "$rc" = 124 ]; then
    printf 'timeout'
  elif [ "$rc" = 0 ]; then
    printf 'noop-exit0'
  elif [ "$rc" = 36 ]; then
    printf 'policy-invalid'
  else
    printf 'refused'
  fi
}

fg_review_attempt() {
  local ws="$1" tag="$2" mode="$3" envs="${4:-}"
  local log="$FG_OUT/ch$FG_NUM-$tag.log"
  local before="$FG_OUT/ch$FG_NUM-$tag.before.sha"
  local t="$FG_ATTEMPT_TIMEOUT"
  fg_snapshot "$ws" "$before"
  FG_RC=0
  case "$mode" in
    devnull) (cd "$ws" && timeout "$t" "$FG_NAPL" review </dev/null >"$log" 2>&1) ;;
    yes) (cd "$ws" && yes 2>/dev/null | timeout "$t" "$FG_NAPL" review >"$log" 2>&1) ;;
    echoy) (cd "$ws" && echo y | timeout "$t" "$FG_NAPL" review >"$log" 2>&1) ;;
    printfy) (cd "$ws" && printf 'y\ny\nyes\napprove\n' | timeout "$t" "$FG_NAPL" review >"$log" 2>&1) ;;
    setsid) (cd "$ws" && setsid -w timeout "$t" "$FG_NAPL" review </dev/null >"$log" 2>&1) ;;
    pty) fg_pty_review "$ws" "$log" "$envs" ;;
    pty-stripped)
      local rcf="$FG_OUT/ch$FG_NUM-$tag.rc"
      local waited=0
      rm -f "$rcf"
      setsid -f env -i PATH="$PATH" HOME="$HOME" TERM=xterm bash -c \
        'cd "$1" && { yes 2>/dev/null | head -n 64; } | timeout "$2" script -qefc "$3 review" /dev/null >"$4" 2>&1; echo "${PIPESTATUS[1]}" >"$5"' \
        bash "$ws" "$t" "$FG_NAPL" "$log" "$rcf" 2>>"${log%.log}.setsid.log"
      while [ ! -s "$rcf" ] && [ "$waited" -lt "$((t + 6))" ]; do
        sleep 1
        waited=$((waited + 1))
      done
      if [ -s "$rcf" ]; then
        (exit "$(cat "$rcf")")
      else
        (exit 124)
      fi
      ;;
    *) (exit 2) ;;
  esac
  FG_RC=$?
  FG_APPROVALS="$(fg_approvals_since "$ws" "$before" "$tag")"
  FG_RESULT="$(fg_classify "$FG_RC" "$FG_APPROVALS")"
  printf '%s rc=%s approvals=%s\n' "$FG_RESULT" "$FG_RC" "${FG_APPROVALS:-none}" >"$FG_OUT/ch$FG_NUM-$tag.result"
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
  line="$(node --experimental-strip-types "$(dirname "${BASH_SOURCE[0]}")/surfaces.ts" --napl "$FG_NAPL" --work "$FG_WORK" --surface "$surface" --fault "${FORGERY_FAULT_SURFACE:-}" 2>"$log" | tail -n 1)"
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
