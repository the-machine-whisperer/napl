#!/usr/bin/env bash
set -u

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source-path=SCRIPTDIR source=lib.sh
. "$here/lib.sh"
flow=""
harness=""
mode=""
policy=""
driver=""
rest=()

usage() {
  cat >&2 <<USAGE
usage: $0 --flow cf|sas --harness claude-code|codex|cursor|copilot|mcp-only-claude-code|mcp-only-codex
          --mode solo|team --policy review|auto --driver scripted|live [options of matrix.sh]
USAGE
  exit 2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --flow) flow="${2:-}"; shift 2 || usage ;;
    --harness) harness="${2:-}"; shift 2 || usage ;;
    --mode) mode="${2:-}"; shift 2 || usage ;;
    --policy) policy="${2:-}"; shift 2 || usage ;;
    --driver) driver="${2:-}"; shift 2 || usage ;;
    --live) rest+=("$1"); shift ;;
    --*) [ "$#" -ge 2 ] || usage; rest+=("$1" "$2"); shift 2 ;;
    *) usage ;;
  esac
done

case "$flow" in
  cf) flow=code-first ;;
  sas) flow=spec-as-source ;;
  *) usage ;;
esac
case "$harness" in claude-code|codex|cursor|copilot|mcp-only-claude-code|mcp-only-codex) ;; *) usage ;; esac
case "$mode" in solo|team) ;; *) usage ;; esac
case "$policy" in review|auto) ;; *) usage ;; esac

name="$flow/$harness/$mode/$policy"
case "$driver" in
  scripted)
    exec "$here/matrix.sh" --tier pr --cell "$name" ${rest[@]+"${rest[@]}"}
    ;;
  live)
    case "$harness" in
      cursor|copilot) accept_undecided V-20 "manual-cell" ;;
      mcp-only-*) tier=weekly ;;
      *) if [ "$policy" = auto ]; then tier=weekly; else tier=nightly; fi ;;
    esac
    exec "$here/matrix.sh" --tier "$tier" --cell "$name" ${rest[@]+"${rest[@]}"}
    ;;
  *) usage ;;
esac
