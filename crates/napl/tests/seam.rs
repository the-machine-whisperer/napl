//! Capture, proposals, kinds and the AGENTS.md block meeting through the
//! binary and the MCP server, over an anchored Python module.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{data_home, injected_event_id, local_area, plain, read, scratch, write, Scratch};
use napl::event_store::links;
use napl::review::conduct;
use serde_json::{json, Value};

const REFUNDS_PY: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n\n\ndef receipt(order):\n    return f\"refunded {order.id}\"\n";
const PARTIAL: &str = "\n\ndef partial_refund(order, amount):\n    return refund(order, amount)\n";
const PROMPT_PATH: &str = "requirements/refunds.napl";
const PROMPT: &str = "---\nmodule: refunds\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Refunds\n\nA refund above the order total is refused. A refund lowers the balance.\n";
const ADDED: &str = "A partial refund keeps the order open.";

fn anchored(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("app/refunds.py"), REFUNDS_PY);
    write(&ws.join(PROMPT_PATH), PROMPT);
    write(&ws.join("README.md"), "outside the covers\n");
    (scratch, ws)
}

fn pipe(cwd: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(cwd)
        .env("XDG_DATA_HOME", data_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "napl {args:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn napl(cwd: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&pipe(cwd, args, "")).unwrap()
}

fn hook(cwd: &Path, event: &str, extra: Value) -> Option<Value> {
    let mut payload = json!({"session_id": "s1", "prompt_id": "turn-1", "cwd": cwd});
    for (key, value) in extra.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    let output = pipe(cwd, &["hook", "claude-code", event], &payload.to_string());
    (!output.is_empty()).then(|| serde_json::from_str(&output).unwrap())
}

fn prompted(cwd: &Path, prompt: &str) -> String {
    let reply = hook(cwd, "prompt", json!({"prompt": prompt})).unwrap();
    injected_event_id(
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap(),
    )
}

fn tool(cwd: &Path, workspace: &Path, name: &str, arguments: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let output = pipe(
        cwd,
        &["mcp", "--workspace", workspace.to_str().unwrap()],
        &format!("{line}\n"),
    );
    let reply: Value = serde_json::from_str(&output).unwrap();
    reply["result"]["structuredContent"].clone()
}

fn sentence_id(state: &Value, text: &str) -> String {
    state["modules"][0]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|section| section["sentences"].as_array().unwrap())
        .find(|sentence| plain(&sentence["text"]) == text)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn land_baseline(ws: &Path) {
    pipe(ws, &["add", "--module", "refunds"], "");
    pipe(ws, &["commit"], "");
}

fn blamed(ws: &Path) -> Vec<(Value, String)> {
    napl(ws, &["blame", "app/refunds.py"])["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| {
            (
                claim["lines"].clone(),
                claim["text"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn a_captured_prompt_becomes_an_approved_anchored_landing_that_blame_and_agents_md_answer() {
    let (scratch, ws) = anchored("seam-anchored");
    land_baseline(&ws);
    napl(&ws, &["export", "agents-block", "--write"]);
    assert!(read(&ws.join("AGENTS.md")).contains("- refunds: 1 section\n"));

    let link = scratch.root.join("link");
    std::os::unix::fs::symlink(&ws, &link).unwrap();
    let below = link.join("app");
    assert_eq!(
        links::data_dir(&below).unwrap(),
        links::data_dir(&ws).unwrap()
    );

    assert!(hook(&below, "session-start", json!({"source": "startup"})).is_some());
    let event = prompted(&below, "allow partial refunds");
    write(
        &ws.join("app/refunds.py"),
        &format!("{REFUNDS_PY}{PARTIAL}"),
    );
    hook(
        &below,
        "post-tool",
        json!({"tool_name": "Edit", "tool_input": {"file_path": ws.join("app/refunds.py")}}),
    );

    let state = tool(
        &ws,
        &link,
        "napl_state",
        json!({"depth": "full", "scope": {"paths": ["app/refunds.py"]}}),
    );
    assert_eq!(state["modules"][0]["kind"], "anchored", "{state}");
    assert_eq!(
        state["undispositioned"][0]["promptEventId"],
        json!(event),
        "{state}"
    );
    assert_eq!(
        state["undispositioned"][0]["editedPaths"],
        json!(["app/refunds.py"]),
        "{state}"
    );

    let lowers = sentence_id(&state, "A refund lowers the balance.");
    let proposed = tool(
        &ws,
        &link,
        "napl_propose",
        json!({
            "promptEventIds": [event],
            "disposition": "amended",
            "module": "refunds",
            "rationale": "partial refunds",
            "ops": [{"op": "add-section", "title": "Partial refunds", "level": 2, "sentences": [ADDED]}],
            "attribution": [
                {"sentence": {"promptLines": [12, 12]}, "path": "app/refunds.py", "lines": [17, 18]},
                {"sentence": lowers, "path": "app/refunds.py", "lines": [9, 9]},
            ],
        }),
    );
    assert_eq!(proposed["outcome"], "proposed", "{proposed}");
    assert_eq!(proposed["policy"]["mode"], "review");
    assert_eq!(proposed["policy"]["needsApproval"], true);
    let id = proposed["proposalId"].as_str().unwrap();
    assert_eq!(read(&ws.join(PROMPT_PATH)), PROMPT);

    let reviewed = conduct(
        &ws,
        "tester",
        &mut std::io::Cursor::new("y\n"),
        &mut Vec::new(),
    )
    .unwrap();
    let decided = &reviewed["decisions"][0];
    assert!(decided["landed"].is_string(), "{reviewed}");
    assert!(decided.get("agentsBlockRefused").is_none(), "{reviewed}");
    assert_eq!(napl(&ws, &["proposal", "show", id])["state"], "landed");
    assert!(read(&ws.join(PROMPT_PATH)).contains(ADDED));

    let status = napl(&ws.join("app"), &["status"]);
    assert!(status.get("undispositioned").is_none(), "{status}");
    assert!(status.get("captureGaps").is_none(), "{status}");
    assert!(status.get("proposals").is_none(), "{status}");
    assert_eq!(status["pending"], json!([]), "{status}");

    let claims = blamed(&ws);
    assert!(
        claims.contains(&(json!([17, 18]), ADDED.to_string())),
        "{claims:?}"
    );
    assert_eq!(
        claims
            .iter()
            .filter(|(lines, _)| *lines == json!([9, 9]))
            .collect::<Vec<_>>(),
        [&(json!([9, 9]), "A refund lowers the balance.".to_string())],
        "a claim names its sentence and never the others on the same line"
    );
    let block = read(&ws.join("AGENTS.md"));
    assert!(block.contains("- refunds: 2 sections\n") && !block.contains("Partial refunds"));
    assert!(
        hook(&below, "stop", json!({})).is_none(),
        "nothing is left to remind about"
    );
}

#[test]
fn an_auto_policy_lands_an_anchored_amendment_at_once_and_says_so() {
    let (_scratch, ws) = anchored("seam-auto");
    land_baseline(&ws);
    write(
        &ws.join(napl::review::POLICY_FILE),
        r#"{"v":1,"mode":"auto"}"#,
    );
    conduct(
        &ws,
        "tester",
        &mut std::io::Cursor::new("y\n"),
        &mut Vec::new(),
    )
    .unwrap();
    napl(&ws, &["export", "agents-block", "--write"]);

    let event = prompted(&ws, "name the limit");
    let proposed = tool(
        &ws,
        &ws,
        "napl_propose",
        json!({
            "promptEventIds": [event],
            "disposition": "amended",
            "module": "refunds",
            "ops": [{"op": "add-section", "title": "Limits", "level": 2, "sentences": ["The limit is fifty."]}],
            "attribution": [{"sentence": {"promptLines": [12, 12]}, "path": "app/refunds.py", "lines": [3, 3]}],
        }),
    );
    assert_eq!(proposed["outcome"], "landed", "{proposed}");
    assert_eq!(proposed["policy"]["mode"], "auto");
    assert_eq!(proposed["policy"]["needsApproval"], false);
    assert!(read(&ws.join(PROMPT_PATH)).contains("The limit is fifty."));
    let block = read(&ws.join("AGENTS.md"));
    assert!(block.contains("- refunds: 2 sections\n") && !block.contains("Limits"));
    assert!(blamed(&ws).contains(&(json!([3, 3]), "The limit is fifty.".to_string())));
}

#[test]
fn claims_follow_the_kind_and_a_block_that_cannot_refresh_never_fails_a_landing() {
    let (_scratch, ws) = anchored("seam-claims");
    write(
        &ws.join("policy.napl"),
        "---\nmodule: policy\nkind: spec\n---\n# Policy\n\nRefunds are logged.\n",
    );
    let event = prompted(&ws, "check the claims");
    let propose = |module: &str, claim: Value| {
        tool(&ws, &ws, "napl_propose", json!({
            "promptEventIds": [event],
            "disposition": "amended",
            "module": module,
            "ops": [{"op": "add-section", "title": "Notes", "level": 2, "sentences": ["Notes are kept."]}],
            "attribution": [claim],
        }))["refusal"]["code"]
            .clone()
    };
    let claim = |path: &str, line: usize| json!({"sentence": {"promptLines": [line, line]}, "path": path, "lines": "file"});
    assert_eq!(
        propose("refunds", claim("README.md", 12)),
        "attribution-out-of-cover"
    );
    assert_eq!(
        propose("refunds", claim("app/refunds.py", 10)),
        "reference-unresolvable",
        "a heading is not claimable"
    );
    assert_eq!(
        propose("policy", claim("app/refunds.py", 10)),
        "attribution-out-of-cover"
    );

    write(&ws.join("AGENTS.md"), "<!-- napl:state:begin v1 -->\n");
    pipe(&ws, &["add", "--module", "refunds"], "");
    let committed = napl(&ws, &["commit"]);
    let report = &committed["outcomes"][0]["report"];
    assert_eq!(report["outcome"], "success", "{committed}");
    assert!(
        report["agentsBlockRefused"]
            .as_str()
            .unwrap()
            .contains("AGENTS.md"),
        "{committed}"
    );
    assert_eq!(
        read(&ws.join("AGENTS.md")),
        "<!-- napl:state:begin v1 -->\n"
    );
}

const RECEIPTS: &str = "A receipt names the order.";
const SHIFT: &str = "# one\n# two\n# three\n";
const REWRITTEN: &str = "def unrelated():\n    pass\n";

fn proposed_claims(ws: &Path) -> String {
    land_baseline(ws);
    let event = prompted(ws, "say what a receipt holds");
    let state = tool(ws, ws, "napl_state", json!({"depth": "full"}));
    let lowers = sentence_id(&state, "A refund lowers the balance.");
    let proposed = tool(
        ws,
        ws,
        "napl_propose",
        json!({
            "promptEventIds": [event],
            "disposition": "amended",
            "module": "refunds",
            "ops": [{"op": "add-section", "title": "Receipts", "level": 2, "sentences": [RECEIPTS]}],
            "attribution": [
                {"sentence": {"promptLines": [12, 12]}, "path": "app/refunds.py", "lines": [13, 14]},
                {"sentence": lowers, "path": "app/refunds.py", "lines": [9, 9]},
            ],
        }),
    );
    proposed["proposalId"].as_str().unwrap().to_string()
}

fn approve(ws: &Path) -> Value {
    conduct(
        ws,
        "tester",
        &mut std::io::Cursor::new("y\n"),
        &mut Vec::new(),
    )
    .unwrap()["decisions"][0]
        .clone()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn shifted_claims() -> [(Value, String); 2] {
    [
        (json!([16, 17]), RECEIPTS.to_string()),
        (json!([12, 12]), "A refund lowers the balance.".to_string()),
    ]
}

#[test]
fn claims_follow_their_lines_through_edits_made_between_propose_and_approval() {
    let (_scratch, ws) = anchored("claims-shift");
    let id = proposed_claims(&ws);
    write(&ws.join("app/refunds.py"), &format!("{SHIFT}{REFUNDS_PY}"));

    let decided = approve(&ws);
    assert!(decided["landed"].is_string(), "{decided}");
    assert_eq!(napl(&ws, &["proposal", "show", &id])["state"], "landed");
    let claims = blamed(&ws);
    for claim in shifted_claims() {
        assert!(claims.contains(&claim), "{claim:?} in {claims:?}");
    }
}

#[test]
fn a_claim_whose_lines_were_rewritten_is_dropped_and_listed_while_the_sentence_lands() {
    let (_scratch, ws) = anchored("claims-lost");
    let id = proposed_claims(&ws);
    write(&ws.join("app/refunds.py"), REWRITTEN);

    let decided = approve(&ws);
    assert!(decided["landed"].is_string(), "{decided}");
    assert!(decided.get("unrealized").is_none(), "{decided}");
    assert_eq!(dropped_lines(&decided), [json!([13, 14]), json!([9, 9])]);
    assert_eq!(napl(&ws, &["proposal", "show", &id])["state"], "landed");
    assert!(read(&ws.join(PROMPT_PATH)).contains(RECEIPTS));
    assert_eq!(blamed(&ws), []);
}

#[test]
fn a_malformed_claim_still_returns_the_proposal_to_proposed_and_names_it() {
    let (_scratch, ws) = anchored("claims-malformed");
    let id = proposed_claims(&ws);
    let draft = local_area(&ws).join(format!("proposals/{id}.json"));
    let mut proposal: Value = serde_json::from_str(&read(&draft)).unwrap();
    proposal["attribution"][0]["lines"] = json!([13, 400]);
    write(&draft, &proposal.to_string());
    write(&ws.join("app/refunds.py"), REWRITTEN);

    let decided = approve(&ws);
    let refusal = decided["unrealized"].as_str().unwrap();
    assert!(refusal.contains("app/refunds.py"), "{refusal}");
    assert!(refusal.contains("lines 13-400"), "{refusal}");
    let shown = napl(&ws, &["proposal", "show", &id]);
    assert_eq!(shown["state"], "proposed", "{shown}");
    assert_eq!(shown["reason"], json!(refusal), "{shown}");
    assert_eq!(read(&ws.join(PROMPT_PATH)), PROMPT, "nothing landed");
    assert!(!ws.join(".napl/store/proposals").join(&id).exists());
}

fn elsewhere(ws: &Path, scratch: &Path, name: &str) -> PathBuf {
    let copy = scratch.join(name);
    copy_tree(ws, &copy);
    copy
}

struct Teammates {
    _scratch: Scratch,
    id: String,
    same: PathBuf,
    moved: PathBuf,
    rewritten: PathBuf,
}

fn shared_to_teammates(label: &str, fingerprinted: bool) -> Teammates {
    let (scratch, ws) = anchored(label);
    let id = proposed_claims(&ws);
    if !fingerprinted {
        let draft = local_area(&ws).join(format!("proposals/{id}.json"));
        let mut held: Value = serde_json::from_str(&read(&draft)).unwrap();
        assert!(held.as_object_mut().unwrap().remove("claimSalts").is_some());
        write(&draft, &held.to_string());
    }
    napl(&ws, &["proposal", "share", &id]);
    let same = elsewhere(&ws, &scratch.root, "same");
    let moved = elsewhere(&ws, &scratch.root, "moved");
    let rewritten = elsewhere(&ws, &scratch.root, "rewritten");
    let shifted = format!("{SHIFT}{REFUNDS_PY}");
    write(&moved.join("app/refunds.py"), &shifted);
    write(
        &rewritten.join("app/refunds.py"),
        &shifted.replace("refunded {order.id}", "paid back {order.id}"),
    );
    Teammates {
        _scratch: scratch,
        id,
        same,
        moved,
        rewritten,
    }
}

fn stays_landed(ws: &Path, id: &str) {
    let shown = napl(ws, &["proposal", "show", id]);
    assert_eq!(shown["state"], "landed", "{shown}");
}

fn landed_whole(ws: &Path, id: &str) -> Vec<(Value, String)> {
    let landed = approve(ws);
    assert!(landed["landed"].is_string(), "{landed}");
    assert!(landed.get("unclaimed").is_none(), "{landed}");
    stays_landed(ws, id);
    blamed(ws)
}

#[test]
fn a_shared_claim_approved_elsewhere_lands_the_stretches_it_places_and_lists_the_rest() {
    let teammates = shared_to_teammates("claims-shared", true);

    let claims = landed_whole(&teammates.moved, &teammates.id);
    for claim in shifted_claims() {
        assert!(claims.contains(&claim), "{claim:?} in {claims:?}");
    }
    assert_eq!(landed_whole(&teammates.same, &teammates.id).len(), 2);

    let partly = approve(&teammates.rewritten);
    assert!(partly["landed"].is_string(), "{partly}");
    assert_eq!(dropped_lines(&partly), [json!([14, 14])]);
    stays_landed(&teammates.rewritten, &teammates.id);
    let claims = blamed(&teammates.rewritten);
    assert!(
        claims.contains(&(json!([16, 16]), RECEIPTS.to_string())),
        "{claims:?}"
    );
    assert_eq!(claims.len(), 2, "{claims:?}");
}

#[test]
fn a_shared_claim_with_no_record_is_kept_only_on_the_bytes_it_was_read_from() {
    let teammates = shared_to_teammates("claims-shared-unrecorded", false);

    let unfingerprinted = approve(&teammates.moved);
    assert!(unfingerprinted["landed"].is_string(), "{unfingerprinted}");
    assert_eq!(
        dropped_lines(&unfingerprinted),
        [json!([13, 14]), json!([9, 9])]
    );
    assert_eq!(blamed(&teammates.moved), []);
    assert_eq!(landed_whole(&teammates.same, &teammates.id).len(), 2);
}

fn dropped_lines(decided: &Value) -> Vec<Value> {
    decided["unclaimed"]
        .as_array()
        .unwrap_or_else(|| panic!("{decided}"))
        .iter()
        .map(|entry| {
            assert_eq!(entry["path"], "app/refunds.py", "{decided}");
            assert!(
                entry["sentence"].is_string()
                    || entry["sentence"] == json!({"promptLines": [12, 12]}),
                "{decided}"
            );
            entry["lines"].clone()
        })
        .collect()
}

fn waits_for_publication<T: Send + 'static>(
    ws: &Path,
    writer: impl FnOnce() -> T + Send + 'static,
) -> T {
    let store = napl::disk::open(ws);
    let held = napl::disk::take_lock(&store, napl::disk::PUBLISH_LOCK).unwrap();
    let running = std::thread::spawn(writer);
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert!(
        !running.is_finished(),
        "the writer did not wait for the publication"
    );
    napl::disk::release_lock(held).unwrap();
    running.join().unwrap()
}

fn cli(ws: &Path, args: &[&str]) -> impl FnOnce() + Send + 'static {
    let ws = ws.to_path_buf();
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        pipe(&ws, &args, "");
    }
}

#[test]
fn every_wave_2_writer_waits_for_a_publication_in_flight() {
    let (_scratch, ws) = anchored("writers-wait");
    let id = proposed_claims(&ws);
    waits_for_publication(&ws, cli(&ws, &["proposal", "share", &id]));

    let approving = ws.clone();
    let decided = waits_for_publication(&ws, move || approve(&approving));
    assert!(decided["landed"].is_string(), "{decided}");

    write(
        &ws.join("app/refunds.py"),
        &format!("{REFUNDS_PY}{PARTIAL}"),
    );
    pipe(&ws, &["add", "--module", "refunds"], "");
    waits_for_publication(&ws, cli(&ws, &["commit"]));

    write(
        &ws.join(napl::review::POLICY_FILE),
        r#"{"v":1,"mode":"auto"}"#,
    );
    let deciding = ws.clone();
    let policy = waits_for_publication(&ws, move || approve(&deciding));
    assert_eq!(policy["subject"]["kind"], "policy", "{policy}");

    waits_for_publication(&ws, cli(&ws, &["remove", "refunds"]));
    assert_eq!(napl(&ws, &["fsck"])["healthy"], json!(true));
}
