#!/usr/bin/env bash
set -u

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
. "$here/lib.sh"
accept_withhold
accept_onsignals V-20
root="$(accept_root)"
tier=""
cell=""
out="$root/target/rigs/accept"

usage() {
  cat >&2 <<USAGE
usage: $0 --tier pr [--cell <substring>] [--out <dir>]
       $0 --tier nightly|weekly|gate [--live] [--cell <substring>] [--out <dir>] [--history <file>]
           [--claude <bin>] [--codex <bin>] [--claude-model <name>] [--codex-model <name>]
           [--person <program>] [--quarantine <file>] [--date <yyyy-mm-dd>] [--scripted <report>]
           [--judge [--after <yyyy-mm-dd>]]
       $0 --self-test

A live tier answers cannot-decide without --live, NAPL_LIVE_TOKEN_CAP and a credential for each
harness: ANTHROPIC_API_KEY or CLAUDE_CODE_OAUTH_TOKEN, CODEX_API_KEY or OPENAI_API_KEY.
Only a harness whose --version answers as Claude Code or Codex does, from outside standins/, and no
--person give the rig id V-20; any other run is V-20-standin. --person is for the rig's own workspaces.
USAGE
  exit 2
}

if [ "${1:-}" = --self-test ]; then
  command -v node >/dev/null 2>&1 || accept_undecided V-20 "tool-absent:node"
  exec node --experimental-strip-types --no-warnings "$here/judge.ts" --self-test
fi

rest=()
scripted=""
judging=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --tier) tier="${2:-}"; shift 2 || usage ;;
    --cell) cell="${2:-}"; shift 2 || usage ;;
    --out) out="${2:-}"; shift 2 || usage ;;
    --scripted) scripted="${2:-}"; shift 2 || usage ;;
    --live) rest+=("$1"); shift ;;
    --judge) rest+=("$1"); judging=1; shift ;;
    --claude|--codex|--claude-model|--codex-model|--person|--history|--quarantine|--date|--after)
      [ "$#" -ge 2 ] || usage
      rest+=("$1" "$2"); shift 2 ;;
    *) usage ;;
  esac
done

case "$tier" in
  pr)
    [ "${#rest[@]}" -eq 0 ] && [ -z "$scripted" ] || usage
    ;;
  nightly|weekly|gate)
    command -v node >/dev/null 2>&1 || accept_undecided V-20 "tool-absent:node"
    command -v git >/dev/null 2>&1 || accept_undecided V-20 "tool-absent:git"
    [ "$out" != "$root/target/rigs/accept" ] || out="$root/target/rigs/accept-$tier"
    mkdir -p "$out" || exit 2
    out="$(cd "$out" && pwd)"
    napl="${NAPL_BIN:-}"
    if [ -z "$napl" ]; then
      accept_build V-20 "$root" "$out/build.log"
      napl="$(accept_napl "$root")"
    fi
    NAPL_REV="${NAPL_REV:-$(git -C "$root" rev-parse HEAD 2>/dev/null || true)}"
    export NAPL_REV
    if [ "$tier" = gate ] && [ "$judging" = 0 ] && [ -z "$scripted" ]; then
      accept_guarded "$out/scripted.log" "$here/matrix.sh" --tier pr --out "$out/scripted"
      scripted="$out/scripted/matrix.jsonl"
    fi
    [ -z "$scripted" ] || rest+=(--scripted "$scripted")
    [ -z "$cell" ] || rest+=(--cell "$cell")
    accept_release
    exec node --experimental-strip-types --no-warnings "$here/tiers.ts" \
      --tier "$tier" --out "$out" --napl "$napl" ${rest[@]+"${rest[@]}"}
    ;;
  *) usage ;;
esac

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
