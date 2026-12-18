#!/usr/bin/env bash
set -euo pipefail
dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if ! command -v node >/dev/null 2>&1; then
  printf '%s\n' 'cannot-decide/tool-absent:node' >&2
  printf '%s\n' '{"v":1,"rig":"V-38","status":"cannot-decide","reason":"tool-absent:node","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":null}'
  exit 3
fi
exec node --experimental-strip-types --no-warnings "$dir/replay.ts" "$@"
