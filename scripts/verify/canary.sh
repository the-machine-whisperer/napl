#!/usr/bin/env bash
set -u

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> NAPL_SYNC_BIN=<napl-sync> [NAPL_SYNC_API_BIN=<napl-sync-api>] [NAPL_REV=<sha>] canary.sh --local | --hosted | --ingress [--self-test | --fault <name>]' >&2
}

case ${1-} in
  --local | --hosted | --ingress) mode=$1 ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'canary.sh: take one of --local, --hosted and --ingress, not: %s\n' "${1-nothing}" >&2
    usage
    exit 2
    ;;
esac
extra=()
if [ "$mode" = --ingress ]; then
  case "${2-}" in
    '') [ "$#" -eq 1 ] || { usage; exit 2; } ;;
    --self-test) [ "$#" -eq 2 ] || { usage; exit 2; }
      extra=(--self-test) ;;
    --fault) [ "$#" -eq 3 ] || { usage; exit 2; }
      extra=(--fault "$3") ;;
    *) usage
      exit 2 ;;
  esac
elif [ "$#" -ne 1 ]; then
  usage
  exit 2
fi

RIG="V-22"
export RIG
# shellcheck source=scripts/verify/canary-lib.sh
. "$(dirname "$0")/canary-lib.sh"

[ "$mode" != --hosted ] || cannot_decide 'sut-absent: no host is named for the hosted service, and --hosted needs one'

if [ "$mode" = --ingress ]; then
  here="$(cd "$(dirname "$0")" && pwd)"
  for bin in NAPL_BIN NAPL_SYNC_BIN NAPL_SYNC_API_BIN; do
    [ -n "${!bin-}" ] && [ -x "${!bin}" ] || cannot_decide "sut-absent: $bin names no program"
  done
  for tool in git node initdb pg_ctl createdb psql; do
    command -v "$tool" >/dev/null 2>&1 || cannot_decide "tool-absent:$tool"
  done
  WORK=$(mktemp -d) || cannot_decide 'infra: no scratch directory'
  trap 'rm -rf "$WORK"' EXIT
  node --experimental-strip-types "$here/canary-ingress.ts" --napl "$(absolute "$NAPL_BIN")" \
    --sync "$(absolute "$NAPL_SYNC_BIN")" --api "$(absolute "$NAPL_SYNC_API_BIN")" --work "$WORK" \
    --rev "${NAPL_REV-}" "${extra[@]}" >"$WORK/line" 2>"$WORK/log"
  code=$?
  line=$(tail -n 1 "$WORK/line")
  case $line in
    '{"v":1,"rig":"V-22",'*) ;;
    *)
      tail -n 40 "$WORK/log" >&2
      cannot_decide "vacuous-run: the ingress rig reached no verdict (exit $code)"
      ;;
  esac
  printf '%s\n' "$line"
  exit "$code"
fi

prepare
trap 'rm -rf "$WORK"' EXIT
judge_with canary_local
