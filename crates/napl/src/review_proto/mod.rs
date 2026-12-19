#[cfg(feature = "proto-review")]
mod decisions;
#[cfg(feature = "proto-review")]
mod policy;
#[cfg(feature = "proto-review")]
mod precommit;
#[cfg(feature = "proto-review")]
mod presence;
#[cfg(feature = "proto-review")]
mod review;
#[cfg(feature = "proto-review")]
mod spec_sync;

#[cfg(feature = "proto-review")]
use serde_json::{json, Value};

#[cfg(feature = "proto-review")]
use crate::canon::canonical_bytes;
#[cfg(feature = "proto-review")]
use crate::cli::{switch, value, CliResult, FlagSpec, WORKSPACE_FLAG};
use crate::cli::CommandSpec;
#[cfg(feature = "proto-review")]
use crate::version::CONTRACT_VERSION;

#[cfg(feature = "proto-review")]
pub use decisions::{
    approved_principals, decision_json, list_decisions, write_decision, Subject, DECISION_DIR,
};
#[cfg(feature = "proto-review")]
pub use policy::{
    failure_json, load_policy_file, parse_policy, policy_read, PolicyFailure, POLICY_FILE,
    POLICY_INVALID_EXIT,
};
#[cfg(feature = "proto-review")]
pub use presence::{
    ancestry, elicitation_hooks, environment_pairs, marker_names, probe, refusal, Probe,
    HARNESS_MARKERS, HARNESS_PROCESSES,
};
#[cfg(feature = "proto-review")]
pub use review::{conduct, drafted_proposals, pending_items, satisfied, Item};

#[cfg(feature = "proto-review")]
pub const REFUSED_EXIT: i32 = 37;
#[cfg(feature = "proto-review")]
pub const FINDINGS_EXIT: i32 = 1;

#[cfg(feature = "proto-review")]
const REVIEW_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];
#[cfg(feature = "proto-review")]
const PRECOMMIT_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];
#[cfg(feature = "proto-review")]
const SPEC_SYNC_FLAGS: &[FlagSpec] = &[
    value(
        "--base-policy",
        "the base commit's policy file, or - for standard input",
    ),
    switch(
        "--base-policy-absent",
        "the base commit has no policy file, so the defaults apply",
    ),
    WORKSPACE_FLAG,
];

#[cfg(feature = "proto-review")]
pub fn commands() -> &'static [CommandSpec] {
    &[
        CommandSpec {
            name: "precommit",
            example: "git diff --cached --name-only | napl precommit",
            summary: "refuse a commit that changes the policy file without an approving decision",
            usage: "napl precommit [--workspace <path>]",
            flags: PRECOMMIT_FLAGS,
            passthrough: false,
            run: precommit::run_precommit,
        },
        CommandSpec {
            name: "review",
            example: "napl review",
            summary: "decide open proposals and policy changes at a terminal a person is using",
            usage: "napl review [--workspace <path>]",
            flags: REVIEW_FLAGS,
            passthrough: false,
            run: review::run_review,
        },
        CommandSpec {
            name: "spec-sync",
            example: "napl spec-sync --base-policy base-policy.json",
            summary: "check a branch against the policy of its base commit, never its own",
            usage: "napl spec-sync (--base-policy <file|-> | --base-policy-absent) [--workspace <path>]",
            flags: SPEC_SYNC_FLAGS,
            passthrough: false,
            run: spec_sync::run_spec_sync,
        },
    ]
}

#[cfg(not(feature = "proto-review"))]
pub fn commands() -> &'static [CommandSpec] {
    &[]
}

#[cfg(feature = "proto-review")]
pub(crate) fn emit(body: &Value, exit_code: i32) -> CliResult {
    CliResult {
        stdout: canonical_bytes(body),
        exit_code,
    }
}

#[cfg(feature = "proto-review")]
pub(crate) fn refusal_body(outcome: &str, reason: &str, detail: &str, exit_code: i32) -> Value {
    json!({
        "v": 1,
        "contractVersion": CONTRACT_VERSION,
        "outcome": outcome,
        "reason": reason,
        "detail": detail,
        "exitCode": exit_code,
    })
}
