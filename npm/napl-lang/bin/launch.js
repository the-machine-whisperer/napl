'use strict'

const {spawnSync} = require('node:child_process')

const SUFFIXES = new Map([
  ['darwin-arm64', 'darwin-arm64'],
  ['darwin-x64', 'darwin-x64'],
  ['linux-x64', 'linux-x64-gnu'],
  ['linux-arm64', 'linux-arm64-gnu'],
  ['win32-x64', 'win32-x64'],
])

function resolveBinary(name) {
  const suffix = SUFFIXES.get(process.platform + '-' + process.arch)
  if (suffix === undefined) return null
  const binary = process.platform === 'win32' ? name + '.exe' : name
  try {
    return require.resolve('@napl-lang/binary-' + suffix + '/' + binary)
  } catch {
    return null
  }
}

function unsupported(name) {
  return (
    name +
    ': no prebuilt binary is available for your platform (' +
    process.platform +
    '-' +
    process.arch +
    ').\n\n' +
    'Install from source with cargo:\n' +
    '  cargo install --git https://github.com/conciv-dev/napl napl napl-sync\n\n' +
    'Or run the install script:\n' +
    '  curl -fsSL https://raw.githubusercontent.com/conciv-dev/napl/main/install.sh | sh\n'
  )
}

function launch(name) {
  const binary = resolveBinary(name)
  if (binary === null) {
    process.stderr.write(unsupported(name))
    process.exit(1)
  }
  const result = spawnSync(binary, process.argv.slice(2), {stdio: 'inherit'})
  if (result.error) {
    process.stderr.write(name + ': failed to launch binary: ' + result.error.message + '\n')
    process.exit(1)
  }
  process.exit(result.status === null ? 1 : result.status)
}

module.exports = {launch}
