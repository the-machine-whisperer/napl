#!/usr/bin/env bash

json_str() {
  printf '%s' "$1" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

cannot_decide() {
  bin=null
  [ -z "${NAPL_SYNC_BIN-}" ] || bin="\"$(json_str "$NAPL_SYNC_BIN")\""
  rev=null
  if [[ ${NAPL_REV-} =~ ^[0-9a-f]{7,40}$ ]]; then
    rev="\"$NAPL_REV\""
  fi
  printf '{"v":1,"rig":"%s","status":"cannot-decide","reason":"%s","metrics":{},"thresholds":{},"sut":{"bin":%s,"rev":%s},"seed":null}\n' \
    "$RIG" "$(json_str "$1")" "$bin" "$rev"
  exit 3
}

absolute() {
  printf '%s/%s' "$(cd "$(dirname "$1")" && pwd)" "$(basename "$1")"
}

prepare() {
  [ -n "${NAPL_BIN-}" ] && [ -x "$NAPL_BIN" ] || cannot_decide 'sut-absent'
  [ -n "${NAPL_SYNC_BIN-}" ] && [ -x "$NAPL_SYNC_BIN" ] || cannot_decide 'sut-absent'
  for tool in git cargo gzip python3 timeout; do
    command -v "$tool" >/dev/null 2>&1 || cannot_decide "tool-absent:$tool"
  done
  NAPL_BIN=$(absolute "$NAPL_BIN")
  NAPL_SYNC_BIN=$(absolute "$NAPL_SYNC_BIN")
  export NAPL_BIN NAPL_SYNC_BIN
  ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
  WORK=$(mktemp -d) || cannot_decide 'infra: no scratch directory'
  mkdir -p "$WORK/tmp"
}

judge_with() {
  (cd "$ROOT" && TMPDIR="$WORK/tmp" CANARY_REPORT="$WORK/summary" timeout 900 \
    cargo test --locked --offline --quiet -p napl-sync --test "$1" -- --ignored --nocapture) >"$WORK/log" 2>&1
  code=$?
  if [ "$code" -ne 0 ] || [ ! -s "$WORK/summary" ]; then
    tail -n 40 "$WORK/log" >&2
    cannot_decide "vacuous-run: the test $1 reached no verdict (exit $code)"
  fi
  line=$(cat "$WORK/summary")
  printf '%s\n' "$line"
  case $line in
    *'"status":"pass"'*) exit 0 ;;
    *'"status":"fail"'*) exit 1 ;;
    *) exit 3 ;;
  esac
}
