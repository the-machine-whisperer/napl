#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

: "${NAPL_VERSION:?}" "${RUNNER_TEMP:?}" "${GITHUB_PATH:?}"
[[ "$NAPL_VERSION" =~ ^v?[0-9A-Za-z._-]+$ ]] || die "napl-version is not a release tag"
[[ "${NAPL_SHA256:-}" =~ ^[0-9a-f]{64}$ ]] || die "napl-sha256 (64 hex digits) is required with napl-version"
if [ "${NAPL_SYNC:-false}" = "true" ]; then
  [[ "${NAPL_SYNC_SHA256:-}" =~ ^[0-9a-f]{64}$ ]] || die "sync-sha256 (64 hex digits) is required with napl-version and sync: true"
fi
case "$(uname -s)-$(uname -m)" in
Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
Linux-aarch64) target=aarch64-unknown-linux-gnu ;;
*) die "napl-version downloads Linux binaries only; install napl on PATH instead" ;;
esac
dir="$RUNNER_TEMP/napl-bin"
mkdir -p "$dir"

fetch() {
  curl -fsSL --proto '=https' -o "$dir/$1" \
    "https://github.com/conciv-dev/napl/releases/download/$NAPL_VERSION/$1-$target"
  printf '%s  %s\n' "$2" "$dir/$1" | sha256sum -c - >/dev/null || die "the $1 download does not match $3"
  chmod +x "$dir/$1"
}

fetch napl "$NAPL_SHA256" napl-sha256
if [ "${NAPL_SYNC:-false}" = "true" ]; then
  fetch napl-sync "$NAPL_SYNC_SHA256" sync-sha256
fi
printf '%s\n' "$dir" >>"$GITHUB_PATH"
