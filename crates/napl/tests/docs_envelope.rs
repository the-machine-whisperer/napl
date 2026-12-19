//! The docs envelope: `napl q --output=markdown`. These prove the vectors the
//! query prompt pins for the envelope, its regrouping, and its rendering.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{commit_with_attribution, display, scratch, write, Scratch};
use napl::directive::split_docs;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_napl");

fn run(ws: &Path, args: &[&str], stdin: Option<&str>) -> (i32, String, String) {
    let mut command = Command::new(BIN);
    command.arg("--workspace").arg(display(ws));
    for arg in args {
        command.arg(arg);
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().expect("the napl binary spawns");
    {
        let mut sink = child.stdin.take().expect("stdin is piped");
        if let Some(text) = stdin {
            match sink.write_all(text.as_bytes()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(error) => panic!("stdin writes: {error}"),
            }
        }
    }
    let out = child.wait_with_output().expect("the binary runs to completion");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const BASE_PROMPT: &str = "---\nmodule: base\ndeps: []\ntargets: [rust]\n---\n:::docs\n### The base module\n\nOne greeting, exposed once.\n:::\n# base\n\nExpose a greeting.\n\n:::note\nThe greeting never throws.\n:::\n\n::: test\nname: base greets\ngiven: { workspace: fixture_two_modules }\nexpect: { greeting: true }\n:::\n";

const CONSUMER_PROMPT: &str = "---\nmodule: consumer\ndeps: []\ntargets: [rust]\n---\n:::docs\n### The consumer module\n\nIt shouts what base greets with.\n:::\n# consumer\n\nShout the greeting.\n\n:::example{lang=\"cli\" name=\"read the status\"}\nnapl status\n:::\n\nThe shout is loud.\n";

const BASE_API: &str = "pub fn greet() -> &'static str {\n    \"hello\"\n}\n";
const BASE_WHOLE: &str = "pub fn farewell() {}\n";
const CONSUMER_API: &str = "pub fn shout() {}\n";

/// Lay out a candidate directory holding the given owned files.
fn candidate(scratch: &Scratch, label: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = scratch.root.join(format!("candidate-{label}"));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, contents) in files {
        write(&dir.join(path), contents);
    }
    dir
}

fn install(scratch: &Scratch, ws: &Path, module: &str, files: &[(&str, &str)], map: &str) {
    let dir = candidate(scratch, module, files);
    let done = commit_with_attribution(scratch, ws, module, module, &dir, map);
    assert_eq!(done.exit_code, 0, "{}", String::from_utf8_lossy(&done.stdout));
}

const BASE_MAP: &str = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 4\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 2\n    note: the greeting\n  - promptLines: whole\n    file: crates/base/src/whole.rs\n    lines: whole\n    note: claimed whole\n";

const CONSUMER_MAP: &str = "module: consumer\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 5\n    file: crates/consumer/src/api.rs\n    lines:\n      - 1\n      - 1\n    note: the shout\n";

/// Two committed modules whose prompts carry docs, so the envelope has prose,
/// cases, and both a range claim and a whole claim to excerpt.
fn two_modules(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("crates/base/base.napl"), BASE_PROMPT);
    write(&ws.join("crates/consumer/consumer.napl"), CONSUMER_PROMPT);
    install(
        &scratch,
        &ws,
        "base",
        &[
            ("crates/base/src/api.rs", BASE_API),
            ("crates/base/src/whole.rs", BASE_WHOLE),
        ],
        BASE_MAP,
    );
    install(
        &scratch,
        &ws,
        "consumer",
        &[("crates/consumer/src/api.rs", CONSUMER_API)],
        CONSUMER_MAP,
    );
    (scratch, ws)
}

const OVERLAPPING_MAP: &str = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 4\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 2\n    note: the greeting\n  - promptLines:\n      - 1\n      - 4\n    file: crates/base/src/whole.rs\n    lines:\n      - 1\n      - 1\n    note: the farewell beside it\n  - promptLines:\n      - 1\n      - 4\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 2\n    note: the same span claimed twice\n";

/// Two further claims over the same prompt, one narrower than the merged range
/// and one wider, so a fence sitting inside all of them resolves entries that
/// live beyond the envelope section it is served in.
const OVERLAPPING_EXTRA: &str = "  - promptLines:\n      - 4\n      - 4\n    file: crates/base/src/whole.rs\n    lines:\n      - 1\n      - 1\n    note: the narrowest claim over the note\n  - promptLines:\n      - 1\n      - 9\n    law: true\n    note: the module law over everything\n";

/// One module whose map claims the same prompt range three times, twice over the
/// same span of the same file, plus one narrower and one wider claim.
fn overlapping_attribution(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("crates/base/base.napl"), BASE_PROMPT);
    install(
        &scratch,
        &ws,
        "base",
        &[
            ("crates/base/src/api.rs", BASE_API),
            ("crates/base/src/whole.rs", BASE_WHOLE),
        ],
        &format!("{OVERLAPPING_MAP}{OVERLAPPING_EXTRA}"),
    );
    (scratch, ws)
}

const CONTAINED_LAW_MAP: &str = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 9\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 2\n    note: the greeting\n  - promptLines:\n      - 5\n      - 9\n    law: true\n    note: the case governs the module rather than any one path\n";

/// One module whose map carries a law over the lines the directive case sits on,
/// strictly inside the range the file claim covers.
fn with_directive_case(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("crates/base/base.napl"), BASE_PROMPT);
    install(
        &scratch,
        &ws,
        "base",
        &[("crates/base/src/api.rs", BASE_API)],
        CONTAINED_LAW_MAP,
    );
    (scratch, ws)
}

/// A module whose two note fences sit at different semantic anchors, and whose
/// second one shares no physical range with anything the working tree will hold.
const ANCHORED_PROMPT: &str = "---\nmodule: anchored\ndeps: []\ntargets: [rust]\n---\n# anchored\n\nAlpha prose.\n\n:::note\nThe alpha caveat.\n:::\n\n## beta\n\nBeta prose.\n\n:::note\nThe beta caveat.\n:::\n";

/// The same module after a working-tree edit that moves the alpha caveat down to
/// exactly the physical range the committed beta caveat occupies, by growing a
/// docs fence above it. Only docs fences moved, so the semantic body, and every
/// attribution endpoint over it, is byte for byte the committed one.
const ANCHORED_MOVED: &str = "---\nmodule: anchored\ndeps: []\ntargets: [rust]\n---\n# anchored\n\nAlpha prose.\n\n:::docs\nFiller one.\nFiller two.\nFiller three.\nFiller four.\nFiller five.\nFiller six.\n:::\n:::note\nThe alpha caveat.\n:::\n\n## beta\n\nBeta prose.\n";

const ANCHORED_MAP: &str = "module: anchored\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 4\n    file: crates/anchored/src/api.rs\n    lines: whole\n    note: the alpha claim\n  - promptLines:\n      - 5\n      - 7\n    file: crates/anchored/src/api.rs\n    lines: whole\n    note: the beta claim\n";

fn anchored(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("crates/anchored/anchored.napl"), ANCHORED_PROMPT);
    install(
        &scratch,
        &ws,
        "anchored",
        &[("crates/anchored/src/api.rs", BASE_API)],
        ANCHORED_MAP,
    );
    (scratch, ws)
}

/// Two claims a fence resolves that agree on span, path, start line, and note,
/// and differ only in the file range each one claims.
const TIED_MAP: &str = "module: base\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 4\n    file: crates/base/src/api.rs\n    lines:\n      - 1\n      - 3\n    note: the same note\n  - promptLines:\n      - 1\n      - 4\n    file: crates/base/src/api.rs\n    lines:\n      - 2\n      - 2\n    note: the same note\n";

fn tied_attribution(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("crates/base/base.napl"), BASE_PROMPT);
    install(&scratch, &ws, "base", &[("crates/base/src/api.rs", BASE_API)], TIED_MAP);
    (scratch, ws)
}

/// A module whose preamble opens with a code block showing a heading, and whose
/// example is named with free text carrying a double quote.
const QUOTED_PROMPT: &str = "---\nmodule: quoted\ndeps: []\ntargets: [rust]\n---\n:::docs\n```md\n# Not the title\n```\n\n# The real title\n\nThe description paragraph.\n:::\n# quoted\n\nExpose a greeting.\n\n:::example{lang=\"cli\" name='the \"quoted\" name'}\nnapl status\n:::\n";

const QUOTED_MAP: &str = "module: quoted\ntarget: rust\nentries:\n  - promptLines:\n      - 1\n      - 3\n    file: crates/quoted/src/api.rs\n    lines: whole\n    note: the greeting\n";

fn quoted(label: &str) -> (Scratch, PathBuf) {
    let scratch = scratch(label);
    let ws = scratch.root.join("ws");
    std::fs::create_dir_all(ws.join(".napl")).unwrap();
    write(&ws.join("crates/quoted/quoted.napl"), QUOTED_PROMPT);
    install(
        &scratch,
        &ws,
        "quoted",
        &[("crates/quoted/src/api.rs", BASE_API)],
        QUOTED_MAP,
    );
    (scratch, ws)
}

fn envelope(ws: &Path, expr: &str) -> Value {
    let (code, out, err) = run(ws, &["q", expr, "--output=markdown"], None);
    assert_eq!(code, 0, "{expr} failed: {err}");
    serde_json::from_str(&out).expect("the envelope is JSON")
}

fn working_tree_envelope(ws: &Path, expr: &str) -> Value {
    let (code, out, err) = run(ws, &["q", expr, "--output=markdown", "--working-tree"], None);
    assert_eq!(code, 0, "{expr} failed: {err}");
    serde_json::from_str(&out).expect("the envelope is JSON")
}

fn source_notes(fence: &Value) -> Vec<Value> {
    fence["sources"]
        .as_array()
        .expect("sources are a list")
        .iter()
        .map(|source| source["note"].clone())
        .collect()
}

fn module_of<'a>(envelope: &'a Value, name: &str) -> &'a Value {
    envelope["modules"]
        .as_array()
        .expect("modules are a list")
        .iter()
        .find(|module| module["name"] == json!(name))
        .unwrap_or_else(|| panic!("{name} is in the envelope: {envelope}"))
}

fn section_at(module: &Value, start: u64, end: u64) -> &Value {
    module["sections"]
        .as_array()
        .expect("sections are a list")
        .iter()
        .find(|section| section["lines"] == json!([start, end]))
        .unwrap_or_else(|| panic!("a section at {start},{end}: {}", module["sections"]))
}

#[test]
fn the_docs_envelope_is_byte_stable_and_canonically_shaped() {
    let (_scratch, ws) = two_modules("envelope-shape");
    let (first_code, first, err) = run(&ws, &["q", ".", "--output=markdown"], None);
    let (_second_code, second, _) = run(&ws, &["q", ".", "--output=markdown"], None);
    assert_eq!(first_code, 0, "{err}");
    assert_eq!(first, second, "the envelope is byte stable");
    let value: Value = serde_json::from_str(&first).expect("the envelope is JSON");
    let mut keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["docsVersion", "head", "modules"]);
    assert_eq!(value["docsVersion"], json!(1));
    assert!(first.ends_with("}\n"), "one trailing newline: {first:?}");
    let base = module_of(&value, "base");
    assert_eq!(base["title"], json!("The base module"));
    assert_eq!(base["description"], json!("One greeting, exposed once."));
    assert!(
        base["markdown"].as_str().unwrap().contains("One greeting, exposed once."),
        "the preamble is rendered: {}",
        base["markdown"]
    );
    assert_eq!(base["promptPath"], json!("crates/base/base.napl"));
}

#[test]
fn the_expression_selects_which_modules_the_envelope_renders() {
    let (_scratch, ws) = two_modules("envelope-selection");
    let one = envelope(&ws, ".modules[0]");
    let all = envelope(&ws, ".modules");
    assert_eq!(one["modules"].as_array().unwrap().len(), 1);
    assert_eq!(all["modules"].as_array().unwrap().len(), 2);
    assert_eq!(one["modules"][0]["name"], json!("base"));
}

#[test]
fn a_scalar_expression_result_refuses_markdown_output_naming_the_accepted_shapes() {
    let (_scratch, ws) = two_modules("envelope-scalar");
    let (code, out, err) = run(&ws, &["q", ".head", "--output=markdown"], None);
    assert_eq!(code, 2, "a scalar is refused: {out}{err}");
    let payload: Value = serde_json::from_str(&err).expect("the refusal is canonical JSON");
    assert_eq!(payload["kind"], json!("usage"));
    let detail = payload["detail"].as_str().expect("the detail is a string");
    for shape in ["the document itself", "one module value", "an array of module values"] {
        assert!(detail.contains(shape), "the refusal names {shape}: {detail}");
    }
}

#[test]
fn markdown_output_refuses_stdin_and_file_inputs() {
    let (_scratch, ws) = two_modules("envelope-inputs");
    let file = ws.join("some.json");
    write(&file, "{}\n");
    let (stdin_code, _, stdin_err) =
        run(&ws, &["q", ".", "--output=markdown", "-"], Some("{}"));
    let (file_code, _, file_err) =
        run(&ws, &["q", ".", "--output=markdown", &display(&file)], None);
    assert_eq!(stdin_code, 2, "stdin is refused: {stdin_err}");
    assert_eq!(file_code, 2, "a file input is refused: {file_err}");
    for err in [stdin_err, file_err] {
        let payload: Value = serde_json::from_str(&err).expect("the refusal is canonical JSON");
        assert_eq!(payload["kind"], json!("usage"));
        assert!(
            payload["detail"].as_str().unwrap().contains("reading of the store"),
            "the refusal teaches what the flag is: {payload}"
        );
    }
}

#[test]
fn envelope_sections_merge_same_range_entries_and_keep_every_provenance_record() {
    let (_scratch, ws) = overlapping_attribution("envelope-merge");
    let fresh = envelope(&ws, ".");
    let merged = section_at(module_of(&fresh, "base"), 1, 4);
    let files = merged["files"].as_array().expect("files are a list");
    assert_eq!(files.len(), 2, "the twice-claimed span appears once: {files:?}");
    let mut paths: Vec<&str> = files.iter().map(|file| file["path"].as_str().unwrap()).collect();
    paths.sort_unstable();
    assert_eq!(paths, vec!["crates/base/src/api.rs", "crates/base/src/whole.rs"]);
    assert_eq!(
        merged["provenance"].as_array().unwrap().len(),
        3,
        "every constituent's provenance record is kept: {}",
        merged["provenance"]
    );
    assert_eq!(merged["referenceStatus"], json!("fresh"));

    write(&ws.join("crates/base/src/whole.rs"), "pub fn farewell() { }\n");
    let drifted = envelope(&ws, ".");
    let merged = section_at(module_of(&drifted, "base"), 1, 4);
    assert_eq!(
        merged["referenceStatus"],
        json!("stale"),
        "one stale constituent makes the merged section stale"
    );
}

#[test]
fn a_contained_case_only_group_joins_its_section_carrying_files_and_staleness() {
    let (_scratch, ws) = with_directive_case("envelope-join");
    let value = envelope(&ws, ".");
    let base = module_of(&value, "base");
    let sections = base["sections"].as_array().expect("sections are a list");
    assert_eq!(sections.len(), 1, "the contained law joined rather than standing alone: {sections:?}");
    let joined = section_at(base, 1, 9);
    assert_eq!(joined["id"], json!("base-1-9"));
    let cases = joined["cases"].as_array().expect("cases are a list");
    assert_eq!(cases.len(), 1, "the case rides with the join: {cases:?}");
    assert_eq!(cases[0]["name"], json!("base greets"));
    assert_eq!(
        joined["files"].as_array().unwrap().len(),
        1,
        "the host's file survives the join: {}",
        joined["files"]
    );
    assert_eq!(
        joined["provenance"].as_array().unwrap().len(),
        2,
        "the joined group's provenance is kept: {}",
        joined["provenance"]
    );
    assert_eq!(joined["referenceStatus"], json!("fresh"));

    write(&ws.join("crates/base/src/api.rs"), "pub fn greet() -> &'static str {\n    \"hi\"\n}\n");
    let drifted = envelope(&ws, ".");
    assert_eq!(
        section_at(module_of(&drifted, "base"), 1, 9)["referenceStatus"],
        json!("stale"),
        "staleness merges through the join"
    );
}

#[test]
fn rendered_markdown_carries_no_jsx_html_or_directive_syntax() {
    let (_scratch, ws) = two_modules("envelope-markdown");
    let value = envelope(&ws, ".");
    let mut rendered: Vec<String> = Vec::new();
    for module in value["modules"].as_array().unwrap() {
        rendered.push(module["markdown"].as_str().unwrap_or_default().to_string());
        for section in module["sections"].as_array().unwrap() {
            rendered.push(section["markdown"].as_str().unwrap_or_default().to_string());
        }
    }
    let all = rendered.join("\n");
    assert!(all.contains("> [!NOTE]"), "a note is a GFM alert: {all}");
    assert!(all.contains("title=\"read the status\""), "an example names its title: {all}");
    assert!(!all.contains(":::"), "no directive syntax survives: {all}");
    assert!(!all.contains('<'), "no jsx and no raw html: {all}");
    assert!(!all.contains("&lt;"), "no escaped html either: {all}");
}

#[test]
fn an_example_containing_fences_renders_inside_a_longer_fence_run() {
    let body = "::: example{name=\"nested\"}\n```\nnapl status\n```\n:::\n";
    let split = split_docs(body).expect("the fence splits");
    let fence = json!({
        "attrs": split.docs[0].attrs,
        "body": split.docs[0].body,
        "directive": split.docs[0].directive,
        "lines": [split.docs[0].line_start, split.docs[0].line_end],
    });
    let rendered = napl::docs::render_fence(&fence);
    assert!(
        rendered.starts_with("````title=\"nested\"\n"),
        "the run is one backtick longer than the body's longest: {rendered:?}"
    );
    assert!(rendered.ends_with("\n````\n"), "and it closes with the same run: {rendered:?}");
    assert!(
        rendered.contains("```\nnapl status\n```"),
        "the body rides verbatim: {rendered:?}"
    );
}

/// The fence of one envelope section whose rendered markdown holds the marker.
fn fence_with<'a>(section: &'a Value, marker: &str) -> &'a Value {
    section["fences"]
        .as_array()
        .expect("fences are a list")
        .iter()
        .find(|fence| fence["markdown"].as_str().unwrap_or_default().contains(marker))
        .unwrap_or_else(|| panic!("a fence carrying {marker}: {}", section["fences"]))
}

#[test]
fn a_fence_resolves_every_containing_entry_narrowest_first() {
    let (_scratch, ws) = overlapping_attribution("envelope-fence-sources");
    let value = envelope(&ws, ".");
    let base = module_of(&value, "base");
    let section = section_at(base, 1, 4);
    let fence = fence_with(section, "> [!NOTE]");

    let sources = fence["sources"].as_array().expect("sources are a list");
    let shape: Vec<(Value, Value, Value)> = sources
        .iter()
        .map(|source| {
            (
                source["lines"].clone(),
                source["files"][0]["path"].clone(),
                source["note"].clone(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            (json!([4, 4]), json!("crates/base/src/whole.rs"), json!("the narrowest claim over the note")),
            (json!([1, 4]), json!("crates/base/src/api.rs"), json!("the greeting")),
            (json!([1, 4]), json!("crates/base/src/api.rs"), json!("the same span claimed twice")),
            (json!([1, 4]), json!("crates/base/src/whole.rs"), json!("the farewell beside it")),
            (json!([1, 9]), Value::Null, json!("the module law over everything")),
        ],
        "span ascending, then path, then start line, then note: {sources:?}"
    );

    let beyond: Vec<&Value> = sources
        .iter()
        .filter(|source| source["lines"] != section["lines"])
        .collect();
    assert_eq!(
        beyond.len(),
        2,
        "the narrower claim and the module law both live beyond the owning section: {beyond:?}"
    );
    assert_eq!(
        sources[0]["files"][0]["excerpt"],
        json!(BASE_WHOLE),
        "a source carries its files with their excerpts, exactly as section files do"
    );
    assert_eq!(
        sources[4]["files"].as_array().map(|files| files.len()),
        Some(0),
        "a law owns no file and still speaks: {}",
        sources[4]
    );
}

#[test]
fn fence_markdown_concatenated_in_order_equals_the_section_markdown() {
    let (_scratch, ws) = two_modules("envelope-fence-concat");
    let value = envelope(&ws, ".");
    let mut counted = 0usize;
    for module in value["modules"].as_array().expect("modules are a list") {
        for section in module["sections"].as_array().expect("sections are a list") {
            let fences = section["fences"].as_array().expect("fences are a list");
            let concatenated: Vec<&str> = fences
                .iter()
                .map(|fence| fence["markdown"].as_str().expect("a fence renders to a string"))
                .collect();
            assert_eq!(
                json!(concatenated.join("\n")),
                section["markdown"],
                "the section's markdown is its fences in order: {}",
                section["id"]
            );
            counted += fences.len();
        }
    }
    assert!(counted >= 2, "the fixture serves fences to compare, not an empty walk");
}

#[test]
fn an_example_fence_info_string_carries_its_lang_before_its_title() {
    let (_scratch, ws) = two_modules("envelope-info-string");
    let value = envelope(&ws, ".");
    let consumer = module_of(&value, "consumer");
    let section = section_at(consumer, 1, 5);
    let fence = fence_with(section, "napl status");
    assert!(
        fence["markdown"]
            .as_str()
            .expect("a fence renders to a string")
            .starts_with("```cli title=\"read the status\"\n"),
        "the declared lang leads the info string: {}",
        fence["markdown"]
    );
    assert!(
        section["markdown"].as_str().unwrap().contains("```cli title=\"read the status\"\n"),
        "and the section carries the same bytes: {}",
        section["markdown"]
    );
}

#[test]
fn a_working_tree_fence_resolves_against_the_working_tree_split_not_the_committed_one() {
    let (_scratch, ws) = anchored("envelope-working-tree-anchor");
    let committed = envelope(&ws, ".");
    let base = module_of(&committed, "anchored");
    assert_eq!(
        source_notes(fence_with(section_at(base, 5, 7), "> [!NOTE]")),
        vec![json!("the beta claim")],
        "committed, the fence at that physical range is the beta caveat"
    );

    write(&ws.join("crates/anchored/anchored.napl"), ANCHORED_MOVED);
    let working = working_tree_envelope(&ws, ".");
    let moved = module_of(&working, "anchored");
    assert_eq!(
        source_notes(fence_with(section_at(moved, 1, 4), "> [!NOTE]")),
        vec![json!("the alpha claim")],
        "in the working tree the same physical range holds the alpha caveat, and it \
         resolves against the split of the bytes it came from: {}",
        moved["sections"]
    );
}

#[test]
fn fence_sources_that_tie_on_span_path_start_and_note_still_order_totally() {
    let (_scratch, ws) = tied_attribution("envelope-total-order");
    let value = envelope(&ws, ".");
    let section = section_at(module_of(&value, "base"), 1, 4);
    let sources = fence_with(section, "> [!NOTE]")["sources"]
        .as_array()
        .expect("sources are a list")
        .clone();
    let ranges: Vec<Value> = sources.iter().map(|source| source["files"][0]["lines"].clone()).collect();
    assert_eq!(
        ranges,
        vec![json!([2, 2]), json!([1, 3])],
        "the completed key breaks the tie on the claimed file range's width: {sources:?}"
    );
}

#[test]
fn a_heading_shown_inside_a_preamble_code_block_is_not_the_module_title() {
    let (_scratch, ws) = quoted("envelope-preamble-title");
    let value = envelope(&ws, ".");
    let module = module_of(&value, "quoted");
    assert_eq!(module["title"], json!("The real title"), "{}", module["markdown"]);
    assert_eq!(module["description"], json!("The description paragraph."));
}

#[test]
fn an_example_name_carrying_a_double_quote_is_escaped_in_the_info_string() {
    let (_scratch, ws) = quoted("envelope-quoted-name");
    let value = envelope(&ws, ".");
    let section = section_at(module_of(&value, "quoted"), 1, 3);
    let fence = fence_with(section, "napl status");
    assert!(
        fence["markdown"]
            .as_str()
            .expect("a fence renders to a string")
            .starts_with("```cli title=\"the \\\"quoted\\\" name\"\n"),
        "the quote inside the name cannot end the info string early: {}",
        fence["markdown"]
    );
}

#[test]
fn a_file_ref_excerpt_is_the_committed_span_byte_for_byte() {
    let (_scratch, ws) = two_modules("envelope-excerpt");
    let value = envelope(&ws, ".");
    let base = module_of(&value, "base");
    let ranged = section_at(base, 1, 4);
    let file = &ranged["files"][0];
    assert_eq!(file["claim"], json!("range"));
    assert_eq!(
        file["excerpt"],
        json!("pub fn greet() -> &'static str {\n    \"hello\"\n"),
        "the excerpt is the claimed span of the committed blob"
    );
    let whole = section_at(base, 1, 9);
    let file = &whole["files"][0];
    assert_eq!(file["claim"], json!("whole"));
    assert_eq!(file["excerpt"], json!(BASE_WHOLE), "a whole claim serves the whole file");

    write(&ws.join("crates/base/src/whole.rs"), "pub fn farewell() { }\n");
    let drifted = envelope(&ws, ".");
    assert_eq!(
        section_at(module_of(&drifted, "base"), 1, 9)["files"][0]["excerpt"],
        json!(BASE_WHOLE),
        "the excerpt is the committed blob, never the working tree"
    );
}
