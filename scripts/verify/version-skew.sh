#!/usr/bin/env bash
set -u

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> [NAPL_OLD_BIN=<contract-4 napl>] [NAPL_SYNC_BIN=<napl-sync> NAPL_SYNC_API_BIN=<napl-sync-api>] [NAPL_REV=<sha>] version-skew.sh' >&2
}

case ${1-} in
  '') ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'version-skew.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

if ! command -v node >/dev/null 2>&1; then
  printf '%s\n' '{"v":1,"rig":"V-33","status":"cannot-decide","reason":"tool-absent:node","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}'
  exit 3
fi
exec node --experimental-strip-types --no-warnings "$(dirname "$0")/version-skew.ts"
