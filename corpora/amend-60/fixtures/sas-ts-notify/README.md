# sas-ts-notify

A spec-as-source napl workspace (TypeScript target) for customer notifications. The `.napl` prompts in `notify/` are
the source of truth; `notify/src/` holds the generated output of the last landed transition.

- `notify/templates.napl` (module `templates`): placeholder rendering per channel.
- `notify/schedule.napl` (module `schedule`): quiet hours and delivery times.

The templates materialise with a `.napl/` directory so the workspace is its own root. Tests:
`node --experimental-strip-types --test notify/src/*.test.ts`.
