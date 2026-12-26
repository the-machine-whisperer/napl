#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

enter_workspace
status=0
report="$(napl ci land)" || status=$?
printf '%s\n' "$report"
[ "$status" -eq 0 ] || die "the merged spec head does not verify (napl ci land)"

if [ "${NAPL_SYNC:-false}" = "true" ]; then
  command -v napl-sync >/dev/null || die "sync: true needs napl-sync installed and logged in by an earlier step"
  napl-sync push
fi
