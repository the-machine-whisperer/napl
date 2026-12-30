#!/usr/bin/env bash
set -euo pipefail

[ "$#" -eq 1 ] || {
  printf '%s\n' 'usage: ci-old-napl.sh <dir>' >&2
  exit 2
}

readonly CONTRACT_4=d3c9c23

root=$(cd "$(dirname "$0")/../.." && pwd)
mkdir -p "$1/src"
dir=$(cd "$1" && pwd)
git -C "$root" archive "$CONTRACT_4" | tar -x -C "$dir/src"
cd "$dir/src"
CARGO_TARGET_DIR="$dir/target" cargo build --locked -p napl
install -m 755 "$dir/target/debug/napl" "$dir/napl"
