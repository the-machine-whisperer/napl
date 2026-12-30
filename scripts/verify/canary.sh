#!/usr/bin/env bash
set -u

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> NAPL_SYNC_BIN=<napl-sync> [NAPL_REV=<sha>] canary.sh --local | --hosted | --ingress' >&2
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
if [ "$#" -ne 1 ]; then
  usage
  exit 2
fi

RIG="V-22"
export RIG
# shellcheck source=scripts/verify/canary-lib.sh
. "$(dirname "$0")/canary-lib.sh"

[ "$mode" = --local ] || cannot_decide "sut-absent: no hosted service exists, and $mode needs one"

prepare
trap 'rm -rf "$WORK"' EXIT
judge_with canary_local
