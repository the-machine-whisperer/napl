#!/usr/bin/env bash
set -u

real=${STUB_REAL_NAPL:?STUB_REAL_NAPL must name the real napl binary}
log=${STUB_LOG:?STUB_LOG must name the invocation log}

case ${1-} in
  --help)
    "$real" --help | "$real" q -c '.commands += [{"name":"merge","summary":"stub","usage":"napl merge --repair-head [--theirs <hash>]"},{"name":"precommit","summary":"stub","usage":"napl precommit"}]' -
    ;;
  merge)
    printf '%s\n' "merge $*" >>"$log"
    printf '{"repaired":true,"stage":[".napl/store/HEAD",".napl/store/objects"]}\n'
    ;;
  precommit)
    cat >/dev/null
    printf '%s\n' 'precommit' >>"$log"
    printf 'precommit refused: an object in the HEAD closure is not staged\n' >&2
    exit 1
    ;;
  show)
    "$real" "$@" | "$real" q -c 'if .kind == "snapshot" then .body.parents = ["stub-ours", "stub-theirs"] else . end' -
    ;;
  *)
    exec "$real" "$@"
    ;;
esac
