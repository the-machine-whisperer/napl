#!/usr/bin/env bash
set -euo pipefail

[ "$#" -le 1 ] || {
  printf '%s\n' 'usage: release-version.sh [<tag>]' >&2
  exit 2
}

root=$(cd "$(dirname "$0")/../.." && pwd)

node - "$root" "${1:-}" <<'JS'
const fs = require('fs')
const path = require('path')
const [root, tag] = process.argv.slice(2)
const read = (file) => fs.readFileSync(path.join(root, file), 'utf8')
const manifest = (dir) => JSON.parse(read(`npm/${dir}/package.json`))
const crateVersion = (name) => {
  const section = read(`crates/${name}/Cargo.toml`)
    .split(/^(?=\[)/m)
    .find((part) => part.startsWith('[package]'))
  return section?.match(/^version\s*=\s*"([^"]+)"/m)?.[1]
}
const platforms = fs
  .readdirSync(path.join(root, 'npm'))
  .filter((dir) => dir.startsWith('binary-'))
  .sort()
  .map((dir) => ({ dir, pkg: manifest(dir) }))
const main = manifest('napl-lang')
const siblings = new Map(platforms.map(({ pkg }) => [pkg.name, pkg.version]))
const carried = [
  ...['napl', 'napl-sync'].map((name) => [`crates/${name}/Cargo.toml`, crateVersion(name)]),
  ['npm/napl-lang/package.json', main.version],
  ...platforms.map(({ dir, pkg }) => [`npm/${dir}/package.json`, pkg.version]),
  ...Object.entries(main.optionalDependencies ?? {}).map(([name, spec]) => [
    `npm/napl-lang/package.json optionalDependencies ${name}`,
    spec === 'workspace:*' ? siblings.get(name) : spec.replace(/^workspace:/, ''),
  ]),
]
const count = (version) => carried.filter(([, other]) => other === version).length
const expected = tag
  ? tag.replace(/^v/, '')
  : carried.map(([, version]) => version).reduce((best, version) => (count(version) > count(best) ? version : best))
const differing = carried.filter(([, version]) => version !== expected)
const badTag = tag !== '' && !tag.startsWith('v')
if (badTag) process.stderr.write(`release-version: the tag ${tag} does not start with v\n`)
if (differing.length > 0) {
  const wanted = tag ? `the tag ${tag}` : `${expected}, which most of them carry`
  process.stderr.write(`release-version: these differ from ${wanted}:\n`)
  for (const [where, version] of differing) process.stderr.write(`  ${where}: ${version ?? 'no version'}\n`)
}
if (badTag || differing.length > 0) process.exit(1)
process.stdout.write(`${expected}\n`)
JS
