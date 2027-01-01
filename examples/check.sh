#!/usr/bin/env bash
set -u

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> [NAPL_REV=<sha>] examples/check.sh [--self-test]' >&2
}

self_test=
case ${1-} in
  '') ;;
  --self-test) self_test=1 ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'check.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

SELF_DIR=$(cd "$(dirname "$0")" && pwd)
EXAMPLES=${EXAMPLES_DIR:-$SELF_DIR}
NAPL=${NAPL_BIN-}

cannot_decide() {
  printf '{"v":1,"rig":"G-08.12","status":"cannot-decide","reason":"%s","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}\n' "$1"
  exit 3
}

[ -n "$NAPL" ] && [ -x "$NAPL" ] || cannot_decide 'sut-absent'
for tool in git jq cargo; do
  command -v "$tool" >/dev/null 2>&1 || cannot_decide "tool-absent:$tool"
done
NAPL_DIR=$(cd "$(dirname "$NAPL")" && pwd)
NAPL=$NAPL_DIR/$(basename "$NAPL")

work=$(mktemp -d) || cannot_decide 'infra'
trap 'rm -rf "$work"' EXIT

expected() {
  case $1 in
    code-first)
      printf '%s\n' \
        '"outcome":"installed"' \
        '"sentence":"pricing#discounts/' \
        '"type":"uncovered-change"' \
        'napl precommit: code-unexplained: pricing/cart.py'
      ;;
    spec-as-source)
      printf '%s\n' \
        '"derivedProjections":["src/lib.rs"]' \
        '"pending":true' \
        'test never_takes_more_than_half_off ... ok' \
        '"ordinal":1'
      ;;
    codex-exec)
      printf '%s\n' \
        '"preview":"Add a farewell function to greet.py."' \
        '"preview":"Add a docstring to every function in greet.py."' \
        '"kind":"changes","paths":["greet.py"]' \
        '"tool":{"name":"file_change","paths":["greet.py"]}' \
        '"tool":{"name":"command_execution","paths":[]}'
      ;;
  esac
}

commands_of() {
  awk '/^```bash$/ { inside = 1; next } /^```$/ { inside = 0 } inside' "$1"
}

stand_in() {
  mkdir -p "$work/bin"
  cat >"$work/bin/codex" <<'EOF'
#!/bin/sh
if [ "$1 $2 $3 $4" != 'exec --json --sandbox workspace-write' ] || [ "$#" -ne 5 ]; then
  echo "stand-in codex: unexpected arguments: $*" >&2
  exit 2
fi
exec ./stand-in-codex.sh
EOF
  chmod 755 "$work/bin/codex"
}

run_sample() {
  name=$1
  box=$work/$name
  mkdir -p "$box/checkout/examples" "$box/home" "$box/data"
  cp -R "$EXAMPLES/$name" "$box/checkout/examples/$name"
  { printf 'set -eo pipefail\nset -v\n'; commands_of "$EXAMPLES/$name/README.md"; } >"$box/commands.sh"
  (
    cd "$box/checkout" || exit 1
    RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
    CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
    export RUSTUP_HOME CARGO_HOME
    export HOME="$box/home" XDG_DATA_HOME="$box/data" CARGO_TARGET_DIR="$box/target"
    export PATH="$work/bin:$NAPL_DIR:$PATH"
    export GIT_CONFIG_NOSYSTEM=1 GIT_AUTHOR_NAME=reader GIT_AUTHOR_EMAIL=reader@example.invalid
    export GIT_COMMITTER_NAME=reader GIT_COMMITTER_EMAIL=reader@example.invalid
    unset CODEX
    bash --noprofile --norc "$box/commands.sh"
  ) >"$box/log" 2>&1
  code=$?
  printf '== %s (exit %s)\n' "$name" "$code"
  cat "$box/log"
  grep -rh . "$box/data" >"$box/events" 2>/dev/null
  [ "$code" -eq 0 ] || fault "$name: a command of the README exited $code"
  [ -n "$(expected "$name")" ] || fault "$name: nothing is expected of this sample"
  while IFS= read -r want; do
    grep -qF -- "$want" "$box/log" "$box/events" || fault "$name: never printed or recorded: $want"
  done < <(expected "$name")
}

faults=()
fault() {
  faults+=("$1")
}

planted() {
  rm -rf "$work/planted"
  cp -R "$EXAMPLES" "$work/planted"
  sed -i.bak "$2" "$work/planted/$1"
  rm "$work/planted/$1.bak"
  EXAMPLES_DIR="$work/planted" NAPL_BIN="$NAPL" bash "$SELF_DIR/check.sh" >"$work/planted.log" 2>&1
  got=$?
  printf 'self-test: %s: exit %s, wanted 1: %s\n' "$3" "$got" "$(tail -n 1 "$work/planted.log" | jq -r '.metrics.faults[0] // .reason')"
  [ "$got" -eq 1 ] || fault "self-test: $3 was not caught"
}

if [ -n "$self_test" ]; then
  planted code-first/README.md 's/^napl commit$/napl commit --nope/' 'a README command that fails'
  planted code-first/README.md '/^printf .*shipping/d' 'a step that no longer shows what it claims'
  planted codex-exec/codex-capture.sh 's/^send prompt$/:/' 'a capture script that drops the prompt'
  planted codex-exec/codex-capture.sh 's/--sandbox workspace-write/--full-auto/' 'a codex flag the sample does not document'
  planted spec-as-source/src/pricing.rs 's/percent \/ 100/percent \/ 10/' 'sample code that fails its own test'
  NAPL_BIN="$work/absent" bash "$SELF_DIR/check.sh" >"$work/absent.log" 2>&1
  got=$?
  printf 'self-test: no napl binary: exit %s, wanted 3\n' "$got"
  [ "$got" -eq 3 ] || fault 'self-test: an absent binary did not answer cannot-decide'
  samples=0
  commands=0
else
  stand_in
  samples=0
  commands=0
  for readme in "$EXAMPLES"/*/README.md; do
    [ -f "$readme" ] || continue
    name=$(basename "$(dirname "$readme")")
    run_sample "$name"
    samples=$((samples + 1))
    commands=$((commands + $(commands_of "$readme" | grep -c .)))
  done
  [ "$samples" -ge 3 ] || fault "only $samples samples with a README, at least 3 are kept"
fi

status=pass
[ "${#faults[@]}" -eq 0 ] || status=fail
rev=${NAPL_REV-}
printf '%s' "$rev" | grep -Eq '^[0-9a-f]{7,40}$' || rev=
jq -cn --arg status "$status" --arg bin "$NAPL" --arg rev "$rev" --argjson samples "$samples" --argjson lines "$commands" \
  '{v: 1, rig: "G-08.12", status: $status,
    reason: (if $status == "pass" then null else $ARGS.positional[0] end),
    metrics: {samples: $samples, commandLines: $lines, faults: $ARGS.positional},
    thresholds: {faults: 0},
    sut: {bin: $bin, rev: (if $rev == "" then null else $rev end)},
    seed: null}' --args ${faults[@]+"${faults[@]}"}
[ "$status" = pass ]
