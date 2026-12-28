mod common;
#[cfg(unix)]
#[path = "common/repo.rs"]
mod repo;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{napl, scratch, write, Scratch};
use napl::amend::{amend, AmendInput};
use napl::canon::canonical_bytes;
use napl::error::{outcome_exit_code, OutcomeCode};
use napl::event_store::links::PromptEvent;
use napl::event_store::normalize::normalize;
use napl::mcp::{handle_line, tool_definitions, Session};
use napl::requires::{self, Pin};
use napl::review::{decision_json, parse_policy, Subject};
use napl_store::store_hash::ObjectKind;
use napl_store::store_kinds::validate_payload;
use serde_json::{json, Value};

const PRICING: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\nA quote takes order lines.\n\n## Shipping\n\nShipping is free from 10000 cents. Otherwise shipping is 490 cents.\n\n## Tax\n\nVAT is 2000 basis points.\n";
const MINIMUM_PER_KIND: usize = 5;
const EDGES: [u64; 11] = [
    1000, 2000, 5000, 10000, 15000, 20000, 30000, 45000, 60000, 120000, 300000,
];

struct Fixture {
    name: String,
    valid: bool,
    body: Value,
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/contracts")
}

fn fixtures(interface: &str) -> Vec<Fixture> {
    let dir = root().join(interface);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    let found: Vec<Fixture> = paths
        .iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let valid = match name.split_once('-') {
                Some(("valid", _)) => true,
                Some(("invalid", _)) => false,
                _ => panic!("{name} is neither valid-* nor invalid-*"),
            };
            let body = serde_json::from_str(&std::fs::read_to_string(path).unwrap())
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            Fixture {
                name: format!("{interface}/{name}"),
                valid,
                body,
            }
        })
        .collect();
    for valid in [true, false] {
        assert!(
            found
                .iter()
                .filter(|fixture| fixture.valid == valid)
                .count()
                >= MINIMUM_PER_KIND,
            "{interface} needs at least {MINIMUM_PER_KIND} fixtures of each kind"
        );
    }
    found
}

fn judge(interface: &str, check: impl Fn(&Fixture) -> Result<(), String>) {
    let failures: Vec<String> = fixtures(interface)
        .iter()
        .filter_map(|fixture| {
            check(fixture)
                .err()
                .map(|why| format!("{}: {why}", fixture.name))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn holds(valid: bool, accepted: Result<(), String>) -> Result<(), String> {
    match (valid, accepted) {
        (true, outcome) => outcome,
        (false, Ok(())) => Err("an invalid fixture was accepted".to_string()),
        (false, Err(_)) => Ok(()),
    }
}

fn matches(schema: &Value, value: &Value) -> Result<(), String> {
    if let Some(options) = schema.get("anyOf").and_then(Value::as_array) {
        if !options.iter().any(|option| matches(option, value).is_ok()) {
            return Err(format!("{value} matches no option"));
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.contains(value) {
            return Err(format!("{value} is not in {allowed:?}"));
        }
    }
    if let Some(minimum) = schema.get("minimum").and_then(Value::as_u64) {
        if value.as_u64().is_some_and(|number| number < minimum) {
            return Err(format!("{value} is below {minimum}"));
        }
    }
    let kinds: Vec<&str> = match schema.get("type") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let is = |kind: &&str| match *kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    };
    if !kinds.is_empty() && !kinds.iter().any(is) {
        return Err(format!("{value} is not {kinds:?}"));
    }
    if let Some(members) = value.as_object() {
        for name in schema["required"].as_array().into_iter().flatten() {
            if !members.contains_key(name.as_str().unwrap()) {
                return Err(format!("{value} lacks {name}"));
            }
        }
        for (name, member) in members {
            match schema["properties"].get(name) {
                Some(inner) => matches(inner, member)?,
                None if schema["additionalProperties"] == false => {
                    return Err(format!("{name} is not a member of {value}"))
                }
                None if schema["additionalProperties"].is_object() => {
                    matches(&schema["additionalProperties"], member)?
                }
                None => {}
            }
        }
    }
    if let (Some(items), Some(elements)) = (schema.get("items"), value.as_array()) {
        for element in elements {
            matches(items, element)?;
        }
    }
    Ok(())
}

fn tool_schema(tool: &str, member: &str) -> Value {
    tool_definitions()
        .as_array()
        .unwrap()
        .iter()
        .find(|definition| definition["name"] == tool)
        .unwrap()[member]
        .clone()
}

fn pricing(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let ws = dir.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("quote/pricing.napl"), PRICING);
    (dir, ws)
}

fn ask(ws: &Path, method: &str, params: Value) -> Value {
    let mut session = Session::new(Some(ws.to_path_buf()));
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    handle_line(&mut session, &line).expect("a request is answered")
}

#[test]
fn i01_tool_calls_are_accepted_or_refused_as_their_fixtures_say() {
    judge("I-01", |fixture| {
        let (_dir, ws) = pricing("i01");
        let tool = fixture.body["tool"].as_str().unwrap();
        let arguments = fixture.body["arguments"].clone();
        let reply = ask(
            &ws,
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
        );
        if let Some(code) = fixture.body["rpcError"].as_i64() {
            return (reply["error"]["code"] == code)
                .then_some(())
                .ok_or_else(|| reply.to_string());
        }
        let result = &reply["result"];
        let structured = &result["structuredContent"];
        matches(&tool_schema(tool, "outputSchema"), structured)?;
        if fixture.valid {
            matches(&tool_schema(tool, "inputSchema"), &arguments)?;
            return (result["isError"] == false)
                .then_some(())
                .ok_or_else(|| reply.to_string());
        }
        (result["isError"] == true && structured["refusal"]["code"] == fixture.body["code"])
            .then_some(())
            .ok_or_else(|| reply.to_string())
    });
}

#[test]
fn i02_resources_and_prompts_answer_as_their_fixtures_say() {
    judge("I-02", |fixture| {
        let (_dir, ws) = pricing("i02");
        let reply = ask(
            &ws,
            fixture.body["method"].as_str().unwrap(),
            fixture.body["params"].clone(),
        );
        let answered = match fixture.body["rpcError"].as_i64() {
            Some(code) => reply["error"]["code"] == code,
            None => reply.get("result").is_some() && reply.get("error").is_none(),
        };
        (answered && fixture.body.get("rpcError").is_some() != fixture.valid)
            .then_some(())
            .ok_or_else(|| reply.to_string())
    });
}

fn hook(ws: &Path, args: &[&str], input: &[u8]) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    assert!(
        child.wait().unwrap().success(),
        "a hook never fails its harness"
    );
}

#[test]
fn i03_payloads_normalize_to_the_event_or_leave_a_capture_gap() {
    judge("I-03", |fixture| {
        let harness = fixture.body["harness"].as_str().unwrap();
        let event = fixture.body["event"].as_str().unwrap();
        if fixture.valid {
            let payload = fixture.body["payload"].as_object().unwrap();
            let expect = &fixture.body["expect"];
            let at = expect["at"].as_str().unwrap();
            let normalized = normalize(harness, event, payload, "/fallback", at);
            return (normalized == *expect)
                .then_some(())
                .ok_or_else(|| normalized.to_string());
        }
        let (_dir, ws) = pricing("i03");
        hook(
            &ws,
            &["hook", harness, event],
            fixture.body["raw"].as_str().unwrap().as_bytes(),
        );
        let status: Value = serde_json::from_slice(&napl(&ws, &["status"]).stdout).unwrap();
        let reasons: Vec<&Value> = status["captureGaps"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|gap| &gap["reason"])
            .collect();
        (reasons == [&fixture.body["reason"]])
            .then_some(())
            .ok_or_else(|| status.to_string())
    });
}

#[test]
fn i05_prompt_references_are_keyed_and_never_carry_the_prompt() {
    let key = [7u8; 32];
    judge("I-05", |fixture| {
        let held = &fixture.body["event"];
        let text = |name: &str| held[name].as_str().map(str::to_string);
        let event = PromptEvent {
            id: text("id").unwrap(),
            harness: text("harness").unwrap(),
            session: text("session").unwrap(),
            turn: text("turn"),
            parent: text("parent"),
            prompt: text("prompt").unwrap(),
            at: text("at").unwrap(),
            edited_paths: Vec::new(),
        };
        let reference = napl::proposals::prompt_ref(&key, &event);
        holds(
            fixture.valid,
            (reference == fixture.body["ref"])
                .then_some(())
                .ok_or_else(|| reference.to_string()),
        )
    });
}

#[test]
fn i06_ops_apply_or_are_refused_with_the_code_their_fixture_names() {
    judge("I-06", |fixture| {
        let (_dir, ws) = pricing("i06");
        let outcome = amend(&AmendInput {
            workspace: &ws,
            module_path: "quote/pricing.napl",
            base: PRICING,
            ops: &fixture.body["ops"],
            attribution: None,
        });
        match (fixture.valid, outcome) {
            (true, Ok(_)) => Ok(()),
            (false, Err(refusal)) => (refusal.code == fixture.body["code"].as_str().unwrap())
                .then_some(())
                .ok_or_else(|| refusal.to_json().to_string()),
            (_, outcome) => Err(format!("{outcome:?}")),
        }
    });
}

fn record_check(kind: ObjectKind, value: &Value) -> Result<(), String> {
    validate_payload(kind, &canonical_bytes(value))
}

#[test]
fn i07_decisions_are_the_records_the_store_accepts() {
    judge("I-07", |fixture| {
        holds(
            fixture.valid,
            record_check(ObjectKind::Decision, &fixture.body),
        )
    });
    for surface in ["tty", "elicitation", "ide", "auto-policy"] {
        let subject = Subject {
            kind: "proposal",
            id: "p-1".to_string(),
        };
        let written = decision_json(&subject, "approved", "dev@example.org", surface, Some(12));
        assert_eq!(
            record_check(ObjectKind::Decision, &written),
            Ok(()),
            "{surface}"
        );
    }
}

#[test]
fn i08_verdicts_and_the_drift_report_hold_their_shape() {
    let report = tool_schema("napl_check", "outputSchema");
    judge("I-08", |fixture| {
        let value = &fixture.body["value"];
        let outcome = match fixture.body["kind"].as_str().unwrap() {
            "verdict" => record_check(ObjectKind::Verdict, value),
            "verdict-detail" => record_check(ObjectKind::VerdictDetail, value),
            _ => matches(&report, value),
        };
        holds(fixture.valid, outcome)
    });
    let (_dir, ws) = pricing("i08-report");
    write(&ws.join("app/code.py"), "def one():\n    return 1\n");
    assert_eq!(napl(&ws, &["init", "--seed", "app"]).exit_code, 0);
    let seeded = std::fs::read_to_string(ws.join("app/app.napl")).unwrap();
    write(
        &ws.join("app/app.napl"),
        &format!("{seeded}\nOne is one.\n"),
    );
    for args in [["add", "app/app.napl"].as_slice(), ["commit"].as_slice()] {
        let result = napl(&ws, args);
        assert_eq!(
            result.exit_code,
            0,
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }
    let reply = ask(
        &ws,
        "tools/call",
        json!({"name": "napl_check", "arguments": {}}),
    );
    let produced = &reply["result"]["structuredContent"];
    assert_eq!(matches(&report, produced), Ok(()), "{produced}");
    assert!(
        produced["findings"]
            .as_array()
            .is_some_and(|findings| !findings.is_empty()),
        "{produced}"
    );
}

#[test]
fn i10_policies_parse_or_are_refused_as_invalid() {
    judge("I-10", |fixture| {
        let bytes = match fixture.body["text"].as_str() {
            Some(text) => text.as_bytes().to_vec(),
            None => canonical_bytes(&fixture.body["policy"]),
        };
        holds(
            fixture.valid,
            parse_policy(&bytes)
                .map(|_| ())
                .map_err(|failure| failure.detail),
        )
    });
}

fn merge_commit(ws: &Path, module: &str, prose: &str) -> String {
    write(
        &ws.join(format!("crates/{module}/{module}.napl")),
        &format!("---\nmodule: {module}\ndeps: []\nroots: [{module}]\ntargets: [rust]\n---\n# {module}\n\n{prose}\n"),
    );
    write(
        &ws.join(format!("crates/{module}/src/api.rs")),
        "pub fn one() -> u32 { 1 }\n",
    );
    let staged = napl(ws, &["add", "--module", module]);
    let record: Value = serde_json::from_slice(&staged.stdout).unwrap();
    let landed = napl(
        ws,
        &["commit", "--staged", record["record"].as_str().unwrap()],
    );
    assert_eq!(
        landed.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&landed.stdout)
    );
    common::head(ws).expect("a commit moves HEAD")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
fn i12_git_integration_writes_the_attributes_and_repairs_only_as_specified() {
    let dir = scratch("i12-diverged");
    let ours_ws = dir.root.join("ws");
    std::fs::create_dir_all(&ours_ws).unwrap();
    let repository = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&ours_ws)
        .status()
        .unwrap();
    assert!(repository.success());
    assert_eq!(napl(&ours_ws, &["init"]).exit_code, 0);
    let attributes = std::fs::read_to_string(ours_ws.join(".gitattributes")).unwrap();
    merge_commit(&ours_ws, "alpha", "Expose a greeting.");
    let theirs_ws = dir.root.join("theirs");
    copy_tree(&ours_ws, &theirs_ws);
    let ours = merge_commit(&ours_ws, "beta", "Count to two.");
    let theirs = merge_commit(&theirs_ws, "gamma", "Count to three.");
    copy_tree(
        &theirs_ws.join(".napl/store/objects"),
        &ours_ws.join(".napl/store/objects"),
    );
    let mut copies = 0;
    let mut checked = |fixture: &Fixture| match fixture.body["kind"].as_str().unwrap() {
        "gitattributes" => fixture.body["lines"]
            .as_array()
            .unwrap()
            .iter()
            .try_for_each(|line| {
                let line = line.as_str().unwrap();
                attributes
                    .lines()
                    .any(|held| held == line)
                    .then_some(())
                    .ok_or_else(|| format!("init does not write {line:?}"))
            }),
        "gitattributes-absent" => {
            let line = fixture.body["line"].as_str().unwrap();
            (!attributes.lines().any(|held| held == line))
                .then_some(())
                .ok_or_else(|| format!("init writes {line:?}"))
        }
        _ => {
            copies += 1;
            let ws = dir.root.join(format!("merge-{copies}"));
            copy_tree(&ours_ws, &ws);
            let args: Vec<String> = fixture.body["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| {
                    arg.as_str()
                        .unwrap()
                        .replace("$OURS", &ours)
                        .replace("$THEIRS", &theirs)
                })
                .collect();
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let result = napl(&ws, &words);
            let body: Value = serde_json::from_slice(&result.stdout).unwrap_or(Value::Null);
            let exit = fixture.body["exit"].as_i64().unwrap();
            if i64::from(result.exit_code) != exit {
                return Err(format!("exit {} with {body}", result.exit_code));
            }
            ["result", "written", "theirsSource"]
                .iter()
                .try_for_each(|member| match fixture.body.get(member) {
                    Some(wanted) if body[member] != *wanted => {
                        Err(format!("{member} is {}, not {wanted}", body[member]))
                    }
                    _ => Ok(()),
                })
        }
    };
    let failures: Vec<String> = fixtures("I-12")
        .iter()
        .filter_map(|fixture| {
            checked(fixture)
                .err()
                .map(|why| format!("{}: {why}", fixture.name))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn intent_schema() -> Value {
    let text = json!({"type": "string"});
    let row = |members: &[&str]| {
        let properties: serde_json::Map<String, Value> = members
            .iter()
            .map(|name| ((*name).to_string(), text.clone()))
            .collect();
        json!({"type": "array", "items": {"type": "object", "required": members, "additionalProperties": false, "properties": properties}})
    };
    let files = json!({"type": "array", "items": {"type": "object", "required": ["module", "path"], "additionalProperties": false, "properties": {"module": text, "path": {"type": ["string", "null"]}}}});
    json!({
        "type": "object",
        "required": ["sentencesAdded", "sentencesChanged", "sentencesRemoved", "uncoveredHunks", "outsideCovers", "promptRefs", "undispositioned", "pendingProposals", "policyChanged"],
        "additionalProperties": false,
        "properties": {
            "sentencesAdded": row(&["module", "sentence"]),
            "sentencesChanged": row(&["module", "before", "after"]),
            "sentencesRemoved": row(&["module", "sentence"]),
            "uncoveredHunks": {"type": ["array", "null"], "items": {"type": "object", "required": ["module", "path"], "additionalProperties": false, "properties": {"module": text, "path": text, "lines": {"type": "array", "items": {"type": "integer"}}, "deleted": {"type": "integer", "minimum": 1}, "proposal": text}}},
            "outsideCovers": {"type": ["array", "null"], "items": text},
            "promptRefs": {"type": "array", "items": {"type": "object", "required": ["id"], "additionalProperties": false, "properties": {"id": text, "hmac": text, "harness": text, "session": text, "turn": text, "parent": text}}},
            "undispositioned": {"type": "null"},
            "pendingProposals": row(&["id", "module", "state"]),
            "policyChanged": {"type": ["boolean", "null"]},
            "unexplainedSpecs": files,
            "newSpecs": files,
            "warnings": {"type": "array", "items": {"type": "object", "required": ["code", "level", "path", "field", "detail"], "additionalProperties": false, "properties": {"code": text, "level": {"enum": ["warn"]}, "path": text, "field": text, "detail": text}}},
        },
    })
}

#[test]
fn i13_the_intent_diff_holds_exactly_the_declared_members() {
    let schema = intent_schema();
    judge("I-13", |fixture| {
        holds(fixture.valid, matches(&schema, &fixture.body["body"]))
    });
}

#[cfg(unix)]
#[test]
fn i13_the_binary_emits_an_intent_diff_of_that_shape() {
    use repo::{approve, ci, commit_all, git, pr_diff, spec_head, workspace};
    let dir = scratch("i13");
    let root = dir.root.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let ws = workspace(&root, ".");
    let base = spec_head(&ws);
    let base_commit = git(&root, &["rev-parse", "HEAD"]);
    approve(&root, "shipping", "Express orders ship the same day.");
    commit_all(&root, "express");
    let args = [
        "intent-diff",
        "--base",
        &base,
        "--base-policy-absent",
        "--hunks",
        "-",
    ];
    let (code, body) = ci(&root, &args, &pr_diff(&root, &base_commit));
    assert_eq!(code, 0, "{body}");
    assert_eq!(matches(&intent_schema(), &body), Ok(()), "{body}");
    assert!(
        !body["sentencesAdded"].as_array().unwrap().is_empty(),
        "{body}"
    );
}

fn telemetry_schema() -> Value {
    let count = json!({"type": "integer", "minimum": 0});
    let counts = json!({"type": "object", "additionalProperties": count});
    let outcomes = [
        "captured",
        "amended",
        "no-spec-change",
        "transient",
        "deferred",
        "abandoned",
        "other",
    ];
    let members: serde_json::Map<String, Value> = outcomes
        .iter()
        .map(|name| (name.to_string(), count.clone()))
        .collect();
    let per_harness = json!({"type": "object", "required": outcomes, "additionalProperties": false, "properties": members});
    let group = |member: &str, inner: Value| json!({"type": "object", "required": [member], "additionalProperties": false, "properties": {member: inner}});
    json!({
        "type": "object",
        "required": ["v", "project", "week", "napl", "proposals", "dispositions", "captureGaps", "decisions", "mcpSessions", "sessions", "activePrincipals"],
        "additionalProperties": false,
        "properties": {
            "v": {"enum": [1]},
            "project": {"type": "string"},
            "week": {"type": "string"},
            "napl": {"type": "string"},
            "proposals": {"type": "object", "required": ["byOutcome", "byAttempt"], "additionalProperties": false, "properties": {"byOutcome": counts, "byAttempt": counts}},
            "dispositions": group("byHarness", json!({"type": "object", "additionalProperties": per_harness})),
            "captureGaps": group("byType", counts.clone()),
            "decisions": {"type": "object", "required": ["byOutcome", "durationMsHistogram"], "additionalProperties": false, "properties": {
                "byOutcome": counts,
                "durationMsHistogram": {"type": "array", "items": {"type": "object", "required": ["leMs", "count"], "additionalProperties": false, "properties": {"leMs": {"type": ["integer", "null"]}, "count": count}}},
            }},
            "mcpSessions": group("byRevision", json!({"type": "object", "required": ["2026-07-28", "2025-11-25", "other"], "additionalProperties": false, "properties": {"2026-07-28": count, "2025-11-25": count, "other": count}})),
            "sessions": count,
            "activePrincipals": {"anyOf": [{"type": "integer", "minimum": 2}, {"enum": ["lt2"]}]},
        },
    })
}

fn telemetry(body: &Value) -> Result<(), String> {
    matches(&telemetry_schema(), body)?;
    let week = body["week"].as_str().unwrap_or_default();
    let shaped = week.len() == 8
        && week.as_bytes()[4..6] == *b"-W"
        && week[..4].bytes().all(|byte| byte.is_ascii_digit())
        && week[6..].bytes().all(|byte| byte.is_ascii_digit());
    if !shaped {
        return Err(format!("{week:?} is not YYYY-Www"));
    }
    let buckets = body["decisions"]["durationMsHistogram"].as_array().unwrap();
    let edges: Vec<Value> = buckets
        .iter()
        .map(|bucket| bucket["leMs"].clone())
        .collect();
    let wanted: Vec<Value> = EDGES
        .iter()
        .map(|edge| json!(edge))
        .chain([Value::Null])
        .collect();
    (edges == wanted)
        .then_some(())
        .ok_or_else(|| format!("bucket edges are {edges:?}"))
}

#[test]
fn i17_the_telemetry_export_holds_counts_and_no_identifiers() {
    judge("I-17", |fixture| {
        holds(fixture.valid, telemetry(&fixture.body["body"]))
    });
    let (_dir, ws) = pricing("i17");
    let result = napl(&ws, &["stats", "--export", "2026-W52"]);
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result.exit_code, 0, "{receipt}");
    let written = std::fs::read(receipt["path"].as_str().unwrap()).unwrap();
    let body: Value = serde_json::from_slice(&written).unwrap();
    assert_eq!(telemetry(&body), Ok(()), "{body}");
}

#[test]
fn i18_a_pin_is_read_or_refused_as_an_unsupported_version() {
    judge("I-18", |fixture| {
        let (_dir, ws) = pricing("i18");
        let text = match (fixture.body["text"].as_str(), &fixture.body["pin"]) {
            (Some(text), _) => Some(text.to_string()),
            (None, Value::Null) => None,
            (None, pin) => Some(pin.to_string()),
        };
        if let Some(text) = text {
            write(&ws.join(".napl/requires.json"), &text);
        }
        let pin = requires::check(&ws);
        match (fixture.valid, &pin) {
            (true, Pin::Invalid(_)) => Err(format!("{pin:?}")),
            (true, _) => Ok(()),
            (false, Pin::Invalid(_)) => {
                let refused = requires::refusal(&pin).code;
                let exit = outcome_exit_code(refused);
                let written = napl(&ws, &["commit"]).exit_code;
                (refused == OutcomeCode::UnsupportedVersion && exit == 24 && written == 24)
                    .then_some(())
                    .ok_or_else(|| format!("{refused:?}, exit {exit}, commit exited {written}"))
            }
            (false, _) => Err(format!("{pin:?}")),
        }
    });
}
