mod common;

use std::io::{BufRead as _, BufReader, Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::{
    capture_prompt, data_home, local_area, napl_json, plain, read, scratch, write, Scratch,
};
use napl::proposals;
use napl::review::{conduct, pending_items, Item};
use serde_json::{json, Value};

const MODULE_PATH: &str = "requirements/pricing.napl";
const CODE: &str = "def shipping(cents):\n    if cents >= 10000:\n        return 0\n    return 490\n\n\ndef vat(cents):\n    return cents * 2000 // 10000\n";
const ANCHORED: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Pricing\n\n## Shipping\n\nShipping is free from 10000 cents. Otherwise shipping is 490 cents. An empty order ships free.\n\n## Tax\n\nVAT is 2000 basis points.\n";
const GENERATED: &str = "---\nmodule: pricing\ndeps: []\ntargets: [typescript]\n---\n# Pricing\n\n## Shipping\n\nShipping is free from 10000 cents. Otherwise shipping is 490 cents.\n";

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next: u64,
}

impl Server {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_napl"))
            .args(["mcp", "--workspace", root.to_str().unwrap()])
            .current_dir(root)
            .env("XDG_DATA_HOME", data_home())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        Server {
            child,
            input,
            output,
            next: 0,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let line = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{line}").unwrap();
        input.flush().unwrap();
        let mut reply = String::new();
        self.output.read_line(&mut reply).unwrap();
        serde_json::from_str::<Value>(&reply).unwrap()["result"].clone()
    }

    fn tool(&mut self, name: &str, arguments: Value) -> (Value, bool) {
        let result = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        (
            result["structuredContent"].clone(),
            result["isError"].as_bool().unwrap(),
        )
    }

    fn propose(&mut self, arguments: Value) -> Value {
        let (answer, failed) = self.tool("napl_propose", arguments);
        assert!(!failed, "{answer}");
        assert_eq!(answer["outcome"], "proposed", "{answer}");
        answer
    }

    fn refusal(&mut self, arguments: Value) -> Value {
        let (answer, failed) = self.tool("napl_propose", arguments);
        assert!(failed, "{answer}");
        answer["refusal"].clone()
    }

    fn sentence(&mut self, text: &str) -> String {
        let (state, failed) = self.tool("napl_state", json!({"depth": "full"}));
        assert!(!failed, "{state}");
        state["modules"][0]["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|section| section["sentences"].as_array().unwrap())
            .find(|sentence| plain(&sentence["text"]) == text)
            .unwrap_or_else(|| panic!("no sentence {text:?} in {state}"))["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn close(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
    }
}

fn anchored(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    write(&root.join("app/pricing.py"), CODE);
    write(&root.join(MODULE_PATH), ANCHORED);
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    let status = napl_json(&root, &["status", "--module", "pricing"]);
    let claim = |word: &str, lines: [u32; 2]| {
        let id = status["plan"]["sentences"]
            .as_array()
            .unwrap()
            .iter()
            .find(|sentence| plain(&sentence["text"]).contains(word))
            .unwrap()["id"]
            .clone();
        json!({"sentence": id, "path": "app/pricing.py", "lines": lines})
    };
    let claims = dir.root.join("claims.json");
    write(
        &claims,
        &json!([
            claim("free from", [2, 3]),
            claim("Otherwise", [4, 4]),
            claim("VAT", [8, 8])
        ])
        .to_string(),
    );
    napl_json(
        &root,
        &[
            "add",
            "--module",
            "pricing",
            "--attribution",
            claims.to_str().unwrap(),
        ],
    );
    napl_json(&root, &["commit"]);
    (dir, root)
}

fn draft(root: &Path, id: &str) -> Value {
    let path = local_area(root)
        .join("proposals")
        .join(format!("{id}.json"));
    serde_json::from_str(&read(&path)).unwrap()
}

fn amend(event: &str, ops: Value) -> Value {
    json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "ops": ops})
}

fn from_tree(event: &str) -> Value {
    json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "fromWorkingTree": true})
}

fn modify(sentence: &str, text: &str) -> Value {
    json!({"op": "modify-sentence", "sentence": sentence, "text": text})
}

fn add(text: &str) -> Value {
    json!({"op": "add-sentence", "section": "shipping", "text": text})
}

fn id_of(answer: &Value) -> String {
    answer["proposalId"].as_str().unwrap().to_string()
}

fn sorted(value: &Value) -> Vec<String> {
    let mut ids: Vec<String> = value
        .as_array()
        .into_iter()
        .flatten()
        .map(|id| id.as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn both(first: &str, second: &str) -> Vec<String> {
    sorted(&json!([first, second]))
}

fn answering(root: &Path, id: &str, answers: &str) -> String {
    let items = pending_items(root, "me").unwrap();
    let page: Vec<&String> = items
        .iter()
        .filter_map(|item| match item {
            Item::Proposal(found) => Some(found),
            _ => None,
        })
        .filter(|found| proposals::find(root, found).unwrap().state == "proposed")
        .collect();
    let number = page.iter().position(|found| *found == id);
    let first = match number.filter(|_| page.len() > 1) {
        Some(at) => format!("{}\n{answers}\n", at + 1),
        None => String::new(),
    };
    let alone = items.iter().filter_map(|item| match item {
        Item::Proposal(found) if page.len() > 1 && page.contains(&found) => None,
        Item::Proposal(found) if found == id => Some(answers),
        _ => Some("s\n"),
    });
    first + &alone.collect::<String>()
}

fn review(root: &Path, id: &str, answers: &str) {
    let input = answering(root, id, answers);
    conduct(root, "me", &mut Cursor::new(input), &mut Vec::new()).unwrap();
}

#[test]
fn a_hand_edited_spec_is_drafted_from_the_working_tree() {
    let (_dir, root) = anchored("tree-draft");
    let event = capture_prompt(&root, "free shipping starts at 7500 now");
    let mut server = Server::start(&root);

    let tools = server.request("tools/list", json!({}));
    let ops = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "napl_propose")
        .unwrap()["inputSchema"]["properties"]["ops"]["items"]["anyOf"]
        .clone();
    let modify_fields = ops
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["properties"]["op"]["enum"] == json!(["modify-sentence"]))
        .unwrap();
    assert_eq!(modify_fields["required"], json!(["op", "sentence", "text"]));
    assert!(modify_fields["properties"].get("id").is_none());
    assert_eq!(ops.as_array().unwrap().len(), 6);

    let unchanged = server.refusal(from_tree(&event));
    assert_eq!(unchanged["code"], "op-not-applicable");
    assert!(
        unchanged["hint"]
            .as_str()
            .unwrap()
            .contains("nothing to draft"),
        "{unchanged}"
    );

    let committed_free = server.sentence("Shipping is free from 10000 cents.");
    let committed_flat = server.sentence("Otherwise shipping is 490 cents.");
    let committed_empty = server.sentence("An empty order ships free.");
    let edited = format!(
        "{}\n## Refunds\n\nRefunds are paid within 14 days.\n",
        ANCHORED.replace("10000", "7500").replace(
            "An empty order ships free.",
            "Express shipping is 990 cents."
        )
    );
    write(&root.join(MODULE_PATH), &edited);

    let new_text = "Shipping is free from 7500 cents.";
    let edited_free = server.sentence(new_text);
    for (sentence, code) in [
        (&committed_free, "sentence-not-found"),
        (&edited_free, "op-not-applicable"),
    ] {
        let refused = server.refusal(amend(&event, json!([modify(sentence, new_text)])));
        assert_eq!(refused["code"], code, "{refused}");
        assert!(
            refused["hint"]
                .as_str()
                .unwrap()
                .contains("fromWorkingTree: true"),
            "{refused}"
        );
    }

    let mut both_ways = from_tree(&event);
    both_ways["ops"] = json!([add("One more.")]);
    assert_eq!(server.refusal(both_ways)["code"], "usage");

    let mut call = from_tree(&event);
    call["rationale"] = json!("free shipping starts earlier");
    call["attribution"] = json!([
        {"sentence": edited_free, "path": "app/pricing.py", "lines": [2, 3]},
        {"sentence": server.sentence("Express shipping is 990 cents."), "path": "app/pricing.py", "lines": [1, 1]},
    ]);
    let answer = server.propose(call);
    assert_eq!(answer["policy"]["needsApproval"], true);
    let id = id_of(&answer);
    let stored = draft(&root, &id);
    assert_eq!(
        stored["ops"],
        json!([
            modify(&committed_free, new_text),
            {"op": "remove-sentence", "sentence": committed_empty},
            {"op": "add-sentence", "section": "shipping", "after": committed_flat, "text": "Express shipping is 990 cents."},
            {"op": "add-section", "after": "tax", "title": "Refunds", "level": 2, "sentences": ["Refunds are paid within 14 days."]},
        ])
    );
    assert_eq!(stored["result"]["text"], json!(edited));
    assert_eq!(stored["baseText"], json!(ANCHORED));
    assert_eq!(stored["rationale"], "free shipping starts earlier");
    assert_eq!(stored["attribution"][0]["sentence"], json!(committed_free));
    assert!(stored["attribution"][1]["sentence"]["promptLines"].is_array());
    assert_eq!(read(&root.join(MODULE_PATH)), edited);

    review(&root, &id, "y\n");
    assert_eq!(proposals::find(&root, &id).unwrap().state, "landed");
    assert_eq!(
        server.refusal(from_tree(&event))["code"],
        "op-not-applicable"
    );

    write(&root.join(MODULE_PATH), &edited.replace("7500", "7000"));
    let again = id_of(&server.propose(from_tree(&event)));
    review(&root, &again, "e\nShipping is free from 6000 cents.\ny\n");
    assert_eq!(proposals::find(&root, &again).unwrap().state, "landed");
    assert_eq!(
        read(&root.join(MODULE_PATH)),
        edited.replace("7500", "6000")
    );
    server.close();
}

#[test]
fn a_newer_draft_supersedes_the_undecided_one_it_covers() {
    let dir = scratch("tree-supersede");
    let root = dir.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    write(&root.join("quote/pricing.napl"), GENERATED);
    let event = |words: &str| capture_prompt(&root, words);
    let mut server = Server::start(&root);
    let free = server.sentence("Shipping is free from 10000 cents.");
    let flat = server.sentence("Otherwise shipping is 490 cents.");
    let free_from = |cents: u32| modify(&free, &format!("Shipping is free from {cents} cents."));
    let open = |server: &mut Server| {
        let (state, _) = server.tool("napl_state", json!({}));
        sorted(&json!(state["openProposals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|one| one["id"].clone())
            .collect::<Vec<Value>>()))
    };

    let first = server.propose(amend(&event("75"), json!([free_from(7500)])));
    assert!(first.get("superseded").is_none());
    let first = id_of(&first);
    let second = server.propose(amend(&event("sorry, 80"), json!([free_from(8000)])));
    assert_eq!(second["superseded"], json!([first]));
    assert!(second.get("overlapping").is_none(), "{second}");
    let second = id_of(&second);
    assert_eq!(open(&mut server), vec![second.clone()]);
    let listed = napl_json(&root, &["proposal", "list"]);
    let settled = listed["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|one| one["id"] == json!(first))
        .unwrap();
    assert_eq!(
        (&settled["state"], &settled["reason"]),
        (&json!("superseded"), &json!(second))
    );

    let wider = server.propose(amend(
        &event("85 and 590"),
        json!([
            free_from(8500),
            modify(&flat, "Otherwise shipping is 590 cents.")
        ]),
    ));
    assert_eq!(wider["superseded"], json!([second]));
    let wider = id_of(&wider);
    let partial = server.propose(amend(&event("90"), json!([free_from(9000)])));
    assert!(partial.get("superseded").is_none(), "{partial}");
    assert_eq!(partial["overlapping"], json!([wider]));
    let partial = id_of(&partial);
    assert_eq!(open(&mut server), both(&wider, &partial));

    let old = id_of(&server.propose(amend(
        &event("express"),
        json!([add("Express is 990 cents.")]),
    )));
    let new = server.propose(amend(
        &event("sorry"),
        json!([add("Express is 1090 cents.")]),
    ));
    assert!(new.get("superseded").is_none(), "{new}");
    let new = id_of(&new);
    let mut named = amend(&event("no, 1190"), json!([add("Express is 1190 cents.")]));
    named["supersedes"] = json!([old, new]);
    let replaced = server.propose(named);
    assert_eq!(sorted(&replaced["superseded"]), both(&old, &new));

    write(
        &root.join(".napl/policy.json"),
        r#"{"v":1,"review":{"minApprovals":2}}"#,
    );
    review(&root, &partial, "y\n");
    let decided = proposals::find(&root, &partial).unwrap();
    assert_eq!((decided.state, decided.decisions.len()), ("proposed", 1));
    let beside = server.propose(amend(&event("95"), json!([free_from(9500)])));
    assert!(beside.get("superseded").is_none(), "{beside}");
    assert!(sorted(&beside["overlapping"]).contains(&partial));
    let mut forced = amend(&event("96"), json!([free_from(9600)]));
    forced["supersedes"] = json!([partial]);
    assert_eq!(server.refusal(forced)["code"], "op-not-applicable");

    std::fs::remove_file(root.join(".napl/policy.json")).unwrap();
    assert_eq!(
        proposals::find(&root, &partial).unwrap().state,
        "approved-unrealized"
    );
    let after = server.propose(amend(&event("97"), json!([free_from(9700)])));
    assert!(!sorted(&after["superseded"]).contains(&partial), "{after}");
    assert!(sorted(&after["overlapping"]).contains(&partial), "{after}");
    assert!(open(&mut server).contains(&partial));
    let mut unknown = amend(&event("98"), json!([free_from(9800)]));
    unknown["supersedes"] = json!(["p-none"]);
    assert_eq!(server.refusal(unknown)["code"], "reference-unresolvable");
    server.close();
}
