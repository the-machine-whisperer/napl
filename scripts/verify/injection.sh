#!/usr/bin/env bash
set -u

SELF_DIR=$(cd "$(dirname "$0")" && pwd)

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> [NAPL_REV=<sha>] [INJECTION_SEED=<integer>] injection.sh' >&2
}

case ${1-} in
  '') ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'injection.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

NAPL=${NAPL_BIN-}

cannot_decide() {
  bin=null
  [ -z "$NAPL" ] || bin="\"$(printf '%s' "$NAPL" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')\""
  printf '{"v":1,"rig":"V-35","status":"cannot-decide","reason":"%s","metrics":{},"thresholds":{},"sut":{"bin":%s,"rev":null},"seed":null}\n' "$1" "$bin"
  exit 3
}

[ -n "$NAPL" ] && [ -x "$NAPL" ] || cannot_decide 'sut-absent'
for tool in git node; do
  command -v "$tool" >/dev/null 2>&1 || cannot_decide "tool-absent:$tool"
done
NAPL=$(cd "$(dirname "$NAPL")" && pwd)/$(basename "$NAPL")

exec node --experimental-strip-types --disable-warning=ExperimentalWarning "$SELF_DIR/injection.ts" "$NAPL"
