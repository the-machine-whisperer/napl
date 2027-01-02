#[path = "support/canary.rs"]
mod canary;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use canary::{
    approved_arrivals, contains, decoded, files, holding, judge_controls, leaking_client,
    proposal_id, read, report, search_controls, stored, stored_holds, write, Disguise, Pushes, Rig,
    Seen, PRICING_CODE, PRICING_PROMPT, QUOTE_CODE, QUOTE_PROMPT, SHIPPING,
};
use serde_json::{json, Value};

const APPROVED: &str = "canary_approved_q7x";
const ROUNDING: &str = "A quote rounds to whole cents.";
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
        match there {
            true => self.tokens.push((source, token.to_string())),
            false => self.missing.push(format!("{token} is not in {at}")),
        }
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

struct Found {
    failures: Vec<String>,
    undecided: Vec<String>,
    metrics: Value,
    sync: PathBuf,
}

#[test]
#[ignore = "run through scripts/verify/canary.sh"]
fn canary_local() {
    let mut failures = Vec::new();
    let mut undecided = Vec::new();
    let mut metrics = serde_json::Map::new();
    let mut sync = PathBuf::new();
    for (form, batch) in [("put", false), ("batch", true)] {
        let found = run_in_form(batch);
        failures.extend(found.failures.iter().map(|one| format!("{form}: {one}")));
        undecided.extend(found.undecided.iter().map(|one| format!("{form}: {one}")));
        metrics.insert(form.to_string(), found.metrics);
        sync = found.sync;
    }
    report("V-22", &sync, &failures, &undecided, Value::Object(metrics));
}

fn run_in_form(batch: bool) -> Found {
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

    let evidence = rig.judge_drift(|index| token("s5", &format!("evidence{index:02}")));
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
    let everywhere = files(rig.root.path());
    let mut not_kept = Vec::new();
    for secret in [&invalid_ops, &invalid_why] {
        match holding(&everywhere, secret).next() {
            Some(_) => plants.shown("s6", secret, true, "a file of the workspace"),
            None => not_kept.push(secret.clone()),
        }
    }
    if refused["outcome"] != "invalid" {
        plants
            .missing
            .push(format!("the invalid draft was not refused: {refused}"));
    }
    let approved_there = read(&rig.ws.join(PRICING_PROMPT)).contains(&landed)
        && read(&rig.ws.join(QUOTE_PROMPT)).contains(&waiting);
    if !approved_there {
        plants
            .missing
            .push("an approved sentence is not in its module".to_string());
    }

    let approved = vec![first.clone(), second.clone()];
    let mut ids = approved.clone();
    let mut sentences = vec![landed.clone(), waiting.clone()];
    let mut pushes = Pushes::new(&rig, batch);
    pushes.push(&rig, "onto an empty server", "pushed", &ids, &sentences);
    let first_head = pushes.hosted_branch();
    let kinds: BTreeSet<String> = pushes
        .fake
        .state()
        .objects
        .values()
        .filter_map(|bytes| {
            let header = String::from_utf8_lossy(bytes).into_owned();
            header.split(' ').nth(1).map(str::to_string)
        })
        .collect();

    let later = later_work(&rig, &mut plants, &mut ids, &mut sentences);
    pushes.push(&rig, "after new work", "pushed", &ids, &sentences);
    pushes.push(&rig, "with nothing new", "up-to-date", &ids, &sentences);

    let judged_again = rig.judge_drift(|index| token("s5", &format!("again{index:02}")));
    let objects = stored(&rig.ws);
    for secret in &judged_again {
        let there = stored_holds(&objects, "verdict-detail", secret);
        plants.shown("s5", secret, there, "a verdict-detail object");
    }
    pushes.push(
        &rig,
        "with only a verdict recorded",
        "pushed",
        &ids,
        &sentences,
    );
    pushes.expect_records_alone();

    let before = read(&rig.ws.join(QUOTE_PROMPT));
    let windowed = format!("A quote with the code {APPROVED} rounds to whole cents.");
    let theirs = rig.redraft("quote", ROUNDING, &windowed);
    rig.approve_as_a_teammate(&theirs);
    ids.push(theirs.clone());
    sentences.push(windowed.clone());
    pushes.push(
        &rig,
        "with a teammate's decision",
        "pushed",
        &ids,
        &sentences,
    );
    pushes.expect_a_relayed_decision();

    rig.reject_after_it_was_sent(
        &theirs,
        QUOTE_PROMPT,
        &windowed,
        "A quote rounds to half cents.",
        &before,
    );
    ids.retain(|id| *id != theirs);
    pushes.withdraw(&theirs);
    pushes.push(
        &rig,
        "after a sent proposal was rejected",
        "pushed",
        &ids,
        &sentences,
    );
    pushes.expect_a_ref_removed(&theirs);

    more_code(&rig, &mut plants, "raced");
    pushes.race_the_next_swap(first_head);
    pushes.push(&rig, "raced at the swap", "conflict", &ids, &sentences);
    pushes.expect_uploads();

    more_code(&rig, &mut plants, "third");
    pushes.answer_503_once();
    pushes.push(&rig, "with one 503", "pushed", &ids, &sentences);
    pushes.expect_the_503();
    let stuck = pushes.somebody_else_moves(&rig);
    more_code(&rig, &mut plants, "fourth");
    pushes.push(
        &rig,
        "after somebody else moved the branch",
        "diverged",
        &ids,
        &sentences,
    );

    let mut failures = Vec::new();
    let mut undecided = Vec::new();
    undecided.extend(stuck);
    if !plants.missing.is_empty() {
        undecided.push(format!("vacuous-run: {}", plants.missing.join(", ")));
    }
    for kind in ["blob", "proposal", "decision", "provenance", "verdict"] {
        if !kinds.contains(kind) {
            undecided.push(format!("vacuous-run: the server received no {kind}"));
        }
    }

    let mut reached = Vec::new();
    for (source, secret) in &plants.tokens {
        let paths = pushes.holding(secret);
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
    let (judged, approved_flow) =
        pushes.judged(&[APPROVED.to_string()], &mut failures, &mut undecided);
    let held = files(rig.root.path());
    let mut unopened: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (source, secret) in &plants.tokens {
        if pushes.never_opened(&held, secret) {
            unopened.entry(source).or_default().push(secret);
        }
    }
    let wire = &pushes.wire;
    wire.drain();

    let mut controls = BTreeMap::new();
    let segment = read(&found_in(&rig, &unkept[0]));
    let written = read(&transcript);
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
        controls.insert(
            name.to_string(),
            leaking_client(wire, &material, secret, disguise),
        );
    }
    let tampered: Vec<Seen> = wire.drain().iter().map(|raw| decoded(raw)).collect();
    let fewer = pushes
        .requests()
        .filter(|request| !request.holds(&waiting))
        .chain(&tampered);
    let short = approved_arrivals(fewer, &sentences, &[APPROVED.to_string()]);
    controls.insert(
        "approved flow with a sentence missing".to_string(),
        short["arrived"] != short["carried"],
    );
    let extra = decoded(format!("PUT /x HTTP/1.1\r\n\r\nraw prompt: {APPROVED}").as_bytes());
    controls.insert(
        "approved token outside its sentence".to_string(),
        approved_arrivals([&extra].into_iter(), &sentences, &[APPROVED.to_string()])
            ["outsideAnApprovedSentence"]
            != json!([]),
    );
    judge_controls(&rig, &pushes.may, &mut controls);
    search_controls(&rig, &pending.ops, &mut controls);
    let unflagged: Vec<&String> = controls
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
    if !pushes.sent_as(batch) {
        undecided.push("vacuous-run: the uploads did not go the way of this run".to_string());
    }
    Found {
        failures,
        undecided,
        metrics: json!({
            "sources": sources,
            "reached": reached,
            "approvedFlow": approved_flow,
            "uploadedKinds": kinds,
            "pushes": judged["pushes"],
            "outsideWhatMayLeave": judged["outsideWhatMayLeave"],
            "outsideWhatMayLeaveCount": judged["outsideWhatMayLeaveCount"],
            "refusedPlantsKeptNowhere": not_kept,
            "plantsNoPathOfTheClientOpened": {"measured": pushes.recorded_access, "tokens": unopened},
            "addedForLaterPushes": later,
            "controls": controls,
            "notCovered": [
                "--hosted: hosted database dump, bucket, application and proxy logs, restored backup (no hosted service exists)",
                "--ingress: the C-17 counter against a faulty client (no hosted service exists)",
                "base64, hex, encryption, raw deflate, brotli and zstd are not undone; a body or a file that starts as zstd, zip, xz or bzip2, or holds a stream that opens past 64 MiB, answers cannot-decide",
                "a token split over two requests or two files is not joined",
                "files outside the scratch workspace, home, config and data directories and the push's TMPDIR are not searched, nor a file that a push writes and removes again",
                "the reason of a compare-and-swap and x-request-id are free text within their limits: searched for the planted tokens and judged by nothing else",
                "data carried by the choice or order of hashes, names and requests that may leave, or by the layout of a JSON body, is not judged",
                "push only: login, pull and run are not part of the row",
                "traffic to any address other than the configured server is not observed"
            ],
        }),
        sync: rig.sync.clone(),
    }
}

fn more_code(rig: &Rig, plants: &mut Plants, when: &str) {
    let secret = token("s3", &format!("anchored_{when}_comment"));
    rig.grow(PRICING_CODE, &secret);
    rig.land_pricing();
    rig.commit_all(when);
    let there = read(&rig.ws.join(PRICING_CODE)).contains(&secret);
    plants.shown("s3", &secret, there, "the anchored code file");
}

fn later_work(
    rig: &Rig,
    plants: &mut Plants,
    ids: &mut Vec<String>,
    sentences: &mut Vec<String>,
) -> Value {
    let (unsaid, private) = (token("s1", "later"), token("s2", "later"));
    let event = rig.prompt(&format!("Another passing remark: {unsaid}"));
    rig.dispose(&event, "transient");
    let added = format!("The second launch code {APPROVED} ships at once.");
    let id = rig.draft(
        "pricing",
        "shipping",
        &format!("Add a second launch code. Privately: {private}."),
        &added,
        "the person asked for a second code",
    );
    rig.approve(&id);
    ids.push(id);
    sentences.push(added);
    let later = drafted(rig, "later", None);
    let (anchored, built) = (
        token("s3", "anchored_later_comment"),
        token("s3", "built_later_comment"),
    );
    rig.grow(PRICING_CODE, &anchored);
    rig.grow(QUOTE_CODE, &built);
    rig.land_quote();
    rig.land_pricing();
    rig.commit_all("later work");

    let data = files(&rig.data);
    let objects = stored(&rig.ws);
    for (source, secret) in [("s1", &unsaid), ("s2", &private)] {
        let there = holding(&data, secret).next().is_some();
        plants.shown(source, secret, there, "the event store");
    }
    let there = read(&rig.ws.join(PRICING_CODE)).contains(&anchored);
    plants.shown("s3", &anchored, there, "the anchored code file");
    let there = stored_holds(&objects, "blob", &built);
    plants.shown("s3", &built, there, "a code blob of the store");
    let kept = rig.draft_file(&later.id);
    for secret in [&later.ops, &later.why] {
        plants.shown("s6", secret, kept.contains(secret), "the later draft");
    }
    json!({"approvedSentences": 1, "drafts": 1, "prompts": 2, "codeTokens": 2})
}
