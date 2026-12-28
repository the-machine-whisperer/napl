# napl-lang

The npm distribution of the [NAPL](https://github.com/conciv-dev/napl) toolchain — two
native Rust binaries, `napl` and `napl-sync`, shipped as per-platform packages. `napl`
never opens a network connection; `napl-sync` is the client of the hosted copy.

```bash
npm install -g napl-lang
napl --help
napl-sync --help

# or run without installing
npx napl-lang init
```

Installing `napl-lang` pulls in exactly one matching platform package
(`@napl-lang/binary-<os>-<arch>`) through `optionalDependencies`; npm selects it from
each package's `os`/`cpu` fields. The tiny `bin/napl.js` and `bin/napl-sync.js`
launchers resolve that package's binary and exec it, forwarding all arguments and the
exit code. There is no `postinstall` step.

If no prebuilt binary matches your platform, the launcher prints instructions for
installing from source (`cargo`) or via the `curl | sh` script.
