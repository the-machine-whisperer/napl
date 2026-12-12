# rust-lib-semver

`semver-lite`: parse, compare and bump `MAJOR.MINOR.PATCH` versions, and match them against simple requirements.
No dependencies.

- `Version::parse("1.4.2")`, with an optional `-pre` suffix such as `1.0.0-rc.1`. A pre-release sorts before its
  release.
- `Version::bump(Part::Minor)` resets the lower parts and drops the pre-release.
- `Req::parse("^1.2")` accepts `=`, `>=`, `<`, `^` and `~` with a full or partial version.

Run `cargo test` for the tests.
