# sas-rust-ledger

A spec-as-source napl workspace (Rust target): a double-entry bookkeeping crate. The `.napl` prompts in `ledger/` are
the source of truth; `ledger/src/` holds the generated output of the last landed transition, and `ledger/src/lib.rs` is
the derived module list. `ledger/Cargo.toml` is the user-owned manifest.

- `ledger/accounts.napl` (module `accounts`): the chart of accounts.
- `ledger/journal.napl` (module `journal`, depends on `accounts`): balanced entries and the trial balance.

The templates materialise with a `.napl/` directory so the workspace is its own root. Tests: `cargo test` in `ledger/`.
