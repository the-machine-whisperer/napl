# ts-monorepo-invoices

A pnpm workspace with three packages. Nothing comes from the registry: the packages link to each other through the
workspace.

- `@invoices/money`: integer-cent amounts, parsing `"12.34"` and formatting with a currency code.
- `@invoices/invoice`: line items, per-line tax rates, subtotal, tax and total.
- `@invoices/cli`: `invoice render <file.json>` prints a plain-text invoice.

Run `pnpm test` at the root for every package's tests.
