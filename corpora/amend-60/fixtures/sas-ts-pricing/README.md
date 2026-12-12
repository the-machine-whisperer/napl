# sas-ts-pricing

A spec-as-source napl workspace (TypeScript target). The `.napl` prompts in `quote/` are the source of truth; the code
in `quote/src/` is the generated output of the last landed transition. `quote/package.json` is the user-owned
manifest.

- `quote/discounts.napl` (module `discounts`): volume tiers and promo codes.
- `quote/pricing.napl` (module `pricing`, depends on `discounts`): line totals, shipping and VAT.

The templates materialise with a `.napl/` directory so the workspace is its own root. Tests:
`node --experimental-strip-types --test quote/src/*.test.ts`.
