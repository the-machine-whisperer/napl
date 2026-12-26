mod decisions;
mod policy;
mod precommit;
mod presence;
mod queue;
mod spec_sync;

use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::{switch, value, CliResult, FlagSpec, WORKSPACE_FLAG};
use crate::cli::CommandSpec;
use crate::version::CONTRACT_VERSION;

pub use decisions::{
    approved_principals, decision_json, list_decisions, write_decision, Subject, DECISION_DIR,
};
pub use policy::{
    failure_json, load_policy_file, parse_policy, policy_read, PolicyFailure, POLICY_FILE,
    POLICY_INVALID_EXIT,
};
pub use presence::{
    ancestry, elicitation_hooks, environment_pairs, marker_names, probe, refusal, Probe,
    HARNESS_MARKERS, HARNESS_PROCESSES,
};
pub use queue::{conduct, drafted_proposals, pending_items, satisfied, Item};

pub const REFUSED_EXIT: i32 = 37;
pub const FINDINGS_EXIT: i32 = 1;

const REVIEW_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];
const PRECOMMIT_FLAGS: &[FlagSpec] = &[WORKSPACE_FLAG];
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
            run: queue::run_review,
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

pub(crate) fn emit(body: &Value, exit_code: i32) -> CliResult {
    CliResult {
        stdout: canonical_bytes(body),
        exit_code,
    }
}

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
