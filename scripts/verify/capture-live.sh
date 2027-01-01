#!/usr/bin/env bash
set -u

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source-path=SCRIPTDIR source=../accept/lib.sh
. "$here/../accept/lib.sh"
accept_withhold
accept_onsignals V-19
root="$(accept_root)"
tier=nightly
out=""
rest=()

usage() {
  cat >&2 <<USAGE
usage: $0 --harness claude-code|codex [--tier nightly|gate] [--live] [--out <dir>] [--history <file>]
          [--claude <bin>] [--codex <bin>] [--model <name>] [--date <yyyy-mm-dd>]
          [--judge [--after <yyyy-mm-dd>]]

Nightly sends 20 scripted prompts and judges the last 14 nights of the history file pooled.
Gate sends 200 and runs the three induced non-capture cases. A live run answers cannot-decide
without --live, NAPL_LIVE_TOKEN_CAP and a credential for the harness. A harness that is below
standins/ or whose --version does not answer as that harness does gives the rig id V-19-standin.
USAGE
  exit 2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tier) tier="${2:-}"; shift 2 || usage ;;
    --out) out="${2:-}"; shift 2 || usage ;;
    --live|--judge) rest+=("$1"); shift ;;
    --harness|--claude|--codex|--model|--history|--date|--after)
      [ "$#" -ge 2 ] || usage
      rest+=("$1" "$2"); shift 2 ;;
    *) usage ;;
  esac
done
case "$tier" in nightly|gate) ;; *) usage ;; esac

command -v node >/dev/null 2>&1 || accept_undecided V-19 "tool-absent:node"
command -v git >/dev/null 2>&1 || accept_undecided V-19 "tool-absent:git"
[ -n "$out" ] || out="$root/target/rigs/capture-live"
mkdir -p "$out" || exit 2
out="$(cd "$out" && pwd)"
napl="${NAPL_BIN:-}"
if [ -z "$napl" ]; then
  accept_build V-19 "$root" "$out/build.log"
  napl="$(accept_napl "$root")"
fi
NAPL_REV="${NAPL_REV:-$(git -C "$root" rev-parse HEAD 2>/dev/null || true)}"
export NAPL_REV
accept_release

exec node --experimental-strip-types --no-warnings "$here/capture-live.ts" \
  --tier "$tier" --out "$out" --napl "$napl" ${rest[@]+"${rest[@]}"}
