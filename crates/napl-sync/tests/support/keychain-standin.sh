#!/bin/sh
here=$(dirname "$0")
tool=$(basename "$0")
mode=$(cat "$here/mode" 2>/dev/null)
mkdir -p "$here/items"
{
  printf '%s' "$tool"
  for word in "$@"; do printf '\t%s' "$word"; done
  printf '\n'
} >>"$here/arguments"

item() {
  printf '%s' "$here/items/$(printf '%s' "$*" | tr -c 'A-Za-z0-9' '_')"
}

keep() {
  printf '%s' "$1" >>"$here/input"
  printf '\n' >>"$here/input"
}

if [ "$tool" = secret-tool ]; then
  if [ "$mode" = none ]; then
    if [ "$1" = store ]; then keep "$(cat)"; fi
    echo 'secret-tool: The name org.freedesktop.secrets was not provided by any .service files' >&2
    exit 1
  fi
  case "$1" in
    store)
      given=$(cat)
      keep "$given"
      if [ "$mode" = locked ]; then
        echo 'secret-tool: Cannot create an item in a locked collection' >&2
        exit 1
      fi
      if [ "$mode" = readonly ] || { [ "$mode" = full ] && [ "$given" != 00 ]; }; then
        echo "secret-tool: Cannot create an item: $given" >&2
        exit 1
      fi
      printf '%s' "$given" >"$(item "$5" "$7")"
      ;;
    lookup)
      [ "$mode" != locked ] && [ -f "$(item "$3" "$5")" ] || exit 1
      cat "$(item "$3" "$5")"
      ;;
    search)
      [ -f "$(item "$3" "$5")" ] || exit 0
      printf '[/1]\nlabel = napl-sync %s\n' "$5"
      if [ "$mode" = locked ]; then
        echo 'secret-tool: Cannot get secret of a locked object' >&2
      else
        printf 'secret = %s\n' "$(cat "$(item "$3" "$5")")"
      fi
      ;;
    clear)
      [ "$mode" != locked ] && [ -f "$(item "$3" "$5")" ] || exit 1
      rm -f "$(item "$3" "$5")"
      ;;
  esac
  exit 0
fi

refused() {
  echo 'security: SecKeychainItemCreateFromContent: User interaction is not allowed.' >&2
  exit 36
}
case "$1" in
  -i)
    IFS= read -r line
    keep "$line"
    eval "set -- $line"
    [ "$mode" != locked ] || refused
    if [ "$mode" = readonly ]; then
      echo "security: SecKeychainItemCreateFromContent: $line" >&2
      exit 0
    fi
    [ "$mode" = drop ] || printf '%s' "$8" >"$(item "$6" "$4")"
    ;;
  find-generic-password)
    if [ ! -f "$(item "$5" "$3")" ]; then
      echo 'security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.' >&2
      exit 44
    fi
    [ "$mode" != locked ] || refused
    cat "$(item "$5" "$3")"
    echo
    ;;
  delete-generic-password)
    [ -f "$(item "$5" "$3")" ] || exit 44
    [ "$mode" != locked ] || refused
    rm -f "$(item "$5" "$3")"
    ;;
esac
exit 0
