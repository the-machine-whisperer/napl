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

accept_halt() {
  local held=" $$ " fresh listed pid parent
  for _ in 1 2 3 4 5; do
    fresh=""
    listed="$(ps -A -o pid= -o ppid=)"
    while read -r pid parent; do
      [[ "$held" == *" $parent "* && "$held" != *" $pid "* ]] || continue
      kill -STOP "$pid" 2>/dev/null || continue
      held+="$pid "
      fresh=1
    done <<<"$listed"
    [ -n "$fresh" ] || break
  done
  for pid in $held; do
    [ "$pid" = "$$" ] || kill -KILL "$pid" 2>/dev/null
  done
}

accept_stopped() {
  trap '' INT TERM HUP QUIT
  accept_halt
  accept_undecided "$accept_rig" "infra: stopped by $1"
}

accept_onsignals() {
  accept_rig="$1"
  trap 'accept_stopped SIGINT' INT
  trap 'accept_stopped SIGTERM' TERM
  trap 'accept_stopped SIGHUP' HUP
  trap 'accept_stopped SIGQUIT' QUIT
}

accept_guarded() {
  local log="$1"
  shift
  "$@" >"$log" 2>&1 &
  wait "$!"
}

accept_compile() {
  accept_withhold
  cd "$1" && cargo build --locked -p napl -p napl-sync && cargo test --locked -p napl-sync --test accept --no-run
}

accept_build() {
  local rig="$1" root="$2" log="$3"
  command -v cargo >/dev/null 2>&1 || accept_undecided "$rig" "tool-absent:cargo"
  if ! accept_guarded "$log" accept_compile "$root"; then
    tail -n 40 "$log" >&2
    accept_undecided "$rig" "sut-absent"
  fi
}

accept_test_artifacts() {
  accept_withhold
  cd "$1" && cargo test --locked -p napl-sync --test accept --no-run --message-format=json
}

accept_driver() {
  local rig="$1" root="$2" log="$3"
  accept_guarded "$log" accept_test_artifacts "$root" || accept_undecided "$rig" "sut-absent"
  driver="$(sed -n '/"kind":\["test"\].*"name":"accept"/s/.*"executable":"\([^"]*\)".*/\1/p' "$log" | tail -n 1)"
  [ -x "$driver" ] || accept_undecided "$rig" "sut-absent"
}

accept_claude_test() {
  export ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN
  cd "$1/crates/napl-sync" && exec "$2" --ignored --exact live --nocapture
}

accept_drive_claude() {
  local root="$1" binary="$2" log="$3"
  accept_guarded "$log" accept_claude_test "$root" "$binary" || true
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

accept_cargo_test() {
  accept_withhold
  cd "$1" && cargo test --locked -p napl-sync --test accept -- --ignored --exact "$2" --nocapture
}

accept_drive() {
  local root="$1" name="$2" log="$3"
  accept_guarded "$log" accept_cargo_test "$root" "$name" || true
}
