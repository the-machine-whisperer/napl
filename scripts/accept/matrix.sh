#!/usr/bin/env bash
set -u

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
. "$here/lib.sh"
root="$(accept_root)"
tier=""
cell=""
out="$root/target/rigs/accept"

usage() {
  printf 'usage: %s --tier pr [--cell <substring>] [--out <dir>]\n' "$0" >&2
  exit 2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tier) tier="${2:-}"; shift 2 || usage ;;
    --cell) cell="${2:-}"; shift 2 || usage ;;
    --out) out="${2:-}"; shift 2 || usage ;;
    *) usage ;;
  esac
done
[ "$tier" = pr ] || usage

mkdir -p "$out" || exit 2
out="$(cd "$out" && pwd)"
report="$out/matrix.jsonl"
rm -f "$report"

accept_build V-20 "$root" "$out/build.log"

NAPL_ACCEPT_NAPL="$(accept_napl "$root")"
NAPL_ACCEPT_OUT="$report"
NAPL_ACCEPT_CELL="$cell"
NAPL_ACCEPT_REV="$(git -C "$root" rev-parse HEAD 2>/dev/null || true)"
export NAPL_ACCEPT_NAPL NAPL_ACCEPT_OUT NAPL_ACCEPT_CELL NAPL_ACCEPT_REV

accept_drive "$root" matrix "$out/driver.log"
accept_report V-20 "$report" "$out/driver.log"
