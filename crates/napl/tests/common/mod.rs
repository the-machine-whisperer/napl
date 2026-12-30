//! A disposable workspace on a real filesystem, and the CLI driver.

#![allow(dead_code)]

#[cfg(target_os = "linux")]
pub mod terminal;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;

use napl::cli::{run_cli, CliResult};
use serde_json::Value;

static NEXT: AtomicUsize = AtomicUsize::new(0);

static DATA_HOME: Once = Once::new();

/// The data home every test workspace keeps its local records under, so no test
/// reads or writes the developer's own.
pub fn data_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("data-home")
}

/// Where one workspace's drafts and local records live.
pub fn local_area(workspace: &Path) -> PathBuf {
    napl::event_store::links::data_dir(workspace).expect("the test data home is set")
}

/// A temporary directory that removes itself.
#[derive(Debug)]
pub struct Scratch {
    pub root: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for workspace in [self.root.clone(), self.root.join("ws")] {
            if let Ok(area) = napl::event_store::links::data_dir(&workspace) {
                let _ = std::fs::remove_file(&area);
                let _ = std::fs::remove_dir_all(area);
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Create a fresh scratch directory named after this process and a counter, so
/// two tests in the same binary never collide.
pub fn scratch(label: &str) -> Scratch {
    DATA_HOME.call_once(|| std::env::set_var("XDG_DATA_HOME", data_home()));
    let unique = NEXT.fetch_add(1, Ordering::SeqCst);
    let root =
        std::env::temp_dir().join(format!("napl-test-{}-{label}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch directory is creatable");
    Scratch { root }
}

/// Capture a prompt through the real hook and return the event id the hook
/// injects, so a proposal names it exactly as an agent would.
pub fn capture_prompt(workspace: &Path, prompt: &str) -> String {
    DATA_HOME.call_once(|| std::env::set_var("XDG_DATA_HOME", data_home()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(["hook", "claude-code", "prompt"])
        .current_dir(workspace)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the hook starts");
    let payload =
        serde_json::json!({"session_id": "test-session", "prompt": prompt, "cwd": workspace});
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(payload.to_string().as_bytes())
        .expect("the payload is written");
    let output = child.wait_with_output().expect("the hook ends");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "the hook answered no JSON ({err}): {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    injected_event_id(
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("a prompt hook injects context"),
    )
}

/// The event id in napl's note on a prompt.
pub fn injected_event_id(context: &str) -> String {
    context
        .split_once("this prompt is event ")
        .and_then(|(_, rest)| rest.get(..26))
        .expect("the note names the event")
        .to_string()
}

/// The text an MCP answer marks as data, as it reads.
pub fn plain(shown: &Value) -> String {
    let text = shown.as_str().unwrap_or_default();
    text.strip_prefix("<napl-data>\n")
        .and_then(|rest| rest.strip_suffix("\n</napl-data>"))
        .map_or_else(|| text.to_string(), |body| body.replace("&lt;", "<"))
}

/// Write a file, creating parents.
pub fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent is creatable");
    }
    std::fs::write(path, contents).expect("file is writable");
}

/// Read a file as text.
pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Write a `.napl` source into a workspace, inside its crate directory.
pub fn napl_source(workspace: &Path, module: &str, deps: &[&str], body: &str) {
    let deps = deps.join(", ");
    write(
        &workspace
            .join(placement(module))
            .join(format!("{module}.napl")),
        &format!("---\nmodule: {module}\ndeps: [{deps}]\ntargets: [rust]\n---\n{body}\n"),
    );
}

/// Write a `.napl` source that also declares reachability roots.
pub fn napl_source_with_roots(
    workspace: &Path,
    module: &str,
    deps: &[&str],
    roots: &[&str],
    body: &str,
) {
    let deps = deps.join(", ");
    let roots = roots.join(", ");
    write(
        &workspace.join(placement(module)).join(format!("{module}.napl")),
        &format!(
            "---\nmodule: {module}\ndeps: [{deps}]\nroots: [{roots}]\ntargets: [rust]\n---\n{body}\n"
        ),
    );
}

/// The crate directory a module's prompt sits in, and so its placement.
pub fn placement(module: &str) -> String {
    format!("crates/{module}")
}

/// Lay out a candidate directory for a rust module and return its path.
///
/// The module source is written to an owned file rather than the crate root
/// `lib.rs`, which is a derived projection no module may carry. The manifest is
/// a user-owned glue seam and is never part of a candidate.
pub fn rust_candidate(scratch: &Scratch, label: &str, module: &str, lib: &str) -> PathBuf {
    let dir = scratch.root.join(format!("candidate-{label}"));
    let _ = std::fs::remove_dir_all(&dir);
    let root = placement(module);
    write(&dir.join(&root).join("src").join("api.rs"), lib);
    dir
}

/// Lay out a candidate that also carries a crate manifest, which the new law
/// rejects as invalid-candidate.
pub fn rust_candidate_with_manifest(
    scratch: &Scratch,
    label: &str,
    module: &str,
    lib: &str,
) -> PathBuf {
    let dir = rust_candidate(scratch, label, module, lib);
    let root = placement(module);
    write(
        &dir.join(&root).join("Cargo.toml"),
        &format!("[package]\nname = \"{module}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    );
    dir
}

/// Run one CLI invocation against a workspace.
///
/// `--workspace` is injected only for commands whose declared flag table names
/// it. A command that declares no such flag (`init`, whose directory is the
/// whole story) would refuse the invocation as a usage error, and the working
/// directory already points at the workspace anyway.
pub fn napl(workspace: &Path, args: &[&str]) -> CliResult {
    let mut full: Vec<String> = Vec::new();
    if takes_workspace_flag(args.first().copied()) {
        full.push("--workspace".to_string());
        full.push(display(workspace));
    }
    full.extend(args.iter().map(|a| a.to_string()));
    run_cli(workspace, &full)
}

fn takes_workspace_flag(command: Option<&str>) -> bool {
    let Some(command) = command else {
        return false;
    };
    napl::registry()
        .iter()
        .find(|spec| spec.name == command)
        .is_some_and(|spec| spec.flags.iter().any(|flag| flag.name == "--workspace"))
}

/// Run one CLI invocation and parse its stdout as JSON, asserting success.
pub fn napl_json(workspace: &Path, args: &[&str]) -> Value {
    let result = napl(workspace, args);
    assert_eq!(
        result.exit_code,
        0,
        "{args:?} failed: {}",
        String::from_utf8_lossy(&result.stdout)
    );
    serde_json::from_slice(&result.stdout).expect("command emits JSON")
}

/// Build the internal receipt for a candidate through the library derivation,
/// optionally splicing in a reported block, and return the path it was written
/// to. The `draft-receipt` CLI spelling is gone; the derivation stays internal.
pub fn draft(
    scratch: &Scratch,
    workspace: &Path,
    label: &str,
    module: &str,
    candidate: &Path,
    reported: Option<Value>,
) -> PathBuf {
    let mut receipt = napl::authoring::draft_receipt(workspace, "rust", module, candidate, None)
        .expect("the receipt derivation succeeds");
    if let Some(reported) = reported {
        receipt["reported"] = reported;
    }
    let path = scratch.root.join(format!("receipt-{label}.json"));
    write(&path, &String::from_utf8(canonical(&receipt)).unwrap());
    path
}

/// Turn a library commit report into the CliResult shape the tests read.
fn report_result(report: napl::commit::CommitReport) -> CliResult {
    CliResult {
        stdout: canonical(&report.payload),
        exit_code: napl::error::outcome_exit_code(report.outcome),
    }
}

/// Install a candidate directly through the guarded commit engine, escaping the
/// attribution requirement (tests that care about attribution use the
/// attribution helper).
pub fn commit(
    scratch: &Scratch,
    workspace: &Path,
    label: &str,
    module: &str,
    candidate: &Path,
) -> CliResult {
    let receipt = draft(scratch, workspace, label, module, candidate, None);
    report_result(napl::commit::commit(
        workspace, &receipt, candidate, None, true,
    ))
}

/// Install a receipt already written to a path, through the guarded engine.
pub fn commit_receipt(workspace: &Path, receipt: &Path, candidate: &Path) -> CliResult {
    report_result(napl::commit::commit(
        workspace, receipt, candidate, None, true,
    ))
}

/// Commit with an attribution update supplied through the guarded path.
pub fn commit_with_attribution(
    scratch: &Scratch,
    workspace: &Path,
    label: &str,
    module: &str,
    candidate: &Path,
    attribution: &str,
) -> CliResult {
    let receipt = draft(scratch, workspace, label, module, candidate, None);
    let attribution_path = scratch.root.join(format!("attribution-{label}.yaml"));
    write(&attribution_path, attribution);
    report_result(napl::commit::commit(
        workspace,
        &receipt,
        candidate,
        Some(&attribution_path),
        false,
    ))
}

/// Stage a candidate through the `add` CLI and install it through the
/// `commit --staged` CLI, returning the commit result. This drives the real
/// command surface end to end.
pub fn add_then_commit(
    workspace: &Path,
    module: &str,
    candidate: &Path,
    attribution: Option<&Path>,
) -> CliResult {
    let mut add_args: Vec<String> = vec![
        "add".to_string(),
        display(candidate),
        "--module".to_string(),
        module.to_string(),
    ];
    match attribution {
        Some(path) => {
            add_args.push("--attribution".to_string());
            add_args.push(display(path));
        }
        None => add_args.push("--no-verify".to_string()),
    }
    let add_refs: Vec<&str> = add_args.iter().map(String::as_str).collect();
    let staged = napl(workspace, &add_refs);
    if staged.exit_code != 0 {
        return staged;
    }
    let payload: Value = serde_json::from_slice(&staged.stdout).expect("add emits JSON");
    let record = payload["record"].as_str().expect("add names its record");
    napl(workspace, &["commit", "--staged", record])
}

/// Commit and assert it succeeded, returning the outcome payload.
pub fn commit_ok(
    scratch: &Scratch,
    workspace: &Path,
    label: &str,
    module: &str,
    candidate: &Path,
) -> Value {
    let result = commit(scratch, workspace, label, module, candidate);
    assert_eq!(
        result.exit_code,
        0,
        "commit of {module} failed: {}",
        String::from_utf8_lossy(&result.stdout)
    );
    serde_json::from_slice(&result.stdout).expect("commit emits JSON")
}

/// Canonical bytes, so a test writes exactly what the compiler would read back.
pub fn canonical(value: &Value) -> Vec<u8> {
    napl::canon::canonical_bytes(value)
}

/// A path as the CLI spells it.
pub fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The store's current head, or `None`.
pub fn head(workspace: &Path) -> Option<String> {
    use napl::store_view::ObjectSource;
    napl::disk::open(workspace)
        .head()
        .expect("head is readable")
}
