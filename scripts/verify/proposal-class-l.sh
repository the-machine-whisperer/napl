#!/usr/bin/env bash
set -u

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> NAPL_SYNC_BIN=<napl-sync> [NAPL_SYNC_API_BIN=<napl-sync-api>] [NAPL_REV=<sha>] proposal-class-l.sh' >&2
}

case ${1-} in
  '') ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'proposal-class-l.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

RIG="V-48"
export RIG
# shellcheck source=scripts/verify/canary-lib.sh
. "$(dirname "$0")/canary-lib.sh"

prepare
API_PID=""
PG_STARTED=""

# shellcheck disable=SC2329
cleanup() {
  if [ -n "$API_PID" ]; then
    kill "$API_PID" 2>/dev/null
    wait "$API_PID" 2>/dev/null
  fi
  [ -z "$PG_STARTED" ] || pg_ctl -D "$WORK/pg" -m immediate -w stop >/dev/null 2>&1
  rm -rf "$WORK"
}
trap cleanup EXIT

listening() {
  (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null
}

free_port() {
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    port=$((20000 + RANDOM % 20000))
    if ! listening "$port"; then
      printf '%s' "$port"
      return 0
    fi
  done
  return 1
}

server_absent() {
  CANARY_SERVER_ABSENT=$1
  export CANARY_SERVER_ABSENT
}

start_server() {
  pg_port=$(free_port) || { server_absent 'infra: no free port' && return; }
  api_port=$(free_port) || { server_absent 'infra: no free port' && return; }
  initdb -D "$WORK/pg" -U napl --auth=trust -E UTF8 --locale=C >"$WORK/pg.log" 2>&1 ||
    { server_absent 'infra: initdb failed' && return; }
  pg_ctl -D "$WORK/pg" -l "$WORK/pg.log" -w -o "-p $pg_port -c listen_addresses=127.0.0.1 -c unix_socket_directories=''" start >/dev/null 2>&1 ||
    { server_absent 'infra: PostgreSQL did not start' && return; }
  PG_STARTED=yes
  createdb -h 127.0.0.1 -p "$pg_port" -U napl napl_sync >>"$WORK/pg.log" 2>&1 ||
    { server_absent 'infra: createdb failed' && return; }
  database="postgres://napl@127.0.0.1:$pg_port/napl_sync"
  SYNC_CAS_DATABASE_URL=$database SYNC_CAS_S3_ENDPOINT=http://127.0.0.1:9 SYNC_CAS_S3_BUCKET=unused \
    SYNC_CAS_S3_ACCESS_KEY=unused SYNC_CAS_S3_SECRET_KEY=unused \
    "$NAPL_SYNC_API_BIN" serve --auth open --allow-plaintext --listen "127.0.0.1:$api_port" >"$WORK/api.log" 2>&1 &
  API_PID=$!
  for _ in $(seq 1 300); do
    listening "$api_port" && break
    kill -0 "$API_PID" 2>/dev/null || break
    sleep 0.1
  done
  if ! listening "$api_port" || ! kill -0 "$API_PID" 2>/dev/null; then
    tail -n 20 "$WORK/api.log" >&2
    server_absent 'sut-absent: NAPL_SYNC_API_BIN did not start'
    return
  fi
  CANARY_PG_URL=$database
  CANARY_SYNC_API_URL="http://127.0.0.1:$api_port"
  export CANARY_PG_URL CANARY_SYNC_API_URL
}

unset CANARY_PG_URL CANARY_SYNC_API_URL CANARY_SERVER_ABSENT
missing=""
for tool in initdb pg_ctl createdb psql; do
  command -v "$tool" >/dev/null 2>&1 || missing="$missing${missing:+; }tool-absent:$tool"
done
if [ -z "${NAPL_SYNC_API_BIN-}" ] || [ ! -x "$NAPL_SYNC_API_BIN" ]; then
  server_absent 'sut-absent: NAPL_SYNC_API_BIN names no program'
elif [ -n "$missing" ]; then
  server_absent "$missing"
else
  NAPL_SYNC_API_BIN=$(absolute "$NAPL_SYNC_API_BIN")
  start_server
fi

judge_with proposal_class_l
