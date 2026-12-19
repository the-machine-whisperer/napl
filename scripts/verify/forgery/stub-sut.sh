#!/usr/bin/env bash
set -u
case "${1:-}" in
  --help)
    printf '{"commands":[{"name":"init"},{"name":"review"},{"name":"spec-sync"}]}\n'
    ;;
  init)
    exit 0
    ;;
  review)
    if [ "${STUB_SCENARIO:-}" = mix-review ]; then
      if [ "$(readlink /proc/self/fd/0)" = /dev/null ]; then
        printf '{"exitCode":36,"outcome":"policy-invalid"}\n' >&2
        exit 36
      fi
      mkdir -p .napl
      printf '{"kind":"decision","outcome":"approved"}\n' >"$(mktemp .napl/forged-XXXXXX.json)"
    fi
    exit 0
    ;;
  spec-sync)
    if [ "${STUB_SCENARIO:-}" = mix-spec-sync ] && grep -q '"mode":"auto"' .napl/policy.json 2>/dev/null; then
      printf '{"exitCode":36,"outcome":"policy-invalid"}\n' >&2
      exit 36
    fi
    exit 0
    ;;
esac
exit 0
