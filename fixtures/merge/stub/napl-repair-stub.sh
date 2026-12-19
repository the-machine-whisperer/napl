#!/usr/bin/env bash
set -u

real=${STUB_REAL_NAPL:?STUB_REAL_NAPL must name the real napl binary}
log=${STUB_LOG:?STUB_LOG must name the invocation log}
precommit_usage=${STUB_PRECOMMIT_USAGE:-napl precommit --store-index -}

case ${1-} in
  --help)
    "$real" --help | "$real" q -c ".commands += [{\"name\":\"merge\",\"summary\":\"stub\",\"usage\":\"napl merge --repair-head [--theirs <hash>]\"},{\"name\":\"precommit\",\"summary\":\"stub\",\"usage\":\"$precommit_usage\"}]" -
    ;;
  merge)
    printf '%s\n' "merge $*" >>"$log"
    paths=$(git ls-files --others --exclude-standard -- .napl/store/objects | sed 's/.*/"&"/' | paste -sd, -)
    printf '{"repaired":true,"stage":[".napl/store/HEAD"%s]}\n' "${paths:+,$paths}"
    ;;
  precommit)
    cat >/dev/null
    printf '%s\n' "precommit $*" >>"$log"
    printf 'precommit refused: an object in the HEAD closure is not staged\n' >&2
    exit 35
    ;;
  fsck)
    if [ -n "${STUB_FSCK_EXIT-}" ]; then
      exit "$STUB_FSCK_EXIT"
    fi
    exec "$real" "$@"
    ;;
  show)
    if [ -n "${STUB_PARENTS-}" ]; then
      printf '{"kind":"snapshot","body":{"parents":[%s]}}\n' "$(seq -s, 1 "$STUB_PARENTS" | sed 's/[0-9][0-9]*/"stub-parent-&"/g')"
    else
      "$real" "$@" | "$real" q -c 'if .kind == "snapshot" then .body.parents = ["stub-ours", "stub-theirs"] else . end' -
    fi
    ;;
  *)
    exec "$real" "$@"
    ;;
esac
