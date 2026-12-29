#!/usr/bin/env bash
set -u
export CARGO_TERM_COLOR=never

SELF_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$SELF_DIR/../.." && pwd)
ONLINE=0
PARTS=""
FAILED=""
ABSENT=""
UNDECIDED=""
WORK=""
SCANNED=0
HITS=0
WORKFLOWS=""
SBOM_FILES=0
SBOM_COMPONENTS=0

PROVIDERS='ANTHROPIC|OPENAI|AZURE_OPENAI|GEMINI|GOOGLE_GENERATIVE_AI|GOOGLE_AI|VERTEX|MISTRAL|COHERE|GROQ|XAI|DEEPSEEK|OPENROUTER|TOGETHER|PERPLEXITY|FIREWORKS|REPLICATE|HUGGINGFACE|HUGGING_FACE'
KEY_NAMES="(^|[^A-Za-z0-9])(($PROVIDERS)_([A-Z0-9]+_)*(API_?KEY|AUTH_TOKEN|TOKEN|KEY|SECRET|ENDPOINT|BASE_URL)|GOOGLE_API_KEY|HF_TOKEN|AWS_BEARER_TOKEN_BEDROCK|CLAUDE_CODE_OAUTH_TOKEN)"
ENDPOINTS='api\.anthropic\.com|api\.openai\.com|openai\.azure\.com|generativelanguage\.googleapis\.com|aiplatform\.googleapis\.com|bedrock(-runtime)?\.[a-z0-9-]+\.amazonaws\.com|api\.mistral\.ai|api\.cohere\.(ai|com)|api\.groq\.com|api\.x\.ai|api\.deepseek\.com|openrouter\.ai/api|api\.together\.(ai|xyz)|api\.perplexity\.ai|api\.fireworks\.ai|api\.replicate\.com|api-inference\.huggingface\.co'
DEPLOYS='^[^#]*(wrangler +deploy|wrangler-action|docker +(buildx +)?push|build-push-action|flyctl|fly +deploy|kubectl +apply|helm +(upgrade|install)|terraform +apply|gcloud +[a-z ]*deploy|aws +[a-z]+ +deploy)'

usage() {
  printf '%s\n' 'usage: [NAPL_REV=<sha>] [NAPL_SBOM_DIR=<dir>] supply-chain.sh [--online]' >&2
}

json_str() {
  printf '%s' "$1" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

json_list() {
  local out item
  out=""
  for item in $1; do
    out="$out${out:+,}\"$(json_str "$item")\""
  done
  printf '[%s]' "$out"
}

not_covered() {
  local out
  out='"what the platform secret manager and the running hosted service hold","a deployment made by anything but the files scanned"'
  if [ "$ONLINE" -eq 0 ]; then
    out="\"advisories of the cargo tree by cargo deny check advisories (needs --online)\",\"advisories of the cargo tree by cargo audit (needs --online)\",\"pnpm audit --prod (needs --online)\",$out"
  fi
  printf '[%s]' "$out"
}

finish() {
  local status reason rev names
  status=$1
  reason=$2
  if [ -n "$reason" ]; then
    reason="\"$(json_str "$reason")\""
  else
    reason=null
  fi
  rev=null
  [ -z "${NAPL_REV-}" ] || rev="\"$(json_str "$NAPL_REV")\""
  names=$(json_list "$WORKFLOWS")
  printf '{"v":1,"rig":"V-29","status":"%s","reason":%s,"metrics":{"online":%s,"parts":{%s},"failed":%s,"absent":%s,"undecided":%s,"inventory":{"filesScanned":%s,"deployWorkflows":%s,"hits":%s},"sbom":{"files":%s,"components":%s},"notCovered":%s},"thresholds":{"failed":0,"absent":0,"undecided":0},"sut":{"bin":null,"rev":%s},"seed":null}\n' \
    "$status" "$reason" "$ONLINE" "$PARTS" "$(json_list "$FAILED")" "$(json_list "$ABSENT")" "$(json_list "$UNDECIDED")" \
    "$SCANNED" "$names" "$HITS" "$SBOM_FILES" "$SBOM_COMPONENTS" "$(not_covered)" "$rev"
  case $status in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}

record() {
  printf 'part=%s status=%s detail=%s\n' "$1" "$2" "$3"
  PARTS="$PARTS${PARTS:+,}\"$1\":\"$2\""
  case $2 in
    fail) FAILED="$FAILED $1" ;;
    tool-absent:*)
      case " $ABSENT " in
        *" ${2#tool-absent:} "*) ;;
        *) ABSENT="$ABSENT ${2#tool-absent:}" ;;
      esac
      ;;
    cannot-decide) UNDECIDED="$UNDECIDED $1" ;;
  esac
}

has_cargo_tool() {
  cargo "$1" --version >/dev/null 2>&1
}

require() {
  local part tool
  part=$1
  tool=$2
  if ! command -v cargo >/dev/null 2>&1; then
    record "$part" tool-absent:cargo 'no cargo on the PATH'
    return 1
  fi
  if ! has_cargo_tool "$tool"; then
    record "$part" "tool-absent:cargo-$tool" "cargo $tool does not run"
    return 1
  fi
}

copy_tree() {
  [ -d "$WORK/tree" ] && return 0
  mkdir -p "$WORK/tree" && cp -R "$ROOT/Cargo.toml" "$ROOT/Cargo.lock" "$ROOT/crates" "$WORK/tree/"
}

inventory_files() {
  local base workflow
  base=$1
  find "$base/deploy" -type f 2>/dev/null
  find "$base/crates/napl-sync-api" -type f -not -path '*/tests/*' -not -path '*/target/*' 2>/dev/null
  for workflow in "$base"/.github/workflows/*.yml "$base"/.github/workflows/*.yaml; do
    if [ -f "$workflow" ] && grep -q -E "$DEPLOYS" "$workflow"; then
      printf '%s\n' "$workflow"
    fi
  done
}

inventory_hits() {
  local file
  while IFS= read -r file; do
    grep -H -n -i -o -E "$KEY_NAMES|$ENDPOINTS" "$file" 2>/dev/null
  done <"$1"
}

part_inventory() {
  local control planted
  control="$WORK/inventory-control"
  mkdir -p "$control/deploy" "$control/crates/napl-sync-api/src" "$control/.github/workflows"
  printf '%s\n' 'environment:' '  ANTHROPIC_API_KEY: planted' >"$control/deploy/compose.yaml"
  printf '%s\n' 'const URL: &str = "https://api.openai.com/v1";' >"$control/crates/napl-sync-api/src/planted.rs"
  printf '%s\n' 'steps:' '  - run: wrangler deploy' '    env:' '      KEY_NAME: GEMINI_API_KEY' >"$control/.github/workflows/planted.yml"
  inventory_files "$control" >"$WORK/control-files"
  inventory_hits "$WORK/control-files" >"$WORK/control-hits"
  for planted in deploy/compose.yaml src/planted.rs workflows/planted.yml; do
    if ! grep -q -F "$planted" "$WORK/control-hits"; then
      record secrets-inventory cannot-decide "the planted name in $planted was not reported"
      return
    fi
  done
  if [ ! -d "$ROOT/deploy" ] || [ ! -d "$ROOT/crates/napl-sync-api/src" ]; then
    record secrets-inventory cannot-decide 'deploy or crates/napl-sync-api is missing, so there is no hosted configuration to read'
    return
  fi
  inventory_files "$ROOT" >"$WORK/files"
  SCANNED=$(wc -l <"$WORK/files" | tr -d ' ')
  WORKFLOWS=$(grep -F "$ROOT/.github/workflows/" "$WORK/files" | sed "s|$ROOT/||" | tr '\n' ' ')
  inventory_hits "$WORK/files" | sed "s|$ROOT/||" >"$WORK/hits"
  HITS=$(wc -l <"$WORK/hits" | tr -d ' ')
  if [ "$HITS" -gt 0 ]; then
    cat "$WORK/hits"
    record secrets-inventory fail "$HITS model-provider names in hosted configuration"
  else
    record secrets-inventory pass "no model-provider key name or endpoint in $SCANNED files"
  fi
}

deny_check() {
  cargo deny --manifest-path "$1/Cargo.toml" --offline --locked check "${@:2}" >"$WORK/deny.out" 2>&1
}

deny_verdict() {
  if [ "$2" -eq 0 ]; then
    record "$1" pass "cargo deny check $3"
    return
  fi
  cat "$WORK/deny.out" >&2
  if grep -q FAILED "$WORK/deny.out"; then
    record "$1" fail "cargo deny check $3 reports a finding"
  else
    record "$1" cannot-decide "cargo deny check $3 exit $2 with no check result"
  fi
}

part_deny() {
  require licenses-bans-sources deny || return
  if [ ! -f "$ROOT/deny.toml" ]; then
    record licenses-bans-sources cannot-decide 'no deny.toml'
    return
  fi
  if ! copy_tree; then
    record licenses-bans-sources cannot-decide 'the tree could not be copied for the control'
    return
  fi
  printf '%s\n' '[bans]' 'deny = [{ crate = "serde" }]' >"$WORK/tree/deny.toml"
  if deny_check "$WORK/tree" bans || ! grep -q 'bans FAILED' "$WORK/deny.out"; then
    cat "$WORK/deny.out" >&2
    record licenses-bans-sources cannot-decide 'the planted ban on serde was not reported'
    return
  fi
  deny_check "$ROOT" licenses bans sources
  deny_verdict licenses-bans-sources $? 'licenses bans sources'
}

part_sbom() {
  local code members file count
  require sbom cyclonedx || return
  command -v node >/dev/null 2>&1 || {
    record sbom tool-absent:node 'no node to read the SBOM'
    return
  }
  copy_tree || {
    record sbom cannot-decide 'the tree could not be copied'
    return
  }
  CARGO_NET_OFFLINE=true cargo cyclonedx --manifest-path "$WORK/tree/Cargo.toml" --format json >"$WORK/sbom.out" 2>&1
  code=$?
  if [ "$code" -ne 0 ]; then
    cat "$WORK/sbom.out" >&2
    record sbom cannot-decide "cargo cyclonedx exit $code"
    return
  fi
  members=$(find "$WORK/tree/crates" -mindepth 2 -maxdepth 2 -name Cargo.toml | wc -l | tr -d ' ')
  find "$WORK/tree/crates" -name '*.cdx.json' | sort >"$WORK/sboms"
  SBOM_FILES=$(wc -l <"$WORK/sboms" | tr -d ' ')
  SBOM_COMPONENTS=$(node -e '
    const fs = require("node:fs")
    const names = new Set()
    for (const path of fs.readFileSync(process.argv[1], "utf8").split("\n").filter(Boolean)) {
      const bom = JSON.parse(fs.readFileSync(path, "utf8"))
      if (bom.bomFormat !== "CycloneDX") process.exit(1)
      for (const part of bom.components ?? []) names.add(part.name + "@" + part.version)
    }
    process.stdout.write(String(names.size))
  ' "$WORK/sboms") || SBOM_COMPONENTS=0
  if [ "$SBOM_FILES" -ne "$members" ] || [ "$SBOM_COMPONENTS" -eq 0 ]; then
    record sbom fail "$SBOM_FILES CycloneDX files for $members crates, $SBOM_COMPONENTS components"
    return
  fi
  if [ -n "${NAPL_SBOM_DIR-}" ]; then
    if ! mkdir -p "$NAPL_SBOM_DIR"; then
      record sbom cannot-decide 'NAPL_SBOM_DIR cannot be made'
      return
    fi
    while IFS= read -r file; do
      cp "$file" "$NAPL_SBOM_DIR/" || {
        record sbom cannot-decide 'the SBOM could not be written to NAPL_SBOM_DIR'
        return
      }
    done <"$WORK/sboms"
  fi
  count="$SBOM_FILES files, $SBOM_COMPONENTS components"
  record sbom pass "$count"
}

advisory_count() {
  node -e '
    const report = JSON.parse(require("node:fs").readFileSync(process.argv[1], "utf8"))
    const found =
      process.argv[2] === "cargo"
        ? report.vulnerabilities.count
        : Object.values(report.metadata.vulnerabilities).reduce((total, one) => total + one, 0)
    if (!Number.isInteger(found)) process.exit(1)
    process.stdout.write(String(found))
  ' "$1" "$2" 2>/dev/null
}

part_deny_advisories() {
  require advisories-deny deny || return
  cargo deny --manifest-path "$ROOT/Cargo.toml" --locked check advisories >"$WORK/deny.out" 2>&1
  deny_verdict advisories-deny $? advisories
}

part_audit() {
  local control found
  require advisories-audit audit || return
  command -v node >/dev/null 2>&1 || {
    record advisories-audit tool-absent:node 'no node to read the report'
    return
  }
  control="$WORK/audit-control.lock"
  printf '%s\n' 'version = 3' '' '[[package]]' 'name = "control"' 'version = "0.0.0"' 'dependencies = ["time"]' '' \
    '[[package]]' 'name = "time"' 'version = "0.1.44"' 'source = "registry+https://github.com/rust-lang/crates.io-index"' >"$control"
  cargo audit --json --file "$control" >"$WORK/audit-control.json" 2>"$WORK/audit.err"
  found=$(advisory_count "$WORK/audit-control.json" cargo)
  if [ "${found:-0}" -eq 0 ]; then
    cat "$WORK/audit.err" >&2
    record advisories-audit cannot-decide 'the planted vulnerable lockfile was not reported'
    return
  fi
  cargo audit --json --file "$ROOT/Cargo.lock" >"$WORK/audit.json" 2>"$WORK/audit.err"
  found=$(advisory_count "$WORK/audit.json" cargo)
  if [ -z "$found" ]; then
    cat "$WORK/audit.err" >&2
    record advisories-audit cannot-decide 'cargo audit gave no report'
  elif [ "$found" -gt 0 ]; then
    cat "$WORK/audit.json"
    record advisories-audit fail "$found vulnerabilities"
  else
    record advisories-audit pass 'no vulnerability'
  fi
}

part_pnpm_audit() {
  local control found
  for tool in pnpm node; do
    command -v "$tool" >/dev/null 2>&1 || {
      record pnpm-audit "tool-absent:$tool" "no $tool on the PATH"
      return
    }
  done
  control="$WORK/pnpm-control"
  mkdir -p "$control"
  printf '%s\n' '{"name":"control","version":"0.0.0","dependencies":{"lodash":"4.17.15"}}' >"$control/package.json"
  printf '%s\n' "lockfileVersion: '9.0'" '' 'importers:' '  .:' '    dependencies:' '      lodash:' '        specifier: 4.17.15' '        version: 4.17.15' '' \
    'packages:' '  lodash@4.17.15:' '    resolution: {integrity: sha512-8xOcRHvCjnocdS5cpwXQXVzmmh5e5+saE2QGoeQmbKmRS6J3VQppPOIt0MnmE+4xlZoumy0GPG0D0MVIQbNA1A==}' '' \
    'snapshots:' '  lodash@4.17.15: {}' >"$control/pnpm-lock.yaml"
  (cd "$control" && pnpm audit --prod --json) >"$WORK/pnpm-control.json" 2>"$WORK/pnpm.err"
  found=$(advisory_count "$WORK/pnpm-control.json" pnpm)
  if [ "${found:-0}" -eq 0 ]; then
    cat "$WORK/pnpm.err" "$WORK/pnpm-control.json" >&2
    record pnpm-audit cannot-decide 'the planted vulnerable package was not reported'
    return
  fi
  (cd "$ROOT" && pnpm audit --prod --json) >"$WORK/pnpm.json" 2>"$WORK/pnpm.err"
  found=$(advisory_count "$WORK/pnpm.json" pnpm)
  if [ -z "$found" ]; then
    cat "$WORK/pnpm.err" >&2
    record pnpm-audit cannot-decide 'pnpm audit gave no report'
  elif [ "$found" -gt 0 ]; then
    cat "$WORK/pnpm.json"
    record pnpm-audit fail "$found vulnerabilities"
  else
    record pnpm-audit pass 'no vulnerability'
  fi
}

conclude() {
  local first
  [ -z "$FAILED" ] || finish fail "failed parts:$FAILED"
  if [ -n "$ABSENT" ]; then
    first=${ABSENT# }
    finish cannot-decide "tool-absent:${first// /,}"
  fi
  [ -z "$UNDECIDED" ] || finish cannot-decide "infra: undecided parts:$UNDECIDED"
  finish pass ''
}

scratch() {
  WORK=$(mktemp -d) || finish cannot-decide 'infra: no scratch directory'
  trap 'rm -rf -- "${WORK:?}"' EXIT
}

main() {
  case ${1-} in
    '') ;;
    --online) ONLINE=1 ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      printf 'supply-chain.sh: unknown argument: %s\n' "$1" >&2
      usage
      exit 2
      ;;
  esac
  scratch
  part_inventory
  part_deny
  part_sbom
  if [ "$ONLINE" -eq 1 ]; then
    part_deny_advisories
    part_audit
    part_pnpm_audit
  fi
  conclude
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
