mod adopt;
mod darwin;
#[cfg(target_os = "macos")]
mod darwin_sys;
mod decisions;
mod hooks_gone;
mod index;
mod inflate;
mod outside;
mod policy;
mod precommit;
mod presence;
mod queue;
mod spec_gate;
mod spec_sync;
mod staged;
pub mod surfaces;
mod unattributed;

use serde_json::{json, Value};

use crate::canon::canonical_bytes;
use crate::cli::CommandSpec;
use crate::cli::{switch, value, CliResult, FlagSpec, WORKSPACE_FLAG};
use crate::disk::Store;
use crate::version::CONTRACT_VERSION;

pub use adopt::adopt;
pub use darwin::{darwin_facts, parse_arguments, walk_ancestors, Ancestor, Arguments, Chain};
pub(crate) use decisions::POLICY_RECORD;
pub use decisions::{
    approved_principals, auto_refusal, decision_json, judge, judged_approved, policy_subject,
    proposal_subject, record_policy_decision, undecided_policy, Judge, Subject,
};
pub use index::parse_index;
pub use outside::outside_covers;
pub use policy::{
    failure_json, load_policy_file, parse_policy, policy_read, PolicyFailure, POLICY_FILE,
    POLICY_INVALID_EXIT,
};
pub use precommit::undispositioned_refusal;
pub use presence::{
    ancestry, elicitation_hooks, environment_pairs, marker_names, probe, refusal,
    unsupported_system, Facts, Probe, HARNESS_MARKERS, HARNESS_PROCESSES,
};
pub use queue::{conduct, pending_items, satisfied, Item};
pub(crate) use spec_gate::hand_edits;
pub(crate) use spec_sync::beyond;
pub use spec_sync::{
    base_policy_input, govern, module_changes, new_transitions, policy_input_refusal,
    provenance_records, spec_sync, BasePolicy, Governing, ModuleChange, PolicyInput, Since,
};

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
            name: "adopt",
            example: "napl adopt",
            summary: "accept the committed spec text no approval explains, at a terminal a person is using",
            usage: "napl adopt [--workspace <path>]",
            flags: REVIEW_FLAGS,
            passthrough: false,
            run: adopt::run_adopt,
        },
        CommandSpec {
            name: "postcommit",
            example: "git diff-tree --no-commit-id --name-only -r HEAD | napl postcommit",
            summary: "record a capture gap when a commit went past a gate napl precommit holds",
            usage: "napl postcommit [--workspace <path>]",
            flags: PRECOMMIT_FLAGS,
            passthrough: false,
            run: precommit::run_postcommit,
        },
        CommandSpec {
            name: "precommit",
            example: "git diff --cached --name-only | napl precommit",
            summary: "refuse a commit with an undecided policy change, an unanswered prompt or unstaged store objects",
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

pub fn policy_record_objects(store: &Store) -> Vec<String> {
    decisions::policy_objects(store)
}

pub fn policy_objects(store: &Store) -> Vec<String> {
    let mut names = decisions::policy_objects(store);
    names.extend(adopt::objects(store));
    names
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
