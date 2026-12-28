#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

token="${SYNC_TOKEN:-}"
unset SYNC_TOKEN

enter_workspace
status=0
report="$(napl ci land)" || status=$?
printf '%s\n' "$report"
[ "$status" -eq 0 ] || die "the merged spec head does not verify (napl ci land)"

if [ "${NAPL_SYNC:-false}" = "true" ]; then
  command -v napl-sync >/dev/null || die "sync: true needs napl-sync: set napl-version, or install it in an earlier step"
  if [ -n "$token" ]; then
    NAPL_SYNC_TOKEN="$token" napl-sync push
  else
    napl-sync push
  fi
fi
