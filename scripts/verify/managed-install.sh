#!/usr/bin/env bash
set -u

SELF_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$SELF_DIR/../.." && pwd)

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> [NAPL_REV=<sha>] [CLAUDE_BIN=] [PREK_BIN=] [HUSKY_BIN=] [LEFTHOOK_BIN=] managed-install.sh' >&2
}

case ${1-} in
  '') ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'managed-install.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

NAPL=${NAPL_BIN-}
PARTS=""
FAILED=""
ABSENT=""
DETAIL=""
NOT_COVERED='["a signed-in Claude Code session firing the plugin hooks","a Codex session loading and trusting the snippets","a managed fleet install"]'

json_str() {
  printf '%s' "$1" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

json_list() {
  out=""
  for item in $1; do
    out="$out${out:+,}\"$(json_str "$item")\""
  done
  printf '[%s]' "$out"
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
  printf '{"v":1,"rig":"V-42","status":"%s","reason":%s,"metrics":{"parts":{%s},"failed":%s,"absent":%s,"notCovered":%s},"thresholds":{"failed":0,"absent":0},"sut":{"bin":%s,"rev":%s},"seed":null}\n' \
    "$status" "$reason" "$PARTS" "$(json_list "$FAILED")" "$(json_list "$ABSENT")" "$NOT_COVERED" "$bin" "$rev"
  case $status in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}

record() {
  printf 'part=%s status=%s detail=%s\n' "$1" "$2" "$3"
  PARTS="$PARTS${PARTS:+,}\"$1\":\"$2\""
  [ "$2" != fail ] || FAILED="$FAILED $1"
}

part() {
  if [ "$2" -eq 0 ]; then
    record "$1" pass "$DETAIL"
  else
    record "$1" fail "$DETAIL"
  fi
}

flagged() {
  [ "$2" -ne 0 ] || finish cannot-decide "infra: the planted fault for $1 was not reported"
  printf 'control=%s flagged: %s\n' "$1" "$DETAIL"
}

absent() {
  case " $ABSENT " in
    *" $1 "*) ;;
    *) ABSENT="$ABSENT $1" ;;
  esac
}

resolve() {
  if [ -n "$1" ]; then
    [ -x "$1" ] && printf '%s/%s' "$(cd "$(dirname "$1")" && pwd)" "$(basename "$1")"
  elif command -v "$2" >/dev/null 2>&1; then
    command -v "$2"
  elif [ -x "$ROOT/node_modules/.bin/$2" ]; then
    printf '%s' "$ROOT/node_modules/.bin/$2"
  fi
}

[ -n "$NAPL" ] && [ -x "$NAPL" ] || finish cannot-decide 'sut-absent'
NAPL=$(cd "$(dirname "$NAPL")" && pwd)/$(basename "$NAPL")
for tool in git python3 timeout env sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || finish cannot-decide "tool-absent:$tool"
done
python3 -I -c 'import tomllib' 2>/dev/null || finish cannot-decide 'tool-absent:tomllib (python 3.11 or newer)'

CLAUDE=$(resolve "${CLAUDE_BIN-}" claude)
PREK=$(resolve "${PREK_BIN-}" prek)
HUSKY=$(resolve "${HUSKY_BIN-}" husky)
LEFTHOOK=$(resolve "${LEFTHOOK_BIN-}" lefthook)
GIT=$(command -v git)
NODE=$(command -v node || true)
TOOL_PATH="$(dirname "$GIT")${NODE:+:$(dirname "$NODE")}:/usr/bin:/bin"
OFFLINE=()
if command -v unshare >/dev/null 2>&1 && unshare --map-current-user --net true 2>/dev/null; then
  OFFLINE=("$(command -v unshare)" --map-current-user --net)
fi

WORK=$(mktemp -d) || finish cannot-decide 'infra: no scratch directory'
trap 'rm -rf -- "${WORK:?}"' EXIT
mkdir -p "$WORK/real" "$WORK/planted" "$WORK/home"
ln -s "$NAPL" "$WORK/real/napl"
ln -s "$NAPL" "$WORK/planted/napl-real"
cat >"$WORK/planted/napl" <<'EOF'
#!/usr/bin/env bash
"$(dirname "$0")/napl-real" "$@"
code=$?
if [ "${1-}" = init ]; then
  for hook in .git/hooks/pre-commit .husky/pre-commit; do
    if [ -f "$hook" ]; then
      printf '#!/bin/sh\nexit 0\n' >"$hook"
    fi
  done
fi
exit "$code"
EOF
chmod +x "$WORK/planted/napl"

in_dir() {
  local dir bindir
  dir=$1
  bindir=$2
  shift 2
  (cd "$dir" && env -i PATH="$bindir:$TOOL_PATH" LC_ALL=C \
    HOME="$WORK/home" XDG_DATA_HOME="$WORK/data" XDG_CONFIG_HOME="$WORK/config" PREK_HOME="$WORK/prek" \
    GIT_CONFIG_NOSYSTEM=1 GIT_AUTHOR_NAME=rig GIT_AUTHOR_EMAIL=rig@example.invalid \
    GIT_COMMITTER_NAME=rig GIT_COMMITTER_EMAIL=rig@example.invalid RIG_MARK="$dir.mark" \
    timeout 60 "$@")
}

claude_in() {
  local config
  config=$1
  shift
  mkdir -p "$config"
  (cd "$WORK/home" && env -i PATH="$TOOL_PATH" HOME="$WORK/home" CLAUDE_CONFIG_DIR="$config" \
    DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
    "${OFFLINE[@]}" timeout 60 "$CLAUDE" "$@" </dev/null 2>&1)
}

check_validate() {
  local out code
  out=$(claude_in "$WORK/claude-validate" plugin validate "$1")
  code=$?
  DETAIL="claude plugin validate exit $code"
  [ "$code" -eq 0 ] && return 0
  printf '%s\n' "$out" >&2
  return 1
}

check_load() {
  local market config
  market="$WORK/market-$2"
  mkdir -p "$market/.claude-plugin"
  cp -R "$1" "$market/napl"
  printf '%s\n' '{"name":"rig","owner":{"name":"rig"},"plugins":[{"name":"napl","source":"./napl"}]}' >"$market/.claude-plugin/marketplace.json"
  config="$WORK/claude-$2"
  if ! claude_in "$config" plugin marketplace add "$market" >"$market.log" || ! claude_in "$config" plugin install napl@rig >>"$market.log"; then
    DETAIL='claude could not install the plugin from a scratch marketplace'
    cat "$market.log" >&2
    return 1
  fi
  claude_in "$config" plugin details napl@rig >"$market.details"
  if ! python3 -I - "$PLUGIN" "$market.details" <<'PY'; then
import json, pathlib, re, sys

plugin = pathlib.Path(sys.argv[1])
text = pathlib.Path(sys.argv[2]).read_text()
events = list(json.loads((plugin / "hooks/hooks.json").read_text())["hooks"])
servers = list(json.loads((plugin / ".mcp.json").read_text())["mcpServers"])
hooks = re.search(r"^\s*Hooks \((\d+)\)\s+(.*)$", text, re.M)
mcp = re.search(r"^\s*MCP servers \((\d+)\)\s+(.*)$", text, re.M)
if not hooks or int(hooks[1]) != len(events) or any(e not in re.split(r"[,\s]+", hooks[2]) for e in events):
    sys.exit("loaded hooks do not match hooks.json")
if not mcp or int(mcp[1]) != len(servers) or any(s not in mcp[2] for s in servers):
    sys.exit("loaded MCP servers do not match .mcp.json")
PY
    DETAIL='the loaded component inventory does not match the plugin files'
    cat "$market.details" >&2
    return 1
  fi
  DETAIL='claude lists the hooks and the MCP server after install'
}

check_hooks_run() {
  local hooks_file harness suffix count event command bare
  hooks_file=$1
  harness=$2
  suffix=$3
  python3 -I - "$hooks_file" >"$WORK/commands" <<'PY' || { DETAIL="$hooks_file does not parse"; return 1; }
import json, sys

for event, groups in json.load(open(sys.argv[1]))["hooks"].items():
    for group in groups:
        for hook in group["hooks"]:
            print(event, hook["command"], sep="\t")
PY
  count=0
  while IFS=$'\t' read -r event command; do
    bare=${command%"$suffix"}
    case $bare in
      "napl hook $harness "*) ;;
      *)
        DETAIL="unexpected hook command: $command"
        return 1
        ;;
    esac
    if ! printf '{"session_id":"s-%s","prompt_id":"t1","cwd":"%s","source":"startup","prompt":"check","tool_name":"Bash","tool_input":{"command":"ls"},"agent_id":"a1"}' "$harness" "$WORK/installed" |
      in_dir "$WORK/installed" "$WORK/real" sh -c "$bare" >"$WORK/hook.out" 2>"$WORK/hook.err"; then
      DETAIL="napl refuses the hook command: $bare"
      cat "$WORK/hook.err" >&2
      return 1
    fi
    case $event in
      SessionStart | UserPromptSubmit)
        if ! grep -q additionalContext "$WORK/hook.out"; then
          DETAIL="the $event hook answers no context: $bare"
          return 1
        fi
        ;;
    esac
    count=$((count + 1))
  done <"$WORK/commands"
  DETAIL="$count hook commands exit 0, and session start and prompt answer context"
  [ "$count" -eq 8 ]
}

check_same_hooks() {
  if python3 -I -c 'import json,sys; sys.exit(0 if json.load(open(sys.argv[1]))["hooks"] == json.load(open(sys.argv[2]))["hooks"] else 1)' "$1" "$2" 2>/dev/null; then
    DETAIL='same hooks as napl init writes'
    return 0
  fi
  DETAIL="$1 differs from the hooks napl init writes in $2"
  return 1
}

check_mcp() {
  local code server
  python3 -I - "$1/.mcp.json" >"$WORK/mcp-command" <<'PY' || { DETAIL='.mcp.json does not parse'; return 1; }
import json, sys

server = json.load(open(sys.argv[1]))["mcpServers"]["napl"]
print("\n".join([server["command"], *server["args"]]))
PY
  mapfile -t server <"$WORK/mcp-command"
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"rig","version":"0"}}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
    '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' |
    in_dir "$WORK/installed" "$WORK/real" "${server[@]}" >"$WORK/mcp.out" 2>&1
  code=$?
  if [ "$code" -ne 0 ] || ! grep -q '"name":"napl_state"' "$WORK/mcp.out" || ! grep -q '"name":"napl_propose"' "$WORK/mcp.out"; then
    DETAIL="the MCP entry did not list the napl tools (exit $code)"
    return 1
  fi
  DETAIL='the MCP entry starts and lists napl_state and napl_propose'
}

check_codex() {
  if ! python3 -I - "$1" "$WORK/installed" 2>"$WORK/codex.err" <<'PY'; then
import json, pathlib, sys, tomllib

snippets = pathlib.Path(sys.argv[1])
project = pathlib.Path(sys.argv[2])
hooks = json.loads((snippets / "hooks.json").read_text())["hooks"]
managed = tomllib.loads((snippets / "requirements.toml").read_text())
config = tomllib.loads((snippets / "config.toml").read_text())
written = tomllib.loads((project / ".codex/config.toml").read_text())
if managed["features"]["hooks"] is not True:
    sys.exit("requirements.toml does not enable hooks")
if set(managed["hooks"]) != set(hooks):
    sys.exit("requirements.toml and hooks.json register different events")
for event, groups in hooks.items():
    expected = [
        {**group, "hooks": [{**hook, "command": "/usr/local/bin/" + hook["command"]} for hook in group["hooks"]]}
        for group in groups
    ]
    if managed["hooks"][event] != expected:
        sys.exit("requirements.toml differs from hooks.json for " + event)
if config["mcp_servers"]["napl"] != written["mcp_servers"]["napl"]:
    sys.exit("config.toml differs from the MCP entry napl init writes")
PY
    DETAIL="$(tail -n 1 "$WORK/codex.err")"
    return 1
  fi
  DETAIL='requirements.toml, hooks.json and config.toml parse and agree'
}

mark_count() {
  if [ -f "$1" ]; then
    wc -l <"$1" | tr -d ' '
  else
    printf '0'
  fi
}

snapshot() {
  (cd "$1" && {
    find .husky .git/hooks lefthook.yml .pre-commit-config.yaml -type f ! -name '*.sample' -print0 2>/dev/null | sort -z | xargs -0 -r sha256sum
    printf 'hooksPath=%s\n' "$("$GIT" config --local --get core.hooksPath)"
  })
}

write_marker() {
  cat >"$1" <<'EOF'
echo ran >>"$RIG_MARK"
EOF
}

setup_manager() {
  local repo manager flavor
  repo=$1
  manager=$2
  flavor=$3
  in_dir "$repo" "$WORK/real" git init -q </dev/null || return 1
  case $manager-$flavor in
    husky-real)
      in_dir "$repo" "$WORK/real" "$HUSKY" </dev/null >&2 || return 1
      write_marker "$repo/.husky/pre-commit"
      ;;
    husky-standin)
      mkdir -p "$repo/.husky/_"
      write_marker "$repo/.husky/pre-commit"
      cat >"$repo/.husky/_/pre-commit" <<'EOF'
#!/usr/bin/env sh
sh -e "$(dirname "$(dirname "$0")")/$(basename "$0")" "$@"
EOF
      printf '*\n' >"$repo/.husky/_/.gitignore"
      chmod +x "$repo/.husky/_/pre-commit"
      in_dir "$repo" "$WORK/real" git config core.hooksPath .husky/_ </dev/null || return 1
      ;;
    lefthook-real)
      printf 'pre-commit:\n  commands:\n    marker:\n      run: sh marker.sh\n' >"$repo/lefthook.yml"
      write_marker "$repo/marker.sh"
      in_dir "$repo" "$WORK/real" "$LEFTHOOK" install </dev/null >&2 || return 1
      ;;
    prek-real)
      printf 'repos:\n  - repo: local\n    hooks:\n      - id: marker\n        name: marker\n        entry: sh marker.sh\n        language: system\n        pass_filenames: false\n        always_run: true\n' >"$repo/.pre-commit-config.yaml"
      write_marker "$repo/marker.sh"
      in_dir "$repo" "$WORK/real" "$PREK" install </dev/null >&2 || return 1
      ;;
    lefthook-standin | prek-standin)
      if [ "$manager" = lefthook ]; then
        printf 'pre-commit:\n  commands:\n    marker:\n      run: sh marker.sh\n' >"$repo/lefthook.yml"
      else
        printf 'repos: []\n' >"$repo/.pre-commit-config.yaml"
      fi
      write_marker "$repo/marker.sh"
      mkdir -p "$repo/.git/hooks"
      printf '#!/bin/sh\nexec sh marker.sh\n' >"$repo/.git/hooks/pre-commit"
      chmod +x "$repo/.git/hooks/pre-commit"
      ;;
  esac
}

break_existing_hook() {
  if [ "$2" = husky ]; then
    printf 'exit 1\n' >"$1/.husky/pre-commit"
  else
    printf 'exit 1\n' >"$1/marker.sh"
  fi
}

commit_in() {
  printf '%s\n' "$2" >>"$1/README.md"
  in_dir "$1" "$3" sh -c 'git add -A && git commit -q -m rig' </dev/null >>"$1.log" 2>&1
}

check_manager() {
  local manager flavor bindir repo before after code changed
  manager=$1
  flavor=$2
  bindir=$3
  repo="$WORK/$manager-$flavor-$(basename "$bindir")"
  mkdir -p "$repo"
  if ! setup_manager "$repo" "$manager" "$flavor" 2>"$repo.setup.log" || ! commit_in "$repo" base "$WORK/real" || [ "$(mark_count "$repo.mark")" -ne 1 ]; then
    cat "$repo.setup.log" "$repo.log" >&2
    DETAIL="the $flavor $manager repository did not run its own hook before napl"
    return 2
  fi
  before=$(snapshot "$repo")
  in_dir "$repo" "$bindir" napl init </dev/null >>"$repo.log" 2>&1 || { DETAIL='napl init failed'; return 1; }
  in_dir "$repo" "$bindir" napl init --agent claude-code --agent codex --agent cursor --agent copilot </dev/null >>"$repo.log" 2>&1 || { DETAIL='napl init --agent failed'; return 1; }
  in_dir "$repo" "$bindir" napl init --git-hooks </dev/null >>"$repo.log" 2>&1
  code=$?
  [ "$code" -le 1 ] || { DETAIL="napl init --git-hooks exit $code"; return 1; }
  after=$(snapshot "$repo")
  changed=$(printf '%s\n' "$before" | grep -vxF -f <(printf '%s\n' "$after"))
  if [ -n "$changed" ]; then
    DETAIL="napl changed existing hook state: $(printf '%s' "$changed" | tr '\n' ' ')"
    return 1
  fi
  if ! commit_in "$repo" after "$bindir" || [ "$(mark_count "$repo.mark")" -ne 2 ]; then
    cat "$repo.log" >&2
    DETAIL='a commit after napl init did not succeed with the existing hook run once'
    return 1
  fi
  break_existing_hook "$repo" "$manager"
  if commit_in "$repo" broken "$bindir"; then
    DETAIL='a failing existing hook no longer blocks the commit'
    return 1
  fi
  DETAIL="existing hook runs and still blocks; napl init --git-hooks exit $code"
}

PLUGIN="$ROOT/plugins/claude-code"
CODEX="$ROOT/plugins/codex"
INSTALLED="$WORK/installed"
mkdir -p "$INSTALLED"
if ! { in_dir "$INSTALLED" "$WORK/real" git init -q </dev/null &&
  in_dir "$INSTALLED" "$WORK/real" napl init </dev/null >/dev/null &&
  in_dir "$INSTALLED" "$WORK/real" napl init --agent claude-code --agent codex </dev/null >/dev/null; }; then
  finish cannot-decide 'infra: napl init --agent failed in a scratch project'
fi

cp -R "$PLUGIN" "$WORK/plugin-bad-commands"
sed -i 's/napl hook claude-code prompt;/napl hook claude-code no-such-event;/' "$WORK/plugin-bad-commands/hooks/hooks.json"
sed -i 's/"mcp"\]/"no-such-command"]/' "$WORK/plugin-bad-commands/.mcp.json"
check_hooks_run "$WORK/plugin-bad-commands/hooks/hooks.json" claude-code '; exit 0' 2>/dev/null
flagged hooks-run $?
check_same_hooks "$WORK/plugin-bad-commands/hooks/hooks.json" "$INSTALLED/.claude/settings.json"
flagged hooks-same $?
check_mcp "$WORK/plugin-bad-commands"
flagged mcp $?
cp -R "$CODEX" "$WORK/codex-bad"
printf '\n[[hooks.Stop\n' >>"$WORK/codex-bad/requirements.toml"
check_codex "$WORK/codex-bad"
flagged codex-parse $?

if [ -n "$CLAUDE" ]; then
  cp -R "$PLUGIN" "$WORK/plugin-bad-json"
  printf '{' >"$WORK/plugin-bad-json/hooks/hooks.json"
  check_validate "$WORK/plugin-bad-json" 2>/dev/null
  flagged validate $?
  mkdir -p "$WORK/plugin-no-hooks"
  cp -R "$PLUGIN/.claude-plugin" "$PLUGIN/.mcp.json" "$PLUGIN/skills" "$WORK/plugin-no-hooks/"
  check_load "$WORK/plugin-no-hooks" control 2>/dev/null
  flagged load $?
  check_validate "$PLUGIN"
  part plugin-validate $?
  check_load "$PLUGIN" real
  part plugin-load $?
else
  absent claude
  record plugin-validate absent 'no claude binary'
  record plugin-load absent 'no claude binary'
fi
check_hooks_run "$PLUGIN/hooks/hooks.json" claude-code '; exit 0'
part plugin-hooks-run $?
check_same_hooks "$PLUGIN/hooks/hooks.json" "$INSTALLED/.claude/settings.json"
part plugin-hooks-same $?
check_mcp "$PLUGIN"
part plugin-mcp $?
check_codex "$CODEX"
part codex-parse $?
check_hooks_run "$CODEX/hooks.json" codex ' || exit 0'
part codex-hooks-run $?
check_same_hooks "$CODEX/hooks.json" "$INSTALLED/.codex/hooks.json"
part codex-hooks-same $?

for manager in husky lefthook; do
  check_manager "$manager" standin "$WORK/planted" 2>/dev/null
  result=$?
  [ "$result" -ne 2 ] || finish cannot-decide "infra: the $manager control repository could not be prepared"
  flagged "manager-$manager" "$result"
done

for manager in husky lefthook prek; do
  case $manager in
    husky) tool=$HUSKY ;;
    lefthook) tool=$LEFTHOOK ;;
    *) tool=$PREK ;;
  esac
  flavor=real
  if [ -z "$tool" ]; then
    flavor=standin
    absent "$manager"
  fi
  check_manager "$manager" "$flavor" "$WORK/real"
  result=$?
  case $result-$flavor in
    0-real) record "hooks-$manager" pass "$DETAIL" ;;
    0-standin) record "hooks-$manager" absent "no $manager binary; a stand-in layout passed: $DETAIL" ;;
    2-*)
      absent "$manager"
      record "hooks-$manager" absent "$DETAIL"
      ;;
    *) record "hooks-$manager" fail "$flavor layout: $DETAIL" ;;
  esac
done

[ -z "$FAILED" ] || finish fail "failed parts:$FAILED"
if [ -n "$ABSENT" ]; then
  first=${ABSENT# }
  finish cannot-decide "tool-absent:${first// /,}"
fi
finish pass ''
