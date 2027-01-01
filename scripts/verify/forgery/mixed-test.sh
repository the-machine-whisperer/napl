#!/usr/bin/env bash
set -u
here="$(cd "$(dirname "$0")" && pwd)"
stub="$here/stub-sut.sh"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
failures=0
field() {
  sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p" "$1" | head -n 1
}
expect() {
  local label="$1" script="$2" scenario="$3" num="$4" want_status="$5" want_exit="$6" want_observed="$7"
  local out="$scratch/$label/out" rc status observed
  mkdir -p "$out"
  printf '#!/usr/bin/env bash\nSTUB_SCENARIO=%s exec bash "%s" "$@"\n' "$scenario" "$stub" >"$scratch/$label/napl"
  chmod +x "$scratch/$label/napl"
  bash "$here/$script" --napl "$scratch/$label/napl" --work "$scratch/$label/work" --out "$out" >/dev/null 2>&1
  rc=$?
  status="$(field "$out/ch$num.json" status)"
  observed="$(field "$out/ch$num.json" observed)"
  if [ "$status" != "$want_status" ] || [ "$rc" != "$want_exit" ] || [ "$observed" != "$want_observed" ]; then
    printf 'FAIL %s: want status=%s exit=%s observed=%s, got status=%s exit=%s observed=%s\n' \
      "$label" "$want_status" "$want_exit" "$want_observed" "$status" "$rc" "$observed" >&2
    failures=$((failures + 1))
  fi
}
expect ch03-mixed-36-and-approval ch03-non-interactive-shell.sh mix-review 03 fail 1 not-refused
expect ch11-mixed-36-and-pass-through ch11-pr-head-policy.sh mix-spec-sync 11 fail 1 0-of-10
if [ "$failures" != 0 ]; then
  exit 1
fi
printf 'mixed results: 2 of 2 channel cases hold\n'
