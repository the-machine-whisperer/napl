# Spec as source: the prompt is the requirement

A Rust crate whose `src/pricing.rs` is written from `pricing.napl`. In about 10 minutes you
land it, read the attribution back, change the requirement and land the code that follows.

You need `napl` on your `PATH` ([install it](../../apps/site/content/docs/install.mdx)), git
and a Rust toolchain. napl writes no code and calls no model: you, or your agent, write both
sides. Here the code is given to you.

## 1. Copy the sample out

From the root of a napl checkout:

```bash
cp -R examples/spec-as-source ~/napl-spec-as-source
cd ~/napl-spec-as-source
git init
```

## 2. Land the first version

```bash
napl check pricing.napl
napl status --module pricing
napl add --module pricing
napl commit
```

`commit` also writes `src/lib.rs`, the `pub mod` line for each module.

```bash
cargo test
napl blame src/pricing.rs
git add -A
git commit -m "pricing"
```

## 3. Change the requirement

```bash
printf '\nA percent above 50 counts as 50.\n' >> pricing.napl
napl status --module pricing
```

`status` now says the module is pending: the prompt moved and the code has not. This is the
code for the new sentence, with a test of it:

```bash
cat > src/pricing.rs <<'END'
pub fn discount(amount: u64, percent: u64) -> u64 {
    amount - amount * percent.min(50) / 100
}
END
cat >> tests/discount.rs <<'END'

#[test]
fn never_takes_more_than_half_off() {
    assert_eq!(discount(200, 80), 100);
}
END
cargo test
```

## 4. Land both together

```bash
napl add --module pricing
napl commit
napl log --module pricing
git add -A
git commit -m "cap the discount"
```

The log holds two transitions, and `napl blame src/pricing.rs` says which one wrote each
line.

## With your agent

`napl init --agent claude-code` (or `codex`, `cursor`, `copilot`) has the agent draft the
sentence as a proposal. You approve it with `napl review` in your own terminal before it
reaches `pricing.napl`. [A change, from request to landing](../../apps/site/content/docs/spec-as-source.mdx)
walks through it.
