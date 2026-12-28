#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

token="${SYNC_TOKEN:-}"
server="${SYNC_SERVER:-}"
unset SYNC_TOKEN SYNC_SERVER

enter_workspace
status=0
report="$(napl ci land)" || status=$?
printf '%s\n' "$report"
[ "$status" -eq 0 ] || die "the merged spec head does not verify (napl ci land)"

if [ "${NAPL_SYNC:-false}" = "true" ]; then
  [ -z "$token" ] || [ -n "$server" ] || die "sync-token needs sync-server: the address of the server napl-sync pushes to, such as https://sync.example.com"
  command -v napl-sync >/dev/null || die "sync: true needs napl-sync: set napl-version, or install it in an earlier step"
  if [ -n "$token" ]; then
    NAPL_SYNC_TOKEN="$token" NAPL_SYNC_SERVER="$server" napl-sync push
  else
    napl-sync push
  fi
fi
