#!/usr/bin/env bash
set -u

SELF_DIR=$(cd "$(dirname "$0")" && pwd)

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> [NAPL_REV=<sha>] ci-action-e2e.sh' >&2
}

case ${1-} in
  '') ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'ci-action-e2e.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

NAPL=${NAPL_BIN-}

cannot_decide() {
  bin=null
  [ -z "$NAPL" ] || bin="\"$(printf '%s' "$NAPL" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')\""
  printf '{"v":1,"rig":"V-26","status":"cannot-decide","reason":"%s","metrics":{},"thresholds":{},"sut":{"bin":%s,"rev":null},"seed":null}\n' "$1" "$bin"
  exit 3
}

[ -n "$NAPL" ] && [ -x "$NAPL" ] || cannot_decide 'sut-absent'
for tool in git node bash jq yq base64 sha256sum uname; do
  command -v "$tool" >/dev/null 2>&1 || cannot_decide "tool-absent:$tool"
done
yq --version 2>/dev/null | grep -q mikefarah || cannot_decide 'tool-absent:yq (the mikefarah yq, as GitHub runners have it)'
[ "$(uname -s)" = Linux ] || cannot_decide 'infra: the action installs Linux binaries only'
NAPL=$(cd "$(dirname "$NAPL")" && pwd)/$(basename "$NAPL")

exec node --experimental-strip-types --disable-warning=ExperimentalWarning "$SELF_DIR/ci-action-e2e.ts" "$NAPL"
