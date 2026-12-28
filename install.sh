#!/bin/sh
set -eu

REPO="conciv-dev/napl"
BINARIES="napl napl-sync"
INSTALL_DIR="${NAPL_INSTALL:-$HOME/.local/bin}"
VERSION="${NAPL_VERSION:-latest}"
LOCAL_ASSET="${NAPL_LOCAL_ASSET:-}"

usage() {
  cat <<'USAGE'
usage: install.sh [-h | --help]

Installs the napl and napl-sync binaries for this machine from one GitHub release. Both are
installed or neither is: a failure leaves an existing install as it was.

Environment:
  NAPL_INSTALL      directory to install into (default: $HOME/.local/bin)
  NAPL_VERSION      release tag to download (default: latest)
  NAPL_LOCAL_ASSET  path to a release asset already on disk (napl-<arch>-<os>). The napl-sync
                    asset is read from beside it (napl-sync-<arch>-<os>). Both are installed as
                    they are and nothing is downloaded, so NAPL_VERSION is ignored.
USAGE
}

info() {
  printf 'napl-install: %s\n' "$1"
}

die() {
  printf 'napl-install: error: %s\n' "$1" >&2
  exit 1
}

detect_os() {
  os="$(uname -s)"
  case "$os" in
    Darwin) printf 'apple-darwin' ;;
    Linux) printf 'unknown-linux-gnu' ;;
    *) die "unsupported operating system '$os'. On Windows install via npm: npm i -g napl-lang" ;;
  esac
}

detect_arch() {
  arch="$(uname -m)"
  case "$arch" in
    arm64 | aarch64) printf 'aarch64' ;;
    x86_64 | amd64) printf 'x86_64' ;;
    *) die "unsupported architecture '$arch'" ;;
  esac
}

download() {
  url="$1"
  out="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fSL --proto '=https' --tlsv1.2 "$url" -o "$out" || return 1
  elif command -v wget >/dev/null 2>&1; then
    wget -q "$url" -O "$out" || return 1
  else
    die "neither curl nor wget is available"
  fi
}

latest_release() {
  url="https://github.com/${REPO}/releases/latest"
  if command -v curl >/dev/null 2>&1; then
    found="$(curl -fsSLI --proto '=https' --tlsv1.2 -o /dev/null -w '%{url_effective}' "$url")" || return 1
  elif command -v wget >/dev/null 2>&1; then
    found="$(wget -S --spider "$url" 2>&1 | tr " '[]" '\n\n\n\n' |
      grep "^https://github.com/${REPO}/releases/tag/." | tail -n 1)" || return 1
  else
    die "neither curl nor wget is available"
  fi
  case "$found" in
    */releases/tag/?*) printf '%s' "${found##*/releases/tag/}" ;;
    *) return 1 ;;
  esac
}

fetch_local_assets() {
  [ -f "$LOCAL_ASSET" ] || die "NAPL_LOCAL_ASSET '${LOCAL_ASSET}' is not a file"
  asset_dir="$(dirname "$LOCAL_ASSET")"
  asset_name="$(basename "$LOCAL_ASSET")"
  case "$asset_name" in
    napl-sync*) die "NAPL_LOCAL_ASSET names a napl-sync asset; name the napl asset, napl-sync is read from beside it" ;;
    napl*) sync_asset="${asset_dir}/napl-sync${asset_name#napl}" ;;
    *) die "NAPL_LOCAL_ASSET '${LOCAL_ASSET}' is not named napl*, so the napl-sync asset beside it has no name" ;;
  esac
  [ -f "$sync_asset" ] || die "the napl-sync asset '${sync_asset}' is not a file; nothing was installed"
  info "installing the local assets ${LOCAL_ASSET} and ${sync_asset}"
  cp "$LOCAL_ASSET" "${work}/napl" || die "could not read ${LOCAL_ASSET}; nothing was installed"
  cp "$sync_asset" "${work}/napl-sync" || die "could not read ${sync_asset}; nothing was installed"
}

fetch_release_assets() {
  os="$(detect_os)"
  arch="$(detect_arch)"
  target="${arch}-${os}"

  tag="$VERSION"
  if [ "$VERSION" = "latest" ]; then
    tag="$(latest_release)" ||
      die "could not find the latest release of ${REPO}; set NAPL_VERSION to a release tag. Nothing was installed"
  fi

  for name in $BINARIES; do
    url="https://github.com/${REPO}/releases/download/${tag}/${name}-${target}"
    info "downloading ${name}-${target} (${tag})"
    if ! download "$url" "${work}/${name}"; then
      die "download failed from ${url}; nothing was installed. Install from source: cargo install --git https://github.com/${REPO} napl napl-sync"
    fi
  done
}

restore_napl() {
  if [ -e "${staging}/napl.previous" ] || [ -L "${staging}/napl.previous" ]; then
    mv -f "${staging}/napl.previous" "${INSTALL_DIR}/napl"
  else
    rm -f "${INSTALL_DIR}/napl"
  fi
}

install_binaries() {
  mkdir -p "$INSTALL_DIR"
  for name in $BINARIES; do
    [ ! -d "${INSTALL_DIR}/${name}" ] || die "${INSTALL_DIR}/${name} is a directory; nothing was installed"
  done

  staging="$(mktemp -d "${INSTALL_DIR}/.napl-install.XXXXXX")" || die "cannot write to ${INSTALL_DIR}"
  for name in $BINARIES; do
    cp "${work}/${name}" "${staging}/${name}" || die "cannot write to ${INSTALL_DIR}; nothing was installed"
    chmod +x "${staging}/${name}"
  done
  if [ -e "${INSTALL_DIR}/napl" ] || [ -L "${INSTALL_DIR}/napl" ]; then
    cp -RPp "${INSTALL_DIR}/napl" "${staging}/napl.previous" ||
      die "cannot keep a copy of ${INSTALL_DIR}/napl; nothing was installed"
  fi

  trap '' HUP INT TERM
  mv -f "${staging}/napl" "${INSTALL_DIR}/napl" || die "cannot replace ${INSTALL_DIR}/napl; nothing was installed"
  if ! mv -f "${staging}/napl-sync" "${INSTALL_DIR}/napl-sync"; then
    restore_napl
    die "cannot replace ${INSTALL_DIR}/napl-sync; napl was put back and nothing was installed"
  fi
  trap - HUP INT TERM

  for name in $BINARIES; do
    info "installed ${name} to ${INSTALL_DIR}/${name}"
  done
}

main() {
  case "${1:-}" in
    -h | --help)
      usage
      return 0
      ;;
    "") ;;
    *)
      usage >&2
      die "unknown argument '$1'"
      ;;
  esac

  work="$(mktemp -d)"
  staging=''
  trap 'rm -rf "$work" "$staging"' EXIT

  if [ -n "$LOCAL_ASSET" ]; then
    fetch_local_assets
  else
    fetch_release_assets
  fi
  install_binaries

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*)
      info "run 'napl --help' to get started"
      ;;
    *)
      info "add ${INSTALL_DIR} to your PATH, e.g.:"
      # shellcheck disable=SC2016
      printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
      ;;
  esac
}

main "$@"
