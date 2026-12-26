#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

: "${NAPL_VERSION:?}" "${RUNNER_TEMP:?}" "${GITHUB_PATH:?}"
[[ "$NAPL_VERSION" =~ ^v?[0-9A-Za-z._-]+$ ]] || die "napl-version is not a release tag"
[[ "${NAPL_SHA256:-}" =~ ^[0-9a-f]{64}$ ]] || die "napl-sha256 (64 hex digits) is required with napl-version"
case "$(uname -s)-$(uname -m)" in
Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
Linux-aarch64) target=aarch64-unknown-linux-gnu ;;
*) die "napl-version downloads Linux binaries only; install napl on PATH instead" ;;
esac
dir="$RUNNER_TEMP/napl-bin"
mkdir -p "$dir"
curl -fsSL --proto '=https' -o "$dir/napl" \
  "https://github.com/conciv-dev/napl/releases/download/$NAPL_VERSION/napl-$target"
printf '%s  %s\n' "$NAPL_SHA256" "$dir/napl" | sha256sum -c - >/dev/null || die "the download does not match napl-sha256"
chmod +x "$dir/napl"
printf '%s\n' "$dir" >>"$GITHUB_PATH"
