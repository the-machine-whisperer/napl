#!/usr/bin/env bash
set -u

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
. "$here/lib.sh"
accept_withhold
accept_onsignals V-20-live
root="$(accept_root)"
max=""
scenario=""
model=""
claude=""
out="$root/target/rigs/accept-live"

usage() {
  cat >&2 <<USAGE
usage: $0 --max-usd <amount> [--scenario reversal|ten-prompts] [--model <name>] [--claude <bin>] [--out <dir>]

Runs the reversal and ten-prompt scenarios against real \`claude -p\`, which costs money.
There is no default run: --max-usd is required and is passed on to every claude call
as the budget that is left. Run it from a plain terminal; claude does not nest.
USAGE
  exit 2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --max-usd) max="${2:-}"; shift 2 || usage ;;
    --scenario) scenario="${2:-}"; shift 2 || usage ;;
    --model) model="${2:-}"; shift 2 || usage ;;
    --claude) claude="${2:-}"; shift 2 || usage ;;
    --out) out="${2:-}"; shift 2 || usage ;;
    *) usage ;;
  esac
done
[[ "$max" =~ ^[0-9]+(\.[0-9]+)?$ ]] || usage
[[ "$max" =~ ^0*(\.0*)?$ ]] && usage
case "$scenario" in
  "" | reversal | ten-prompts) ;;
  *) usage ;;
esac

if [ -z "$claude" ]; then
  claude="$(command -v claude)" || accept_undecided V-20-live "tool-absent:claude"
fi

mkdir -p "$out" || exit 2
out="$(cd "$out" && pwd)"
report="$out/live.jsonl"
rm -f "$report"

accept_build V-20-live "$root" "$out/build.log"

NAPL_ACCEPT_NAPL="$(accept_napl "$root")"
NAPL_ACCEPT_OUT="$report"
NAPL_ACCEPT_MAX_USD="$max"
NAPL_ACCEPT_SCENARIO="$scenario"
NAPL_ACCEPT_MODEL="$model"
NAPL_ACCEPT_CLAUDE="$claude"
NAPL_ACCEPT_REV="$(git -C "$root" rev-parse HEAD 2>/dev/null || true)"
export NAPL_ACCEPT_NAPL NAPL_ACCEPT_OUT NAPL_ACCEPT_MAX_USD NAPL_ACCEPT_SCENARIO NAPL_ACCEPT_MODEL NAPL_ACCEPT_CLAUDE NAPL_ACCEPT_REV

accept_driver V-20-live "$root" "$out/artifacts.log"
accept_drive_claude "$root" "$driver" "$out/driver.log"
accept_report V-20-live "$report" "$out/driver.log"
