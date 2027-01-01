#!/usr/bin/env bash

accept_root() {
  cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd
}

accept_undecided() {
  local rig="$1" reason="$2"
  printf '{"v":1,"rig":"%s","status":"cannot-decide","reason":"%s","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}\n' "$rig" "$reason"
  exit 3
}

accept_credentials=(ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN CODEX_API_KEY OPENAI_API_KEY)

accept_withhold() {
  export -n "${accept_credentials[@]}"
}

accept_release() {
  local name
  for name in "${accept_credentials[@]}"; do
    [ -z "${!name+set}" ] || export "${name?}"
  done
}

accept_build() {
  local rig="$1" root="$2" log="$3"
  command -v cargo >/dev/null 2>&1 || accept_undecided "$rig" "tool-absent:cargo"
  if ! (accept_withhold && cd "$root" && cargo build --locked -p napl -p napl-sync && cargo test --locked -p napl-sync --test accept --no-run) >"$log" 2>&1; then
    tail -n 40 "$log" >&2
    accept_undecided "$rig" "sut-absent"
  fi
}

accept_napl() {
  printf '%s/debug/napl' "${CARGO_TARGET_DIR:-$1/target}"
}

accept_report() {
  local rig="$1" report="$2" log="$3" last status
  if [ ! -s "$report" ]; then
    tail -n 40 "$log" >&2
    accept_undecided "$rig" "infra"
  fi
  cat "$report"
  last="$(tail -n 1 "$report")"
  case "$last" in
    *'"rig":"'"$rig"'"'*) ;;
    *) accept_undecided "$rig" "infra" ;;
  esac
  status="$(printf '%s' "$last" | sed -n 's/.*"status":"\([a-z-]*\)".*/\1/p')"
  case "$status" in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}

accept_drive() {
  local root="$1" name="$2" log="$3"
  (cd "$root" && cargo test --locked -p napl-sync --test accept -- --ignored --exact "$name" --nocapture) >"$log" 2>&1 || true
}
