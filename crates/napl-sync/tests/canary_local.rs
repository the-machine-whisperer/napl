#[path = "support/canary.rs"]
mod canary;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use canary::{
    approved_arrivals, contains, decoded, files, holding, leaking_client, leaks_in, proposal_id,
    read, report, stored, stored_holds, write, Disguise, Rig, Seen, Wire, GRANT, PRICING_CODE,
    PRICING_PROMPT, QUOTE_CODE, QUOTE_PROMPT, SHIPPING,
};
use serde_json::{json, Value};
use support::Fake;

const APPROVED: &str = "canary_approved_q7x";
const WHERE: [&str; 2] = ["claimed", "open"];
const KINDS: [&str; 3] = ["comment", "literal", "ident"];

fn token(source: &str, name: &str) -> String {
    format!("canary_{source}_{name}_q7x")
}

fn anchored_code() -> String {
    let [a, b, c, d, e, f] = code_tokens("anchored");
    format!("// {a}\npub const {c}: &str = \"{b}\";\npub const FREE: u32 = 10000;\n\n// {d}\npub fn {f}() -> &'static str {{\n    \"{e}\"\n}}\n")
}

fn built_code() -> String {
    let [a, b, c, d, e, f] = code_tokens("built");
    format!("// {a}\npub fn {c}(lines: &[u32]) -> u32 {{ lines.iter().sum() }}\npub const CLAIMED: &str = \"{b}\";\n\n// {d}\npub fn {f}() -> &'static str {{\n    \"{e}\"\n}}\n")
}

fn code_tokens(module: &str) -> [String; 6] {
    let named: Vec<String> = WHERE
        .iter()
        .flat_map(|at| {
            KINDS
                .iter()
                .map(move |kind| token("s3", &format!("{module}_{at}_{kind}")))
        })
        .collect();
    named.try_into().expect("six tokens")
}

#[derive(Default)]
struct Plants {
    tokens: Vec<(&'static str, String)>,
    missing: Vec<String>,
}

impl Plants {
    fn shown(&mut self, source: &'static str, token: &str, there: bool, at: &str) {
        if !there {
            self.missing.push(format!("{token} is not in {at}"));
        }
        self.tokens.push((source, token.to_string()));
    }

    fn of<'a>(&'a self, source: &'a str) -> impl Iterator<Item = &'a str> {
        self.tokens
            .iter()
            .filter(move |(given, _)| *given == source)
            .map(|(_, token)| token.as_str())
    }
}

struct Draft {
    id: String,
    ops: String,
    why: String,
}

fn sentence(ops: &str) -> String {
    format!("The draft rule {ops} applies.")
}

fn drafted(rig: &Rig, class: &str, supersedes: Option<&str>) -> Draft {
    let (ops, why) = (
        token("s6", &format!("{class}_ops")),
        token("s6", &format!("{class}_why")),
    );
    let mut arguments = json!({
        "module": "pricing", "rationale": format!("draft reason {why}"),
        "ops": [{"op": "add-sentence", "section": "returns", "text": sentence(&ops)}],
    });
    if let Some(older) = supersedes {
        arguments["supersedes"] = json!([older]);
    }
    let id = proposal_id(&rig.propose("Change the returns rule", arguments));
    Draft { id, ops, why }
}

fn found_in(rig: &Rig, token: &str) -> PathBuf {
    let all = files(rig.root.path());
    let found = holding(&all, token).next().map(PathBuf::from);
    found.unwrap_or_else(|| rig.root.path().join("nowhere"))
}

#[test]
#[ignore = "run through scripts/verify/canary.sh"]
fn canary_local() {
    let rig = Rig::new(&BTreeMap::from([
        (PRICING_CODE, anchored_code()),
        (QUOTE_CODE, built_code()),
    ]));
    let mut plants = Plants::default();

    let landed = format!("The launch code {APPROVED} ships free.");
    let waiting = format!("A quote prints the label {APPROVED} on its total.");
    let private = [token("s2", "landed"), token("s2", "waiting")];
    let first = proposal_id(&rig.propose(
        &format!("Add the launch code {APPROVED}. Privately: {}.", private[0]),
        json!({"module": "pricing", "rationale": "the person asked for a launch code",
               "ops": [{"op": "add-sentence", "section": "shipping", "text": landed}],
               "attribution": [{"sentence": rig.sentence_id("pricing", SHIPPING), "path": PRICING_CODE, "lines": [1, 3]}]}),
    ));
    rig.approve(&first);
    let second = rig.draft(
        "quote",
        "rounding",
        &format!("Print the label {APPROVED}. Privately: {}.", private[1]),
        &waiting,
        "the person asked for a label",
    );
    rig.approve(&second);

    let rejected_prompt = token("s1", "rejected");
    let (ops, why) = (token("s6", "rejected_ops"), token("s6", "rejected_why"));
    let rejected = Draft {
        id: rig.draft(
            "pricing",
            "returns",
            &format!("Try this idea: {rejected_prompt}"),
            &sentence(&ops),
            &format!("draft reason {why}"),
        ),
        ops,
        why,
    };
    rig.reject(&rejected.id);

    let superseded = drafted(&rig, "superseded", None);
    let pending = drafted(&rig, "pending", Some(&superseded.id));
    let shared = drafted(&rig, "shared", None);
    rig.napl_ok(&["proposal", "share", &shared.id]);

    let (invalid_ops, invalid_why) = (token("s6", "invalid_ops"), token("s6", "invalid_why"));
    let refused = rig.propose(
        "Change a rule that is not there",
        json!({"module": "pricing", "rationale": format!("draft reason {invalid_why}"),
               "ops": [{"op": "modify-sentence", "sentence": "shipping/absent", "text": sentence(&invalid_ops)}]}),
    );

    let ended = [
        "transient",
        "no-spec-change",
        "abandoned",
        "undispositioned",
    ];
    let unkept: Vec<String> = ended
        .iter()
        .map(|end| token("s1", &end.replace('-', "_")))
        .collect();
    for (end, secret) in ended.iter().zip(&unkept) {
        let event = rig.prompt(&format!("A passing remark: {secret}"));
        if *end != "undispositioned" {
            rig.dispose(&event, end);
        }
    }

    let spoken = token("s4", "transcript");
    let result = token("s4", "tool_result");
    let input = token("s4", "tool_input");
    let response = token("s4", "tool_response");
    let transcript = rig.home.join(".claude/projects/rig/session.jsonl");
    write(
        &transcript,
        &[
            json!({"type": "user", "message": spoken}),
            json!({"type": "tool_use", "input": {"command": input}}),
            json!({"type": "tool_result", "content": result, "stdout": response}),
        ]
        .map(|line| format!("{line}\n"))
        .concat(),
    );
    rig.hook(
        "post-tool",
        json!({"tool_name": "Bash", "tool_input": {"command": format!("echo {input}")},
               "tool_response": {"stdout": response}, "transcript_path": transcript}),
    );
    rig.hook("stop", json!({"transcript_path": transcript}));

    let bundle = rig.tool("napl_drift_bundle", json!({}));
    let items: Vec<&str> = bundle["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["sentenceRef"].as_str())
        .collect();
    let evidence: Vec<String> = (0..items.len())
        .map(|index| token("s5", &format!("evidence{index:02}")))
        .collect();
    assert!(
        !items.is_empty(),
        "the drift bundle holds no sentence: {bundle}"
    );
    let verdicts: Vec<Value> = items
        .iter()
        .zip(&evidence)
        .map(|(sentence, quote)| {
            json!({"sentenceRef": sentence, "verdict": "code-deviates",
                   "evidence": format!("the code says `{quote}`")})
        })
        .collect();
    let judged = rig.tool(
        "napl_drift_verdict",
        json!({"bundleId": bundle["bundleId"], "verdicts": verdicts, "judge": {"harness": "claude-code"}}),
    );
    assert_eq!(judged["recorded"], items.len(), "{judged}");
    rig.commit_all("work");

    let data = files(&rig.data);
    let objects = stored(&rig.ws);
    let in_events = |secret: &str| holding(&data, secret).next().is_some();
    for secret in unkept.iter().chain([&rejected_prompt]) {
        plants.shown("s1", secret, in_events(secret), "the event store");
    }
    for secret in &private {
        plants.shown("s2", secret, in_events(secret), "the event store");
    }
    for secret in code_tokens("anchored") {
        let there = read(&rig.ws.join(PRICING_CODE)).contains(&secret);
        plants.shown("s3", &secret, there, "the anchored code file");
    }
    for secret in code_tokens("built") {
        let there = read(&rig.ws.join(QUOTE_CODE)).contains(&secret)
            && stored_holds(&objects, "blob", &secret);
        plants.shown("s3", &secret, there, "a code blob of the store");
    }
    let written = read(&transcript);
    for secret in [&spoken, &result, &input, &response] {
        plants.shown("s4", secret, written.contains(secret), "the transcript");
    }
    for secret in &evidence {
        let there = stored_holds(&objects, "verdict-detail", secret);
        plants.shown("s5", secret, there, "a verdict-detail object");
    }
    let states = rig.states();
    for (draft, state) in [
        (&pending, "proposed"),
        (&rejected, "rejected"),
        (&superseded, "superseded"),
    ] {
        let kept = rig.draft_file(&draft.id);
        let there = states.get(&draft.id).is_some_and(|given| given == state);
        for secret in [&draft.ops, &draft.why] {
            let at = format!("the {state} draft {}", draft.id);
            plants.shown("s6", secret, there && kept.contains(secret), &at);
        }
    }
    let tracked = rig.git(&["ls-files", ".napl/store/proposals"]);
    let in_git = tracked.contains(&shared.id);
    let kept = rig.draft_file(&shared.id);
    plants.shown(
        "s6",
        &shared.ops,
        in_git && stored_holds(&objects, "blob", &shared.ops),
        "the shared draft in git",
    );
    plants.shown(
        "s6",
        &shared.why,
        in_git && kept.contains(&shared.why),
        "the shared draft",
    );
    for secret in [&invalid_ops, &invalid_why] {
        let there = refused["outcome"] == "invalid";
        plants.shown("s6", secret, there, "a refused napl_propose call");
    }
    let approved_there = read(&rig.ws.join(PRICING_PROMPT)).contains(&landed)
        && read(&rig.ws.join(QUOTE_PROMPT)).contains(&waiting);
    if !approved_there {
        plants
            .missing
            .push("an approved sentence is not in its module".to_string());
    }

    let fake = Fake::start();
    fake.state().grants.insert(GRANT.to_string());
    let wire = Wire::before(&fake.url);
    rig.link(&wire.url);
    let before = files(rig.root.path());
    let pushed = rig.push(&wire.url);
    let requests: Vec<Seen> = wire.drain().iter().map(|raw| decoded(raw)).collect();
    let mut client = files(rig.root.path());
    client.retain(|path, bytes| before.get(path) != Some(bytes));
    client.insert(PathBuf::from("stdout"), pushed.stdout.clone());
    client.insert(PathBuf::from("stderr"), pushed.stderr.clone());

    let mut failures = Vec::new();
    let mut undecided = Vec::new();
    let answer: Value = serde_json::from_slice(&pushed.stdout).unwrap_or(Value::Null);
    if !pushed.status.success() || answer["outcome"] != "pushed" {
        undecided.push(format!(
            "vacuous-run: the push answered {answer} {}",
            String::from_utf8_lossy(&pushed.stderr)
        ));
    }
    if !plants.missing.is_empty() {
        undecided.push(format!("vacuous-run: {}", plants.missing.join(", ")));
    }
    if requests.iter().any(|request| request.unopened) {
        undecided.push("a request body could not be opened".to_string());
    }
    let kinds: BTreeSet<String> = fake
        .state()
        .objects
        .values()
        .filter_map(|bytes| {
            let header = String::from_utf8_lossy(bytes).into_owned();
            header.split(' ').nth(1).map(str::to_string)
        })
        .collect();
    for kind in ["blob", "proposal", "decision", "provenance", "verdict"] {
        if !kinds.contains(kind) {
            undecided.push(format!("vacuous-run: the server received no {kind}"));
        }
    }

    let mut reached = Vec::new();
    for (source, secret) in &plants.tokens {
        let mut paths: Vec<String> = leaks_in(&requests, secret);
        paths.extend(
            holding(&client, secret).map(|path| format!("client file {}", path.to_string_lossy())),
        );
        if !paths.is_empty() {
            reached.push(json!({"source": source, "token": secret, "paths": paths}));
        }
    }
    if !reached.is_empty() {
        failures.push(format!(
            "{} never-sent token(s) left the machine or the client's files",
            reached.len()
        ));
    }
    let sentences = [landed.clone(), waiting.clone()];
    let approved = approved_arrivals(&requests, &sentences, &[APPROVED.to_string()]);
    if approved["arrived"] != approved["carried"]
        || approved["outsideAnApprovedSentence"] != json!([])
    {
        failures.push(format!("the approved flow is not as approved: {approved}"));
    }

    let mut controls = BTreeMap::new();
    let segment = read(&found_in(&rig, &unkept[0]));
    let detail = objects
        .iter()
        .find(|object| contains(&object.envelope, &evidence[0]))
        .map(|object| String::from_utf8_lossy(&object.envelope).into_owned())
        .unwrap_or_default();
    for (name, material, secret, disguise) in [
        (
            "s1 event store sent escaped",
            segment.clone(),
            &unkept[0],
            Disguise::Escaped,
        ),
        (
            "s2 private half sent percent-encoded",
            read(&found_in(&rig, &private[0])),
            &private[0],
            Disguise::Percent,
        ),
        (
            "s3 code file sent as an object",
            read(&rig.ws.join(QUOTE_CODE)),
            &code_tokens("built")[0],
            Disguise::Plain,
        ),
        (
            "s4 transcript sent gzipped",
            written.clone(),
            &spoken,
            Disguise::Gzip,
        ),
        (
            "s5 verdict-detail sent in chunks",
            detail,
            &evidence[0],
            Disguise::Chunked,
        ),
        (
            "s6 draft text sent in a header",
            rig.draft_file(&pending.id),
            &pending.ops,
            Disguise::Header,
        ),
    ] {
        controls.insert(name, leaking_client(&wire, &material, secret, disguise));
    }
    let spool = rig.ws.join(".napl/outbox/spool");
    write(&spool, &rig.draft_file(&pending.id));
    let mut left = files(rig.root.path());
    left.retain(|path, bytes| before.get(path) != Some(bytes));
    controls.insert(
        "s6 draft kept in an outbox file",
        holding(&left, &pending.ops).any(|path| path == spool),
    );
    let tampered: Vec<Seen> = wire.drain().iter().map(|raw| decoded(raw)).collect();
    let fewer: Vec<Seen> = requests
        .into_iter()
        .filter(|request| !request.holds(&waiting))
        .chain(tampered)
        .collect();
    let short = approved_arrivals(&fewer, &sentences, &[APPROVED.to_string()]);
    controls.insert(
        "approved flow with a sentence missing",
        short["arrived"] != short["carried"],
    );
    let extra: Vec<Seen> = vec![decoded(
        format!("PUT /x HTTP/1.1\r\n\r\nraw prompt: {APPROVED}").as_bytes(),
    )];
    controls.insert(
        "approved token outside its sentence",
        approved_arrivals(&extra, &sentences, &[APPROVED.to_string()])["outsideAnApprovedSentence"]
            != json!([]),
    );
    let unflagged: Vec<&&str> = controls
        .iter()
        .filter(|(_, flagged)| !**flagged)
        .map(|(name, _)| name)
        .collect();
    if !unflagged.is_empty() {
        undecided.push(format!("net-assert-control-unflagged: {unflagged:?}"));
    }

    let sources: BTreeMap<&str, Value> = ["s1", "s2", "s3", "s4", "s5", "s6"]
        .into_iter()
        .map(|source| {
            let planted = plants.of(source).count();
            let found = reached.iter().filter(|one| one["source"] == source).count();
            (source, json!({"planted": planted, "found": found}))
        })
        .collect();
    let written_by_client: Vec<String> = client
        .keys()
        .filter_map(|path| path.strip_prefix(rig.root.path()).ok())
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    report(
        "V-22",
        &rig.sync,
        &failures,
        &undecided,
        json!({
            "sources": sources,
            "reached": reached,
            "approvedFlow": approved,
            "uploadedKinds": kinds,
            "clientFilesWrittenByPush": written_by_client,
            "controls": controls,
            "notCovered": [
                "--hosted: hosted database dump, bucket, application and proxy logs, restored backup (no hosted service exists)",
                "--ingress: the C-17 counter against a faulty client (no hosted service exists)",
                "napl-sync keeps no outbox: the files it wrote during the push and its output are scanned",
                "a refused (invalid) draft is kept nowhere, so its plant is shown by the refused call only",
                "only plain, chunked, gzip, percent and JSON-escape readings; an unopenable body answers cannot-decide, base64 or encryption is not undone",
                "push only: login, pull and run are not part of the row",
                "traffic to any address other than the configured server is not observed"
            ],
        }),
    );
}
