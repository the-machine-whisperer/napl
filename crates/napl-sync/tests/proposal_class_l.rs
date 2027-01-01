#[path = "support/canary.rs"]
mod canary;
mod support;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use canary::{
    approved_arrivals, contains, judge_controls, leaking_client, proposal_id, read, report,
    search_controls, send, stored, stored_holds, Disguise, Pushes, Rig, GRANT, PRICING_CODE,
    PROJECT, QUOTE_CODE, QUOTE_PROMPT,
};
use napl_sync::objects::Object;
use serde_json::{json, Value};

const PENDING: &str = "pending";
const REJECTED: &str = "rejected";
const SUPERSEDED: &str = "superseded";
const SHARED: &str = "shared";
const ROUTES: [&str; 5] = [
    "/q?expr=.",
    "/q?expr=.&workingTree=true",
    "/q?expr=.&output=markdown",
    "/q?expr=.state&raw=true",
    "/openapi.json",
];

struct Draft {
    class: &'static str,
    id: String,
    ops: String,
    why: String,
}

fn token(name: &str, part: &str) -> String {
    format!("canary_v48_{name}_{part}_q7x")
}

fn drafted(rig: &Rig, class: &'static str, name: &str, supersedes: Option<&str>) -> Draft {
    let (ops, why) = (token(name, "ops"), token(name, "why"));
    let mut arguments = json!({
        "module": "pricing", "rationale": format!("draft reason {why}"),
        "ops": [{"op": "add-sentence", "section": "returns", "text": format!("The draft rule {ops} applies.")}],
    });
    if let Some(older) = supersedes {
        arguments["supersedes"] = json!([older]);
    }
    let id = proposal_id(&rig.propose("Change the returns rule", arguments));
    Draft {
        class,
        id,
        ops,
        why,
    }
}

fn served(rig: &Rig) -> Vec<(&'static str, String)> {
    let mut child = Command::new(&rig.napl)
        .args(["serve", "--port", "0", "--workspace"])
        .arg(&rig.ws)
        .env("XDG_DATA_HOME", &rig.data)
        .env("HOME", &rig.home)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("napl serve");
    let mut line = String::new();
    let announced = BufReader::new(child.stdout.take().expect("stdout")).read_line(&mut line);
    let port =
        serde_json::from_str::<Value>(&line).map(|said| said["port"].as_u64().unwrap_or_default());
    let pages: Vec<(&str, String)> = match (announced, port) {
        (Ok(_), Ok(port)) => ROUTES
            .iter()
            .map(|route| {
                let ask = format!(
                    "GET {route} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                );
                (*route, send(&format!("127.0.0.1:{port}"), ask.as_bytes()))
            })
            .collect(),
        _ => Vec::new(),
    };
    let _ = child.kill();
    let _ = child.wait();
    pages
}

fn shown_on(drafts: &[Draft], surfaces: &[(String, &str)]) -> Vec<Value> {
    let mut shown = Vec::new();
    for draft in drafts.iter().filter(|draft| draft.class != SHARED) {
        for secret in [&draft.ops, &draft.why, &draft.id] {
            for (surface, page) in surfaces {
                if page.contains(secret.as_str()) {
                    shown.push(json!({"class": draft.class, "token": secret, "surface": surface}));
                }
            }
        }
    }
    shown
}

fn mentioned(page: &str, drafts: &[Draft], class: Option<&str>, pick: fn(&Draft) -> &str) -> usize {
    drafts
        .iter()
        .filter(|draft| class.is_none_or(|class| draft.class == class))
        .filter(|draft| page.contains(pick(draft)))
        .count()
}

fn refusals(database: &str) -> Option<u64> {
    let output = Command::new("psql")
        .args(["-Atqc", "select count(*) from audit where action = 'ingress.refused' and target like 'draft-not-syncable:%'", database])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn upload(server: &str, object: &Object) -> String {
    let mut request = format!(
        "PUT /v1/p/{PROJECT}/objects/{} HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {GRANT}\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        object.name,
        server.trim_start_matches("http://"),
        object.envelope.len()
    )
    .into_bytes();
    request.extend_from_slice(&object.envelope);
    send(server, &request)
}

fn hosted_refusal(objects: &[Object], draft: &Draft) -> Value {
    let (Ok(server), Ok(database)) = (
        std::env::var("CANARY_SYNC_API_URL"),
        std::env::var("CANARY_PG_URL"),
    ) else {
        let why = std::env::var("CANARY_SERVER_ABSENT")
            .unwrap_or_else(|_| "sut-absent: no server was started".to_string());
        return json!({"asked": false, "why": why});
    };
    let object = objects
        .iter()
        .find(|object| {
            object.kind.as_wire() == "proposal" && contains(&object.envelope, &draft.ops)
        })
        .expect("the shared draft's proposal object");
    let before = refusals(&database);
    let answer = upload(&server, object);
    let status = answer.split_whitespace().nth(1).unwrap_or_default();
    let body: Value = answer
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str(body).ok())
        .unwrap_or(Value::Null);
    json!({"asked": true, "httpStatus": status, "outcome": body["outcome"], "refusalRows": [before, refusals(&database)], "uploadedBytes": object.envelope.len()})
}

fn judge_server(hosted: &Value, failures: &mut Vec<String>, undecided: &mut Vec<String>) {
    if hosted["asked"] != true {
        undecided.extend(
            hosted["why"]
                .as_str()
                .unwrap_or("sut-absent: no server was started")
                .split("; ")
                .map(str::to_string),
        );
        return;
    }
    if hosted["httpStatus"] != "422" || hosted["outcome"] != "draft-not-syncable" {
        failures.push(format!("the server did not refuse the draft: {hosted}"));
    }
    let rows: Vec<u64> = hosted["refusalRows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .collect();
    match rows[..] {
        [before, after] if after == before + 1 => {}
        [_, _] => failures.push(format!("the refusal was not counted once: {hosted}")),
        _ => undecided.push("infra: the refusal count could not be read".to_string()),
    }
}

struct Found {
    failures: Vec<String>,
    undecided: Vec<String>,
    metrics: Value,
    sync: PathBuf,
}

#[test]
#[ignore = "run through scripts/verify/proposal-class-l.sh"]
fn proposal_class_l() {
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
    report("V-48", &sync, &failures, &undecided, Value::Object(metrics));
}

fn run_in_form(batch: bool) -> Found {
    let rig = Rig::new(&BTreeMap::from([
        (PRICING_CODE, "pub const FREE: u32 = 10000;\n".to_string()),
        (
            QUOTE_CODE,
            "pub fn total(lines: &[u32]) -> u32 { lines.iter().sum() }\npub const A: u32 = 1;\npub const B: u32 = 2;\n".to_string(),
        ),
    ]));

    let mut approved = Vec::new();
    let mut ids = Vec::new();
    let mut tokens = Vec::new();
    for index in 0..5 {
        let name = token(&format!("approved{index}"), "ops");
        let text = format!("The agreed rule {name} applies.");
        let (module, section) = match index {
            4 => ("quote", "rounding"),
            _ => ("pricing", "shipping"),
        };
        let id = rig.draft(
            module,
            section,
            "Add an agreed rule",
            &text,
            "the person agreed it",
        );
        rig.approve(&id);
        ids.push(id);
        approved.push(text);
        tokens.push(name);
    }

    let mut drafts = Vec::new();
    for index in 0..5 {
        let draft = drafted(&rig, REJECTED, &format!("rejected{index}"), None);
        rig.reject(&draft.id);
        drafts.push(draft);
    }
    for index in 0..5 {
        let older = drafted(&rig, SUPERSEDED, &format!("superseded{index}"), None);
        let newer = drafted(&rig, PENDING, &format!("pending{index}"), Some(&older.id));
        drafts.extend([older, newer]);
    }
    for index in 5..10 {
        drafts.push(drafted(&rig, PENDING, &format!("pending{index}"), None));
    }
    for index in 0..3 {
        let draft = drafted(&rig, SHARED, &format!("shared{index}"), None);
        rig.napl_ok(&["proposal", "share", &draft.id]);
        drafts.push(draft);
    }
    rig.commit_all("work");

    let states = rig.states();
    let tracked = rig.git(&["ls-files", ".napl/store/proposals"]);
    let objects = stored(&rig.ws);
    let mut missing = Vec::new();
    for draft in &drafts {
        let state = match draft.class {
            REJECTED => "rejected",
            SUPERSEDED => "superseded",
            _ => "proposed",
        };
        let kept = rig.draft_file(&draft.id);
        let shared_in_git = draft.class != SHARED
            || (tracked.contains(&draft.id) && stored_holds(&objects, "proposal", &draft.ops));
        if states.get(&draft.id).map(String::as_str) != Some(state)
            || !kept.contains(&draft.ops)
            || !kept.contains(&draft.why)
            || !shared_in_git
        {
            missing.push(format!("{} {} is not as planted", draft.class, draft.id));
        }
    }

    let mut pushes = Pushes::new(&rig, batch);
    pushes.push(&rig, "onto an empty server", "pushed", &ids, &approved);
    let first_head = pushes.hosted_branch();

    let text = format!("The agreed rule {} applies.", token("approved5", "ops"));
    let id = rig.draft(
        "pricing",
        "shipping",
        "Add one more agreed rule",
        &text,
        "the person agreed it",
    );
    rig.approve(&id);
    ids.push(id);
    approved.push(text);
    tokens.push(token("approved5", "ops"));
    let later = vec![drafted(&rig, PENDING, "later0", None)];
    rig.grow(PRICING_CODE, "second");
    rig.land_pricing();
    rig.commit_all("later work");
    for draft in &later {
        let kept = rig.draft_file(&draft.id);
        if !kept.contains(&draft.ops) || !kept.contains(&draft.why) {
            missing.push(format!("{} {} is not as planted", draft.class, draft.id));
        }
    }
    pushes.push(&rig, "after new work", "pushed", &ids, &approved);
    pushes.push(&rig, "with nothing new", "up-to-date", &ids, &approved);

    rig.judge_drift(|index| format!("nothing quoted {index}"));
    pushes.push(
        &rig,
        "with only a verdict recorded",
        "pushed",
        &ids,
        &approved,
    );
    pushes.expect_records_alone();

    let before = read(&rig.ws.join(QUOTE_PROMPT));
    let windowed = format!("The agreed rounding {} applies.", token("approved6", "ops"));
    let theirs = rig.redraft("quote", "A quote rounds to whole cents.", &windowed);
    rig.approve_as_a_teammate(&theirs);
    ids.push(theirs.clone());
    approved.push(windowed.clone());
    tokens.push(token("approved6", "ops"));
    pushes.push(
        &rig,
        "with a teammate's decision",
        "pushed",
        &ids,
        &approved,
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
        &approved,
    );
    pushes.expect_a_ref_removed(&theirs);

    rig.grow(PRICING_CODE, "raced");
    rig.land_pricing();
    rig.commit_all("raced");
    pushes.race_the_next_swap(first_head);
    pushes.push(&rig, "raced at the swap", "conflict", &ids, &approved);
    pushes.expect_uploads();

    rig.grow(PRICING_CODE, "third");
    rig.land_pricing();
    rig.commit_all("third");
    pushes.answer_503_once();
    pushes.push(&rig, "with one 503", "pushed", &ids, &approved);
    pushes.expect_the_503();
    let stuck = pushes.somebody_else_moves(&rig);
    rig.grow(PRICING_CODE, "fourth");
    rig.land_pricing();
    rig.commit_all("fourth");
    pushes.push(
        &rig,
        "after somebody else moved the branch",
        "diverged",
        &ids,
        &approved,
    );

    let mut failures = Vec::new();
    let mut undecided = Vec::new();
    undecided.extend(stuck);
    if !missing.is_empty() {
        undecided.push(format!("vacuous-run: {}", missing.join(", ")));
    }

    let mut reached = Vec::new();
    for draft in drafts.iter().chain(&later) {
        for secret in [&draft.ops, &draft.why] {
            let paths = pushes.holding(secret);
            if !paths.is_empty() {
                reached.push(json!({"class": draft.class, "token": secret, "paths": paths}));
            }
        }
    }
    if !reached.is_empty() {
        failures.push(format!(
            "{} draft token(s) left the machine or the client's files",
            reached.len()
        ));
    }
    let (judged, arrivals) = pushes.judged(&tokens, &mut failures, &mut undecided);

    let pages = served(&rig);
    let shareable = rig.napl(&["q", "--shareable", "."], "");
    let local = rig.napl(&["q", "."], "");
    if pages.len() != ROUTES.len()
        || pages
            .iter()
            .any(|(_, page)| !page.starts_with("HTTP/1.1 200"))
        || !shareable.contains("\"proposals\"")
    {
        undecided.push("vacuous-run: napl serve or napl q --shareable did not answer".to_string());
    }
    let published: Vec<(String, &str)> = pages
        .iter()
        .map(|(route, page)| (format!("napl serve {route}"), page.as_str()))
        .chain([("napl q --shareable".to_string(), shareable.as_str())])
        .collect();
    let shown = shown_on(&drafts, &published);
    if !shown.is_empty() {
        failures.push(format!(
            "napl serve or q --shareable shows unshared drafts {} time(s)",
            shown.len()
        ));
    }
    let serve_text: String = pages.iter().map(|(_, page)| page.as_str()).collect();
    let listings = json!({
        "sharedDraftsServeLists": mentioned(&serve_text, &drafts, Some(SHARED), |draft| &draft.id),
        "sharedRationalesServeShows": mentioned(&serve_text, &drafts, Some(SHARED), |draft| &draft.why),
        "sharedSentencesServeShows": mentioned(&serve_text, &drafts, Some(SHARED), |draft| &draft.ops),
        "draftsPlainQLists": mentioned(&local, &drafts, None, |draft| &draft.id),
    });

    let objects = stored(&rig.ws);
    let shared = drafts
        .iter()
        .find(|draft| draft.class == SHARED)
        .expect("a shared draft");
    let hosted = hosted_refusal(&objects, shared);
    judge_server(&hosted, &mut failures, &mut undecided);

    let wire = &pushes.wire;
    wire.drain();
    let mut controls = BTreeMap::new();
    for (class, disguise) in [
        (PENDING, Disguise::Plain),
        (REJECTED, Disguise::Gzip),
        (SUPERSEDED, Disguise::Escaped),
        (SHARED, Disguise::Chunked),
    ] {
        let draft = drafts
            .iter()
            .find(|draft| draft.class == class)
            .expect("a draft of each class");
        controls.insert(
            format!("{class} draft sent"),
            leaking_client(wire, &rig.draft_file(&draft.id), &draft.ops, disguise),
        );
    }
    wire.drain();
    let fewer = pushes
        .requests()
        .filter(|request| !request.holds(&approved[4]));
    let short = approved_arrivals(fewer, &approved, &tokens);
    controls.insert(
        "approved flow with a sentence missing".to_string(),
        short["arrived"] != short["carried"],
    );
    judge_controls(&rig, &pushes.may, &mut controls);
    search_controls(&rig, &drafts[0].ops, &mut controls);
    let listed = shown_on(&drafts, &[("napl q".to_string(), local.as_str())]);
    controls.insert(
        "a surface that lists drafts (plain napl q)".to_string(),
        [PENDING, REJECTED, SUPERSEDED]
            .iter()
            .all(|class| listed.iter().any(|one| one["class"] == *class)),
    );
    let unflagged: Vec<&String> = controls
        .iter()
        .filter(|(_, flagged)| !**flagged)
        .map(|(name, _)| name)
        .collect();
    if !unflagged.is_empty() {
        undecided.push(format!("net-assert-control-unflagged: {unflagged:?}"));
    }

    let counts: BTreeMap<&str, usize> = [PENDING, REJECTED, SUPERSEDED, SHARED]
        .into_iter()
        .map(|class| {
            (
                class,
                drafts.iter().filter(|draft| draft.class == class).count(),
            )
        })
        .collect();
    let mut unmet = vec![
        "'q omits every draft': plain napl q is a local surface and lists drafts by design; the omission is asserted on napl serve and napl q --shareable",
        "'serve omits every draft': a shared draft is a published record that serve lists with its rationale; only unshared drafts are omitted (the row is wider than 01 C-15)",
    ];
    if hosted["asked"] == true {
        unmet.push("'the C-17 counter rises by the planted bytes': the server counts one audit row per refused object, not bytes");
    }
    if !pushes.sent_as(batch) {
        undecided.push("vacuous-run: the uploads did not go the way of this run".to_string());
    }
    Found {
        failures,
        undecided,
        metrics: json!({
            "drafts": counts,
            "draftTokensReached": reached,
            "approvedFlow": arrivals,
            "unsharedDraftsShownByServeOrShareableQ": shown,
            "publishedListings": listings,
            "server": hosted,
            "pushes": judged["pushes"],
            "outsideWhatMayLeave": judged["outsideWhatMayLeave"],
            "outsideWhatMayLeaveCount": judged["outsideWhatMayLeaveCount"],
            "draftsAddedForLaterPushes": later.len(),
            "controls": controls,
            "rowNotMetAsWritten": unmet,
            "notCovered": [
                "staging: the run against a hosted service and its web read pages (none exists)",
                "base64, hex, encryption, raw deflate, brotli and zstd are not undone; a body or a file that starts as zstd, zip, xz or bzip2, or holds a stream that opens past 64 MiB, answers cannot-decide",
                "the workspace holds no claim-lines record: whether one leaves is judged by V-22 alone",
                "a token split over two requests or two files is not joined",
                "files outside the scratch workspace, home, config and data directories and the push's TMPDIR are not searched, nor a file that a push writes and removes again",
                "the reason of a compare-and-swap and x-request-id are free text within their limits: searched for the planted tokens and judged by nothing else",
                "data carried by the choice or order of hashes, names and requests that may leave, or by the layout of a JSON body, is not judged",
                "traffic to any address other than the configured server is not observed"
            ],
        }),
        sync: rig.sync.clone(),
    }
}
