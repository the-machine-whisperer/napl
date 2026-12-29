#!/usr/bin/env bash
set -u

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> NAPL_SYNC_BIN=<napl-sync> [NAPL_REV=<sha>] blackhole.sh' >&2
}

case ${1-} in
  '') ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'blackhole.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

NAPL=${NAPL_BIN-}
SYNC=${NAPL_SYNC_BIN-}
ENDPOINT=https://192.0.2.1
NOT_COVERED='["review: a person approving at a terminal (both runs observe the same refusal)","a server that accepts the connection and never answers (the blackhole refuses at once)","hosts without unshare, such as macOS"]'
STEPS=0
DIFFERENCES=""
CONTROL=0
PROBES='"not-run"'

json_str() {
  printf '%s' "$1" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

finish() {
  status=$1
  reason=$2
  if [ -n "$reason" ]; then
    reason="\"$(json_str "$reason")\""
  else
    reason=null
  fi
  bin=null
  [ -z "$NAPL" ] || bin="\"$(json_str "$NAPL")\""
  rev=null
  [ -z "${NAPL_REV-}" ] || rev="\"$(json_str "$NAPL_REV")\""
  list=""
  for label in $DIFFERENCES; do
    list="$list${list:+,}\"$label\""
  done
  printf '{"v":1,"rig":"V-24","status":"%s","reason":%s,"metrics":{"steps":%s,"differences":[%s],"controlStepsFlagged":%s,"syncProbe":%s,"notCovered":%s},"thresholds":{"differences":0},"sut":{"bin":%s,"rev":%s},"seed":null}\n' \
    "$status" "$reason" "$STEPS" "$list" "$CONTROL" "$PROBES" "$NOT_COVERED" "$bin" "$rev"
  case $status in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}

[ -n "$NAPL" ] && [ -x "$NAPL" ] || finish cannot-decide 'sut-absent'
[ -n "$SYNC" ] && [ -x "$SYNC" ] || finish cannot-decide 'sut-absent'
for tool in git unshare setsid timeout env sed cmp; do
  command -v "$tool" >/dev/null 2>&1 || finish cannot-decide "tool-absent:$tool"
done
UNSHARE=$(command -v unshare)
SETSID=$(command -v setsid)
TIMEOUT=$(command -v timeout)
GIT=$(command -v git)
"$UNSHARE" --map-current-user --net true 2>/dev/null || finish cannot-decide 'tool-absent:unshare (no unprivileged network namespace on this host)'

NAPL=$(cd "$(dirname "$NAPL")" && pwd)/$(basename "$NAPL")
SYNC=$(cd "$(dirname "$SYNC")" && pwd)/$(basename "$SYNC")

WORK=$(mktemp -d) || finish cannot-decide 'infra: no scratch directory'
trap 'rm -rf "$WORK"' EXIT

mkdir -p "$WORK/real" "$WORK/planted"
ln -s "$NAPL" "$WORK/real/napl"
ln -s "$SYNC" "$WORK/real/napl-sync"
ln -s "$SYNC" "$WORK/planted/napl-sync"
cat >"$WORK/planted/napl" <<'EOF'
#!/usr/bin/env bash
if [ -n "${NAPL_SYNC_TOKEN-}" ] && ! timeout 5 bash -c 'exec 3<>/dev/tcp/192.0.2.1/443' 2>/dev/null; then
  exit 1
fi
exec "$(dirname "$0")/napl-real" "$@"
EOF
ln -s "$NAPL" "$WORK/planted/napl-real"
chmod +x "$WORK/planted/napl"

normalize() {
  sed -E \
    -e "s|$WORK/$SUITE|@WS|g" \
    -e 's/[0-9A-HJKMNP-TV-Z]{26}/@ULID/g' \
    -e 's/p-[0-9a-f]{16}/@PROPOSAL/g' \
    -e 's/[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+(Z|[+-][0-9:]+)?/@TIME/g' \
    -e 's/[0-9a-f]{12,}/@HASH/g'
}

in_suite() {
  extra=()
  wrap=()
  if [ "$MODE" = sync ]; then
    extra=(NAPL_SYNC_TOKEN=rig-token NAPL_SYNC_SERVER="$ENDPOINT" NAPL_SYNC_CREDENTIALS=file)
    wrap=("$UNSHARE" --map-current-user --net)
  fi
  (cd "$PROJECT" && env -i \
    PATH="$BINDIR:$(dirname "$GIT"):/usr/bin:/bin" LC_ALL=C \
    HOME="$SUITE_DIR/home" XDG_DATA_HOME="$SUITE_DIR/data" XDG_CONFIG_HOME="$SUITE_DIR/config" \
    GIT_CONFIG_NOSYSTEM=1 GIT_AUTHOR_NAME=rig GIT_AUTHOR_EMAIL=rig@example.invalid \
    GIT_COMMITTER_NAME=rig GIT_COMMITTER_EMAIL=rig@example.invalid \
    "${extra[@]}" "$SETSID" -w "${wrap[@]}" "$TIMEOUT" 60 "$@")
}

step() {
  label=$1
  input=$2
  shift 2
  printf '%s' "$input" | in_suite "$@" >"$SUITE_DIR/raw/$label" 2>"$SUITE_DIR/raw/$label.err"
  code=$?
  {
    printf 'exit=%s\n' "$code"
    normalize <"$SUITE_DIR/raw/$label"
    normalize <"$SUITE_DIR/raw/$label.err"
  } >"$SUITE_DIR/out/$label"
  printf '%s\n' "$label" >>"$SUITE_DIR/labels"
}

probe_sync() {
  [ "$MODE" = sync ] || return 0
  printf '' | in_suite napl-sync "$@" >"$SUITE_DIR/probe" 2>&1
  code=$?
  if [ "$code" -ne 34 ] || ! grep -q '"outcome":"unavailable"' "$SUITE_DIR/probe"; then
    PROBE_BAD="napl-sync $1 answered exit $code: $(head -c 200 "$SUITE_DIR/probe")"
  fi
}

mcp_call() {
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"rig","version":"0"}}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}"
}

payload() {
  printf '{"session_id":"s1","prompt_id":"t1","cwd":"%s"%s}' "$PROJECT" "$1"
}

run_suite() {
  SUITE=$1
  BINDIR=$2
  MODE=$3
  SUITE_DIR="$WORK/$SUITE"
  PROJECT="$SUITE_DIR/project"
  PROBE_BAD=""
  mkdir -p "$SUITE_DIR/home" "$SUITE_DIR/out" "$SUITE_DIR/raw" "$PROJECT/quote/src"
  : >"$SUITE_DIR/labels"
  printf '%s\n' '---' 'module: pricing' 'deps: []' 'targets: [rust]' '---' '# Pricing' '' 'A quote takes order lines.' '' '## Free shipping' '' 'Shipping is free from 10000 cents.' >"$PROJECT/quote/pricing.napl"
  printf '%s\n' '[package]' 'name = "quote"' 'version = "0.1.0"' 'edition = "2021"' >"$PROJECT/quote/Cargo.toml"
  printf '%s\n' 'pub const FREE_SHIPPING_FROM: u32 = 10000;' >"$PROJECT/quote/src/pricing.rs"
  in_suite git init -q </dev/null || return 1
  printf '%s\n' '.napl/remote.json' >>"$PROJECT/.git/info/exclude"
  step init '' napl init
  if [ "$MODE" = sync ] && [ -d "$PROJECT/.napl" ]; then
    printf '{"v":1,"server":"%s","project":"rig"}\n' "$ENDPOINT" >"$PROJECT/.napl/remote.json" || return 1
  fi
  step init-agent '' napl init --agent claude-code
  step init-git-hooks '' napl init --git-hooks
  step add '' napl add --module pricing
  step commit '' napl commit
  step git-commit '' sh -c 'git add -A && git commit -q -m base'
  probe_sync push
  step hook-session-start "$(payload ',"source":"startup"')" napl hook claude-code session-start
  step hook-prompt "$(payload ',"prompt":"Make free shipping start at 7500"')" napl hook claude-code prompt
  event=$(sed -n 's/.*this prompt is event \([0-9A-HJKMNP-TV-Z]\{26\}\).*/\1/p' "$SUITE_DIR/raw/hook-prompt" | head -n 1)
  step mcp-state "$(mcp_call napl_state '{"depth":"full"}')" napl mcp
  step hook-post-tool "$(payload ",\"tool_name\":\"Write\",\"tool_input\":{\"file_path\":\"$PROJECT/quote/src/pricing.rs\"}")" napl hook claude-code post-tool
  step mcp-propose "$(mcp_call napl_propose "{\"promptEventIds\":[\"$event\"],\"disposition\":\"amended\",\"module\":\"pricing\",\"ops\":[{\"op\":\"add-sentence\",\"section\":\"free-shipping\",\"text\":\"Shipping is free from 7500 cents.\"}]}")" napl mcp
  step hook-stop "$(payload '')" napl hook claude-code stop
  step proposal-list '' napl proposal list
  step status '' napl status
  step review '' napl review
  printf '%s\n' 'pub const CURRENCY: &str = "EUR";' >>"$PROJECT/quote/src/pricing.rs"
  step git-commit-with-proposal '' sh -c 'git add -A && git commit -q -m waiting'
  step commit-with-proposal '' napl commit
  step hook-session-end "$(payload ',"reason":"exit"')" napl hook claude-code session-end
  step status-after '' napl status
  probe_sync whoami
}

compare() {
  DIFFERENT=""
  while IFS= read -r label; do
    cmp -s "$WORK/plain/out/$label" "$WORK/$1/out/$label" || DIFFERENT="$DIFFERENT $label"
  done <"$WORK/plain/labels"
}

code_of() {
  head -n 1 "$WORK/plain/out/$1"
}

run_suite plain "$WORK/real" plain || finish cannot-decide 'infra: could not prepare the workspace without sync'
STEPS=$(wc -l <"$WORK/plain/labels" | tr -d ' ')
while IFS= read -r label; do
  want='exit=0'
  [ "$label" != review ] || want='exit=37'
  if [ "$(code_of "$label")" != "$want" ]; then
    sed -n '1,20p' "$WORK/plain/out/$label" >&2
    finish cannot-decide "vacuous-run: without sync the step $label answered $(code_of "$label"), so there is no healthy behaviour to compare with"
  fi
done <"$WORK/plain/labels"
grep -q '"outcome":"proposed"' "$WORK/plain/out/mcp-propose" || finish cannot-decide 'vacuous-run: without sync the proposal was not drafted'

run_suite control "$WORK/planted" sync || finish cannot-decide 'infra: could not prepare the control workspace'
compare control
for label in $DIFFERENT; do
  [ "$(head -n 1 "$WORK/control/out/$label")" = "$(code_of "$label")" ] || CONTROL=$((CONTROL + 1))
done
printf 'control: the planted napl opens a socket when sync is configured; flagged steps: %s\n' "$DIFFERENT"
[ "$CONTROL" -gt 0 ] || finish cannot-decide 'net-assert-control-unflagged'

run_suite sync "$WORK/real" sync || finish cannot-decide 'infra: could not prepare the workspace with sync'
if [ -n "$PROBE_BAD" ]; then
  PROBES="\"$(json_str "$PROBE_BAD")\""
  finish cannot-decide 'net-assert-control-unflagged'
fi
PROBES='"napl-sync push and whoami: unavailable, exit 34"'
compare sync
DIFFERENCES=$DIFFERENT
while IFS= read -r label; do
  printf 'step=%s without-sync=%s blackholed=%s\n' "$label" "$(code_of "$label")" "$(head -n 1 "$WORK/sync/out/$label")"
done <"$WORK/plain/labels"
if [ -n "$DIFFERENCES" ]; then
  for label in $DIFFERENCES; do
    printf '%s\n' "--- $label" >&2
    diff "$WORK/plain/out/$label" "$WORK/sync/out/$label" >&2
  done
  finish fail "with sync configured and the endpoint blackholed these steps behave differently:$DIFFERENCES"
fi
finish pass ''
