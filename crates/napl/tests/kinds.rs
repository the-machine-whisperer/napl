//! Code-first modules, spec modules and deterministic drift, driven through the
//! binary over a workspace whose code is Python and Go.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{read, scratch, write, Scratch};
use serde_json::{json, Value};

const REFUNDS_PY: &str = "\"\"\"Refund rules.\"\"\"\n\nLIMIT = 50\n\n\ndef refund(order, amount):\n    if amount > order.total:\n        raise ValueError(\"too much\")\n    order.balance -= amount\n    return order\n\n\ndef receipt(order):\n    return f\"refunded {order.id}\"\n";

const LEDGER_GO: &str = "package ledger\n\nimport \"errors\"\n\nfunc Post(total int) error {\n\tif total < 0 {\n\t\treturn errors.New(\"negative\")\n\t}\n\treturn nil\n}\n\nfunc Close() bool {\n\treturn true\n}\n";

fn run(workspace: &Path, args: &[&str], stdin: &str) -> (i32, Value, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code().unwrap(), stdout, stderr)
}

fn ok(workspace: &Path, args: &[&str]) -> Value {
    let (code, out, err) = run(workspace, args, "");
    assert_eq!(code, 0, "napl {args:?} failed: {out} {err}");
    out
}

fn findings(report: &Value, kind: &str) -> Vec<Value> {
    report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["type"] == kind)
        .cloned()
        .collect()
}

fn prompt(module: &str, front: &str, body: &str) -> String {
    format!("---\nmodule: {module}\n{front}---\n{body}")
}

/// A Python and Go tree with one seeded module per language, each sentence
/// claimed and landed.
fn adopted(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    write(&ws.join("app/refunds.py"), REFUNDS_PY);
    write(&ws.join("app/__init__.py"), "");
    write(&ws.join("svc/ledger.go"), LEDGER_GO);

    let seeded = ok(&ws, &["init", "--seed", "app"]);
    assert_eq!(seeded["outcome"], "initialized");
    assert_eq!(seeded["seed"]["path"], "app/app.napl");
    assert_eq!(seeded["seed"]["coveredFiles"], 2);
    assert_eq!(ok(&ws, &["init", "--seed", "svc"])["seed"]["module"], "svc");
    assert_eq!(ok(&ws, &["check", "app/app.napl"])["kind"], "anchored");

    write(
        &ws.join("app/app.napl"),
        &prompt(
            "app",
            "kind: anchored\ncovers: [\"app/**\"]\n",
            "# Refunds\n\nA refund above the order total is refused. A refund lowers the balance.\n\nA receipt names the order.\n",
        ),
    );
    write(
        &ws.join("svc/svc.napl"),
        &prompt(
            "svc",
            "kind: anchored\ncovers:\n  - \"svc/*.go\"\n",
            "# Ledger\n\nA negative total is refused.\n",
        ),
    );
    write(
        &scratch.root.join("app-claims.json"),
        &json!([
            {"sentence": app_sentence(&ws, "above"), "path": "app/refunds.py", "lines": [7, 8]},
            {"sentence": app_sentence(&ws, "lowers"), "path": "app/refunds.py", "lines": [9, 9]},
        ])
        .to_string(),
    );
    write(
        &scratch.root.join("svc-claims.json"),
        &json!([{"sentence": {"promptLines": [9, 9]}, "path": "svc/ledger.go", "lines": [6, 8]}])
            .to_string(),
    );
    for module in ["app", "svc"] {
        let claims = scratch.root.join(format!("{module}-claims.json"));
        let staged = ok(
            &ws,
            &[
                "add",
                "--module",
                module,
                "--attribution",
                claims.to_str().unwrap(),
            ],
        );
        assert_eq!(staged["outcome"], "staged", "{staged}");
        assert_eq!(staged["target"], "anchored");
    }
    let committed = ok(&ws, &["commit"]);
    assert_eq!(committed["installed"], 2, "{committed}");
    assert_eq!(
        committed["outcomes"][0]["outcome"], "success",
        "{committed}"
    );
    (scratch, ws)
}

fn app_sentence(workspace: &Path, word: &str) -> String {
    ok(workspace, &["status", "--module", "app"])["plan"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["text"].as_str().unwrap().contains(word))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn a_first_landing_without_claims_is_legal_and_its_sentences_are_orphans() {
    let scratch = scratch("kinds-first");
    let ws = scratch.root.join("ws");
    write(&ws.join("app/refunds.py"), REFUNDS_PY);
    ok(&ws, &["init", "--seed", "app"]);
    let seed = read(&ws.join("app/app.napl"));
    assert!(seed.contains("kind: anchored"), "{seed}");
    let (code, _, err) = run(&ws, &["init", "--seed", "app"], "");
    assert_eq!(code, 2, "a second seed refuses to write over the first");
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(read(&ws.join("app/app.napl")), seed);

    assert_eq!(ok(&ws, &["status"])["pending"], json!(["app"]));
    write(
        &ws.join("app/app.napl"),
        &format!("{seed}\nA refund is capped.\n"),
    );
    let checked = ok(&ws, &["add", "--module", "app", "--check"]);
    assert_eq!(checked["outcome"], "would-stage");
    assert!(!ws.join(".napl/staging").exists(), "--check writes nothing");
    ok(&ws, &["add", "app/app.napl"]);
    ok(&ws, &["commit"]);

    let status = ok(&ws, &["status"]);
    assert_eq!(status["pending"], json!([]));
    assert_eq!(status["modules"][0]["kind"], "anchored");
    assert_eq!(
        status["driftFindings"].as_array().unwrap().len(),
        1,
        "{status}"
    );
    assert_eq!(status["driftFindings"][0]["type"], "orphan-sentence");
    assert_eq!(status["driftFindings"][0]["path"], "app/app.napl");

    let store = ok(&ws, &["fsck"]);
    assert_eq!(store["healthy"], true, "{store}");
    let head = ok(&ws, &["log"]);
    let state = head["entries"][0]["newState"].as_str().unwrap();
    let body = &ok(&ws, &["show", state])["body"];
    let line_map = body["coverage"]["app/refunds.py"]["lineMap"]
        .as_str()
        .unwrap()
        .to_string();
    let object = Command::new(env!("CARGO_BIN_EXE_napl"))
        .args(["cat-file", &line_map])
        .current_dir(&ws)
        .output()
        .unwrap();
    assert_eq!(object.stdout.len(), 33 + 4 * REFUNDS_PY.lines().count());
    ok(&ws, &["gc", "--apply"]);
    assert_eq!(
        ok(&ws, &["fsck"])["healthy"],
        true,
        "gc keeps every line map a state names"
    );
    assert_eq!(findings(&ok(&ws, &["drift"]), "byte").len(), 0);
}

#[test]
fn claims_follow_moved_lines_and_blame_answers_with_the_sentence() {
    let (_scratch, ws) = adopted("kinds-move");
    assert_eq!(findings(&ok(&ws, &["drift"]), "orphan-sentence").len(), 1);

    write(
        &ws.join("app/refunds.py"),
        &REFUNDS_PY.replace("LIMIT = 50\n", "LIMIT = 50\nWINDOW = 30\nGRACE = 2\n"),
    );
    write(
        &ws.join("svc/ledger.go"),
        &LEDGER_GO.replace("package ledger\n", "// Ledger.\npackage ledger\n"),
    );

    let blamed = ok(&ws, &["blame", "app/refunds.py"]);
    assert_eq!(blamed["tracked"], true);
    assert_eq!(blamed["claims"][0]["lines"], json!([9, 10]));
    assert_eq!(
        blamed["claims"][0]["text"],
        "A refund above the order total is refused."
    );
    let line = &blamed["lines"][10];
    assert_eq!(line["text"], "    order.balance -= amount");
    assert_eq!(line["sentences"], json!([blamed["claims"][1]["sentence"]]));
    assert_eq!(blamed["lines"][0]["sentences"], json!([]));
    assert_eq!(
        ok(&ws, &["blame", "svc/ledger.go"])["claims"][0]["lines"],
        json!([7, 9])
    );

    let drift = ok(&ws, &["drift"]);
    assert_eq!(findings(&drift, "stale-ref").len(), 0, "{drift}");
    assert_eq!(findings(&drift, "byte").len(), 2);
    assert_eq!(
        findings(&drift, "uncovered-change")[0]["lines"],
        json!([4, 5])
    );

    ok(&ws, &["add", "--module", "app"]);
    write(&ws.join("app/refunds.py"), REFUNDS_PY);
    ok(&ws, &["commit"]);
    write(
        &ws.join("app/refunds.py"),
        &REFUNDS_PY.replace("LIMIT = 50\n", "LIMIT = 50\nWINDOW = 30\nGRACE = 2\n"),
    );
    let settled = ok(&ws, &["drift", "--module", "app"]);
    assert_eq!(
        findings(&settled, "byte").len(),
        0,
        "commit installs what add saw: {settled}"
    );
    assert_eq!(
        findings(&settled, "uncovered-change")[0],
        findings(&drift, "uncovered-change")[0],
        "the landing explained nothing: {settled}"
    );
    let section = &ok(
        &ws,
        &[
            "q",
            ".modules[] | select(.kind == \"anchored\" and .name == \"app\") | .sections[0]",
        ],
    );
    assert_eq!(section["files"][0]["lines"], json!([9, 10]));
    assert_eq!(section["referenceStatus"], "fresh");
    let mut asked = Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("prompt")
        .current_dir(&ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    asked
        .stdin
        .take()
        .unwrap()
        .write_all(section["files"][0].to_string().as_bytes())
        .unwrap();
    let excerpt = String::from_utf8(asked.wait_with_output().unwrap().stdout).unwrap();
    assert!(
        excerpt.contains("    if amount > order.total:\n"),
        "{excerpt}"
    );
}

#[test]
fn an_edited_claim_goes_stale_and_unclaimed_changes_are_uncovered() {
    let (scratch, ws) = adopted("kinds-edit");
    write(
        &ws.join("app/refunds.py"),
        &REFUNDS_PY
            .replace(
                "    order.balance -= amount\n",
                "    order.credit(amount, reason=\"refund\")\n",
            )
            .replace(
                "    return f\"refunded {order.id}\"\n",
                "    return f\"refund of {order.id} by {order.owner}\"\n",
            ),
    );
    write(&ws.join("app/new.py"), "x = 1\n");

    let drift = ok(&ws, &["drift", "--module", "app"]);
    let stale = findings(&drift, "stale-ref");
    assert_eq!(stale.len(), 1, "{drift}");
    assert_eq!(stale[0]["lines"], json!([9, 9]));
    assert!(stale[0]["sentence"]
        .as_str()
        .unwrap()
        .starts_with("app#refunds/"));
    let uncovered = findings(&drift, "uncovered-change");
    assert_eq!(
        uncovered[0],
        json!({"id": uncovered[0]["id"], "level": "d1", "module": "app", "path": "app/new.py", "type": "uncovered-change"})
    );
    assert_eq!(uncovered[1]["lines"], json!([9, 9]));
    assert_eq!(uncovered[2]["lines"], json!([14, 14]));

    let diff = "diff --git a/app/refunds.py b/app/refunds.py\n--- a/app/refunds.py\n+++ b/app/refunds.py\n@@ -14 +14 @@ def receipt(order):\n-    return 1\n+    return f\"refund\"\n";
    let (code, narrowed, _) = run(&ws, &["drift", "--module", "app", "--hunks", "-"], diff);
    assert_eq!(code, 0);
    assert_eq!(
        findings(&narrowed, "uncovered-change").len(),
        1,
        "{narrowed}"
    );
    assert_eq!(
        findings(&narrowed, "uncovered-change")[0]["lines"],
        json!([14, 14])
    );
    assert_eq!(findings(&narrowed, "stale-ref").len(), 1);

    let claims = scratch.root.join("again.json");
    write(
        &claims,
        &json!([{"sentence": app_sentence(&ws, "lowers"), "path": "app/refunds.py", "lines": [9, 9]}]).to_string(),
    );
    let staged = ok(
        &ws,
        &[
            "add",
            "--module",
            "app",
            "--attribution",
            claims.to_str().unwrap(),
        ],
    );
    assert_eq!(staged["records"][0]["lostClaims"], json!([]));
    ok(&ws, &["commit"]);
    let settled = ok(&ws, &["drift", "--module", "app"]);
    assert_eq!(findings(&settled, "byte").len(), 0, "{settled}");
    assert_eq!(
        findings(&settled, "uncovered-change"),
        [uncovered[0].clone(), uncovered[2].clone()],
        "only the claimed line was explained: {settled}"
    );

    write(
        &claims,
        &json!([{"sentence": {"promptLines": [8, 8]}, "path": "svc/ledger.go", "lines": "file"}])
            .to_string(),
    );
    let (code, refused, _) = run(
        &ws,
        &[
            "add",
            "--module",
            "app",
            "--attribution",
            claims.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(code, 20);
    assert_eq!(refused["refusal"], "attribution-out-of-cover");
}

#[test]
fn a_spec_section_edit_makes_its_satisfiers_stale_until_they_land_again() {
    let (_scratch, ws) = adopted("kinds-satisfies");
    let spec = |rule: &str| {
        prompt(
            "policy",
            "kind: spec\n",
            &format!(
                "# Policy\n\nMoney is careful.\n\n## Refunds\n\n{rule}\n\n## Tone\n\nBe kind.\n"
            ),
        )
    };
    let body = read(&ws.join("app/app.napl"));
    write(
        &ws.join("docs/policy.napl"),
        &spec("Refunds need a reason."),
    );
    write(
        &ws.join("app/app.napl"),
        &body.replace(
            "kind: anchored\n",
            "kind: anchored\nsatisfies: [policy#refunds]\n",
        ),
    );
    write(
        &ws.join("crates/leaf/Cargo.toml"),
        "[package]\nname = \"leaf\"\n",
    );
    write(
        &ws.join("crates/leaf/src/greet.rs"),
        "pub fn greet() -> u32 {\n    1\n}\n",
    );
    write(
        &ws.join("crates/leaf/leaf.napl"),
        &prompt(
            "leaf",
            "deps: []\nroots: [leaf]\ntargets: [rust]\nsatisfies: [\"policy#refunds\"]\n",
            "Greet.\n",
        ),
    );
    for module in ["leaf", "app", "policy"] {
        ok(&ws, &["add", "--module", module]);
    }
    let committed = ok(&ws, &["commit"]);
    assert_eq!(
        committed["order"],
        json!(["policy", "leaf", "app"]),
        "{committed}"
    );
    assert_eq!(
        findings(&ok(&ws, &["drift"]), "satisfies-stale"),
        Vec::<Value>::new()
    );

    write(
        &ws.join("docs/policy.napl"),
        &spec("Refunds need a reason.").replace("Be kind.", "Be brief."),
    );
    assert_eq!(
        findings(&ok(&ws, &["drift"]), "satisfies-stale"),
        Vec::<Value>::new()
    );
    write(
        &ws.join("docs/policy.napl"),
        &spec("Refunds need a reason and a name."),
    );
    let stale = findings(&ok(&ws, &["drift"]), "satisfies-stale");
    let modules: Vec<&str> = stale
        .iter()
        .map(|finding| finding["module"].as_str().unwrap())
        .collect();
    assert_eq!(modules, ["app", "leaf"]);
    assert_eq!(stale[0]["sentence"], "policy#refunds");
    assert_eq!(stale[0]["path"], "docs/policy.napl");

    for module in ["policy", "app", "leaf"] {
        ok(&ws, &["add", "--module", module]);
        ok(&ws, &["commit"]);
    }
    let drift = ok(&ws, &["drift"]);
    assert_eq!(
        findings(&drift, "satisfies-stale"),
        Vec::<Value>::new(),
        "{drift}"
    );
    assert_eq!(ok(&ws, &["remove", "app"])["kind"], "module-removed");
    assert!(
        ws.join("app/refunds.py").exists(),
        "removing an anchored module leaves the code alone"
    );
    assert_eq!(ok(&ws, &["blame", "app/refunds.py"])["tracked"], false);
}

#[test]
fn land_writes_the_prompt_and_moves_the_store_keeping_the_claims_that_still_hold() {
    let (_scratch, ws) = adopted("kinds-land");
    let id = app_sentence(&ws, "receipt names");
    let before = read(&ws.join("app/app.napl"));
    let amended = before
        .replace(
            "A receipt names the order.",
            "A receipt names the order it refunds.",
        )
        .replace("# Refunds\n", "# Refunds\n\nMoney moves once.\n");
    let landing = napl::kinds::land(
        &ws,
        "app",
        &amended,
        &[json!({"direction": "prompt_to_code", "sentence": id, "path": "app/refunds.py", "lines": [13, 14]})],
    )
    .unwrap();
    assert_eq!(read(&ws.join("app/app.napl")), amended);
    assert_eq!(ok(&ws, &["status"])["head"], json!(landing.head));
    let claims = ok(&ws, &["blame", "app/refunds.py"])["claims"].clone();
    let texts: Vec<&str> = claims
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| claim["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "A refund above the order total is refused.",
            "A refund lowers the balance.",
            "A receipt names the order it refunds."
        ]
    );
    let orphans = findings(&ok(&ws, &["drift", "--module", "app"]), "orphan-sentence");
    assert_eq!(orphans.len(), 1, "only the new sentence has no code yet");
}

#[test]
fn covers_warnings_and_frontmatter_refusals_name_the_repair() {
    let (_scratch, ws) = adopted("kinds-lint");
    write(
        &ws.join("other.napl"),
        &prompt(
            "other",
            "kind: anchored\ncovers: [\"app/*.py\", \"gone/**\"]\n",
            "One thing.\n",
        ),
    );
    let lint = ok(&ws, &["lint", "rust"]);
    let kinds: Vec<&str> = lint["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["covers-match-nothing", "overlapping-covers"],
        "{lint}"
    );
    assert_eq!(lint["findings"][0]["severity"], "warning");
    assert_eq!(
        lint["findings"][1]["paths"],
        json!(["app/__init__.py", "app/refunds.py"])
    );

    for (front, said) in [
        ("kind: anchored\n", "covers"),
        (
            "kind: anchored\ncovers: [\"/abs/**\"]\n",
            "workspace-relative",
        ),
        ("kind: spec\ntargets: [rust]\n", "targets"),
        ("kind: sketch\n", "generated, anchored and spec"),
        ("targets: [rust]\ncovers: [\"a/**\"]\n", "anchored"),
        ("kind: spec\nsatisfies: [policy]\n", "module#anchor"),
    ] {
        write(&ws.join("bad.napl"), &prompt("bad", front, "One.\n"));
        let (code, out, _) = run(&ws, &["check", "bad.napl"], "");
        assert_eq!(code, 1, "{front}");
        assert!(
            out["findings"][0]["detail"]
                .as_str()
                .unwrap()
                .contains(said),
            "{out}"
        );
        assert!(
            out["findings"][0]["line"].as_u64().unwrap() > 1 || front == "kind: anchored\n",
            "{out}"
        );
    }
}

#[test]
fn covers_honour_ignore_files_and_skip_nested_workspaces() {
    let scratch = scratch("kinds-ignore");
    let ws = scratch.root.join("ws");
    write(&ws.join(".gitignore"), "*.log\ndist/\n");
    write(&ws.join("app/.gitignore"), "/local.py\n!keep.log\n");
    write(&ws.join("app/refunds.py"), REFUNDS_PY);
    write(&ws.join("app/keep.log"), "kept\n");
    write(&ws.join("app/noise.log"), "noise\n");
    write(&ws.join("app/local.py"), "local = 1\n");
    write(&ws.join("app/dist/out.py"), "out = 1\n");
    write(&ws.join("app/inner/.napl/keep"), "");
    write(&ws.join("app/inner/deep/nested.py"), "nested = 1\n");

    let seeded = ok(&ws, &["init", "--seed", "app"]);
    assert_eq!(seeded["seed"]["coveredFiles"], 2, "{seeded}");

    write(
        &ws.join("skipped.napl"),
        &prompt(
            "skipped",
            "kind: anchored\ncovers: [\"app/dist/**\", \"app/inner/deep/**\"]\n",
            "One thing.\n",
        ),
    );
    let lint = ok(&ws, &["lint", "rust"]);
    assert_eq!(findings_of_kind(&lint, "covers-match-nothing"), 2, "{lint}");
}

fn findings_of_kind(report: &Value, kind: &str) -> usize {
    report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["kind"] == kind)
        .count()
}

#[test]
fn appending_a_section_leaves_the_reference_of_the_sentence_before_it() {
    let scratch = scratch("trailing");
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    ok(&ws, &["init"]);
    let body = "# Tone\n\nEvery message is polite. No message shouts.\n";
    let references = |body: &str| -> Vec<Value> {
        write(
            &ws.join("rules.napl"),
            &prompt("rules", "kind: spec\n", body),
        );
        let plan = ok(&ws, &["status", "--module", "rules"]);
        let sentences = plan["plan"]["sentences"].as_array().unwrap();
        sentences
            .iter()
            .map(|one| json!([one["id"], one["sentence"]]))
            .collect()
    };
    let before = references(body);
    let after = references(&format!("{body}\n# Length\n\nMessages are short.\n"));
    assert_eq!(before.len(), 2);
    assert_eq!(before[..], after[..2]);
}
