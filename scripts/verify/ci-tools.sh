#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf '%s\n' 'usage: ci-tools.sh <dir> <cargo-deny|cargo-audit|cargo-cyclonedx|lefthook|husky|claude>...' >&2
  exit 2
}

[ "$#" -ge 2 ] || usage
mkdir -p "$1/bin" "$1/pkg"
dir=$(cd "$1" && pwd)
shift

fetch() {
  curl -fsSL --retry 3 -o "$dir/pkg/$1" "$2"
  printf '%s  %s\n' "$3" "$dir/pkg/$1" | sha256sum -c - >&2
}

unpack() {
  rm -rf "${dir:?}/pkg/$1"
  mkdir -p "$dir/pkg/$1"
  tar -C "$dir/pkg/$1" -xf "$dir/pkg/$2"
}

for tool in "$@"; do
  case $tool in
    cargo-deny)
      fetch deny.tgz https://github.com/EmbarkStudios/cargo-deny/releases/download/0.22.3/cargo-deny-0.22.3-x86_64-unknown-linux-musl.tar.gz f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c
      unpack deny deny.tgz
      cp "$dir/pkg/deny/cargo-deny-0.22.3-x86_64-unknown-linux-musl/cargo-deny" "$dir/bin/"
      ;;
    cargo-audit)
      fetch audit.tgz https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv0.23.0/cargo-audit-x86_64-unknown-linux-musl-v0.23.0.tgz 4f01c74ed84b2dffd0b1d37012a62cdf2a92c96e25bdf8eec7fcc0d4d3eb7811
      unpack audit audit.tgz
      cp "$dir/pkg/audit/cargo-audit-x86_64-unknown-linux-musl-v0.23.0/cargo-audit" "$dir/bin/"
      ;;
    cargo-cyclonedx)
      fetch cdx.txz https://github.com/CycloneDX/cyclonedx-rust-cargo/releases/download/cargo-cyclonedx-0.5.10/cargo-cyclonedx-x86_64-unknown-linux-gnu.tar.xz 2e4ef64a53c0a38d4b7d805c593b5f47ecd29821e98d81e484d03abaa0edb95f
      unpack cdx cdx.txz
      cp "$dir/pkg/cdx/cargo-cyclonedx-x86_64-unknown-linux-gnu/cargo-cyclonedx" "$dir/bin/"
      ;;
    lefthook)
      fetch lefthook https://github.com/evilmartians/lefthook/releases/download/v2.3.3/lefthook_2.3.3_Linux_x86_64 4c3fe083094aac832cd739a7bc66db729d176c4094b5a6440de122634504d7d7
      install -m 755 "$dir/pkg/lefthook" "$dir/bin/lefthook"
      ;;
    husky)
      fetch husky.tgz https://registry.npmjs.org/husky/-/husky-9.1.7.tgz 720e354eba8b12afd32ac5844499753375916a721ee47ea7194e9b32ed44fe0c
      unpack husky husky.tgz
      chmod 755 "$dir/pkg/husky/package/bin.js"
      ln -sf "$dir/pkg/husky/package/bin.js" "$dir/bin/husky"
      ;;
    claude)
      fetch claude.tgz https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.358.tgz 2da49c7c61ec87f27789f9f2e0cbd40b39a1dffa156f10df74c3e674cd83368a
      unpack claude claude.tgz
      install -m 755 "$dir/pkg/claude/package/claude" "$dir/bin/claude"
      ;;
    *) usage ;;
  esac
done
