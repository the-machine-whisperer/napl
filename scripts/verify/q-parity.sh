#!/usr/bin/env bash
set -u

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> NAPL_SYNC_BIN=<napl-sync> NAPL_SYNC_API_BIN=<napl-sync-api> [NAPL_REV=<sha>] q-parity.sh [--self-test | --plant <fault>]' >&2
}

case ${1-} in
  '' | --self-test) expected=$# ;;
  --plant) expected=2 ;;
  -h | --help)
    usage
    exit 0
    ;;
  *) expected=-1 ;;
esac
if [ "$#" -ne "$expected" ]; then
  printf 'q-parity.sh: bad arguments: %s\n' "$*" >&2
  usage
  exit 2
fi

if ! command -v node >/dev/null 2>&1; then
  printf '%s\n' '{"v":1,"rig":"V-25","status":"cannot-decide","reason":"tool-absent:node","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}'
  exit 3
fi
exec node --experimental-strip-types --no-warnings "$(dirname "$0")/q-parity.ts" "$@"
