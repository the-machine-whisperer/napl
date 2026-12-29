use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::canon::canonical_bytes;
use crate::cli::CliResult;
use crate::cli::CommandSpec;
use crate::digest;
use crate::error::Result;
use crate::event_store::links::{self, REMINDER_MARKER};
use crate::event_store::origin::HARNESS_ORIGIN;
use crate::event_store::{
    checkouts, clock, gate, indexer, layout, normalize, record, retention, snapshot, usable, writer,
};
use crate::proposals;
use crate::requires::{self, Pin};

pub const HARNESSES: [&str; 5] = ["claude-code", "codex", "cursor", "copilot", "generic"];
pub const MAX_PAYLOAD_BYTES: usize = 8 << 20;
const UNKNOWN_EVENT: &str = "unknown";
const FALLBACK_HARNESS: &str = "generic";
const SESSION_START: &str = "session-start";
const SUBAGENT_START: &str = links::DELEGATION_EVENT;
const PROMPT: &str = links::PROMPT_EVENT;
const STOP: &str = links::STOP_EVENT;
const PRE_TOOL: &str = "pre-tool";
const SESSION_END: &str = "session-end";
const HARNESS_PROMPT_REASON: &str = "harness-generated prompt";
const TRANSIENT: &str = "transient";
const RESPONSE_GAP: &str = "hook-response-failed";
const REMINDED_IDS: usize = 20;
const UNKNOWN_SESSION: &str = "unknown";
const WARNING_DETAIL_CHARS: usize = 240;

struct Captured {
    id: String,
    event: Value,
    payload: Map<String, Value>,
}

#[derive(Default)]
struct Followed {
    held: Vec<snapshot::Held>,
    prompts: Option<Vec<String>>,
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Allow,
    Inject(String),
    Block(String),
    Warn(String),
}

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "hook",
        example: "napl hook claude-code prompt < payload.json",
        summary: "record one harness event locally and answer the harness with napl's context or reminder",
        usage: "napl hook <harness> <event>",
        flags: &[],
        passthrough: true,
        run: run_hook,
    }]
}

pub(crate) fn run_hook(cwd: &Path, args: &[String]) -> Result<CliResult> {
    std::panic::set_hook(Box::new(|_| {}));
    let outcome = std::panic::catch_unwind(|| capture(cwd, args));
    let stdout = match outcome {
        Ok(Ok(stdout)) => stdout,
        Ok(Err(message)) => {
            note(&message);
            Vec::new()
        }
        Err(_) => {
            note("capture aborted by an internal error");
            Vec::new()
        }
    };
    Ok(CliResult {
        stdout,
        exit_code: 0,
    })
}

fn note(message: &str) {
    let _ = writeln!(std::io::stderr(), "napl hook: {message}");
}

pub fn invocation(args: &[String]) -> (&'static str, String) {
    let mut words = args
        .iter()
        .skip_while(|word| word.as_str() != "hook")
        .skip(1);
    let harness = words
        .next()
        .and_then(|name| HARNESSES.iter().copied().find(|known| known == name))
        .unwrap_or(FALLBACK_HARNESS);
    let event = words
        .next()
        .cloned()
        .unwrap_or_else(|| UNKNOWN_EVENT.to_string());
    (harness, event)
}

fn home() -> Option<OsString> {
    std::env::var_os("HOME")
}

pub(crate) fn data_base(home: Option<OsString>) -> Option<OsString> {
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
    } else {
        home
    }
}

pub(crate) fn data_home() -> Option<PathBuf> {
    layout::data_home(std::env::var_os("XDG_DATA_HOME"), data_base(home()))
}

fn segments_for(root: &Path) -> std::result::Result<PathBuf, String> {
    links::data_dir(root)
        .map(|dir| layout::segments_dir(&dir))
        .map_err(|error| error.to_string())
}

fn capture(cwd: &Path, args: &[String]) -> std::result::Result<Vec<u8>, String> {
    let (harness, event) = invocation(args);
    let workspace = crate::workspace::find_workspace_root(cwd);
    let store_root = workspace.as_deref().unwrap_or(cwd);
    let opened = usable::check(store_root)
        .map_err(|error| error.to_string())
        .and_then(|()| segments_for(store_root))
        .and_then(|dir| open_segment(&dir, harness, &event));
    let (payload, overflowed) = read_payload();
    let recorded = opened.and_then(|mut segment| {
        record_payload(&mut segment, harness, &event, cwd, &payload, overflowed)
            .map(|captured| (segment, captured))
    });
    let (mut segment, captured) = match recorded {
        Ok(recorded) => recorded,
        Err(message) => {
            note(&message);
            return Ok(workspace.map_or_else(Vec::new, |_| unrecorded(harness, &event, &message)));
        }
    };
    let followed = match (&captured, &workspace) {
        (Some(captured), Some(root)) => follow_files(&mut segment, root, &event, captured),
        _ => Followed::default(),
    };
    if matches!(event.as_str(), SESSION_START | SESSION_END) {
        maintain(store_root, workspace.as_deref(), &event);
    }
    let (Some(captured), Some(root)) = (captured, workspace) else {
        return Ok(Vec::new());
    };
    let reply = answer(
        &mut segment,
        &root,
        harness,
        &event,
        &captured,
        followed.prompts.as_deref(),
    );
    finish_files(&event, &captured, &reply, &followed.held);
    Ok(render(harness, &event, &reply))
}

fn unrecorded(harness: &str, event: &str, detail: &str) -> Vec<u8> {
    let subject = match event {
        SESSION_START | SUBAGENT_START => "napl is not recording prompts here",
        PROMPT => "napl did not record this prompt",
        STOP => "napl did not record this turn",
        _ => return Vec::new(),
    };
    let detail = digest::inline(detail, WARNING_DETAIL_CHARS);
    let message = format!("{subject}: its local event store cannot be written ({detail}). Tell the person. Until the data directory is writable napl records nothing, so what is asked and changed now is in no list; `napl doctor` reports the store.");
    render(harness, event, &Reply::Warn(message))
}

fn follow_files(
    segment: &mut writer::Segment,
    root: &Path,
    event: &str,
    captured: &Captured,
) -> Followed {
    let prompted = event == PROMPT;
    let reminder = prompted && text(&captured.event, "prompt").starts_with(REMINDER_MARKER);
    if reminder || !(prompted || matches!(event, STOP | SESSION_END)) {
        return Followed::default();
    }
    let session = text(&captured.event, "session");
    let mut prompts = None;
    let followed = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let data = links::data_dir(root)?;
        let root = links::canonical(root);
        if prompted {
            snapshot::begin(segment, &data, &root, session, &captured.id, &mut prompts)
                .map(|()| Vec::new())
        } else {
            snapshot::settle(segment, &data, &root, session)
        }
    }));
    let failure = match followed {
        Ok(Ok(held)) => return Followed { held, prompts },
        Ok(Err(error)) => error.to_string(),
        Err(_) => "comparing the files aborted on an internal error".to_string(),
    };
    note(&failure);
    if let Err(error) = links::record_gap(root, snapshot::FAILED_GAP, &failure) {
        note(&format!("cannot record the capture gap: {error}"));
    }
    Followed {
        held: Vec::new(),
        prompts,
    }
}

fn finish_files(event: &str, captured: &Captured, reply: &Reply, held: &[snapshot::Held]) {
    if text(&captured.event, "session") == UNKNOWN_SESSION {
        return;
    }
    let working = captured
        .payload
        .get("background_tasks")
        .and_then(Value::as_array)
        .is_some_and(|tasks| !tasks.is_empty());
    if event == STOP && (working || matches!(reply, Reply::Block(_))) {
        snapshot::keep(held);
    } else {
        snapshot::close(held);
    }
}

fn maintain(store_root: &Path, workspace: Option<&Path>, event: &str) {
    let Ok(data) = links::data_dir(store_root) else {
        return;
    };
    let checkouts = if event == SESSION_START {
        checkouts::arrive(workspace)
    } else {
        workspace.map_or(Ok(()), checkouts::register)
    };
    if let Err(error) = checkouts {
        note(&format!(
            "cannot bring in what waits in other checkouts: {error}"
        ));
    }
    let now = clock::now_millis();
    let days = workspace.map_or(retention::DEFAULT_DAYS, retention::days);
    indexer::sweep(&layout::segments_dir(&data), now, days);
    snapshot::sweep(&data, now, retention::millis(days));
    indexer::compact(&data, now);
    if let Some(root) = workspace {
        proposals::expire_drafts(root, now);
    }
}

fn open_segment(
    dir: &Path,
    harness: &str,
    event: &str,
) -> std::result::Result<writer::Segment, String> {
    let mut segment = writer::create(dir, &std::process::id().to_string())
        .map_err(|error| format!("cannot create a segment in {}: {error}", dir.display()))?;
    let id = segment.next_id();
    let at = clock::rfc3339(clock::now_millis());
    let writer_name = std::process::id().to_string();
    segment
        .append(&record::started(&id, harness, event, &at, &writer_name))
        .map_err(|error| format!("cannot append the started record: {error}"))?;
    Ok(segment)
}

fn read_payload() -> (Vec<u8>, bool) {
    let mut stdin = std::io::stdin().lock();
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return (Vec::new(), false);
    }
    let mut buffer = Vec::new();
    let _ = (&mut stdin)
        .take(u64::try_from(MAX_PAYLOAD_BYTES).unwrap_or(u64::MAX))
        .read_to_end(&mut buffer);
    let surplus = std::io::copy(&mut stdin, &mut std::io::sink()).unwrap_or(0);
    (buffer, surplus > 0)
}

fn record_payload(
    segment: &mut writer::Segment,
    harness: &str,
    event: &str,
    cwd: &Path,
    payload: &[u8],
    overflowed: bool,
) -> std::result::Result<Option<Captured>, String> {
    let id = segment.next_id();
    let at = clock::rfc3339(clock::now_millis());
    let mut captured = None;
    let appended = if overflowed {
        let detail = format!("the payload exceeds {MAX_PAYLOAD_BYTES} bytes");
        segment.append(&record::gap(&id, "payload-too-large", &detail, &at))
    } else {
        match serde_json::from_slice::<Value>(payload) {
            Ok(Value::Object(fields)) => {
                let normalized =
                    normalize::normalize(harness, event, &fields, &cwd.to_string_lossy(), &at);
                let appended = segment
                    .append(&record::event(&id, normalized.clone()))
                    .and_then(|()| dispose_harness_prompt(segment, &id, &normalized, &at));
                captured = Some(Captured {
                    id: id.clone(),
                    event: normalized,
                    payload: fields,
                });
                appended
            }
            Ok(_) => segment.append(&record::gap(
                &id,
                "payload-not-object",
                "the payload is valid json but not an object",
                &at,
            )),
            Err(error) => {
                let detail = format!("{} bytes: {error}", payload.len());
                segment.append(&record::gap(&id, "malformed-payload", &detail, &at))
            }
        }
    };
    appended.map_err(|error| format!("cannot append the event record: {error}"))?;
    Ok(captured)
}

fn harness_generated(event: &Value) -> bool {
    text(event, "origin") == HARNESS_ORIGIN
}

fn dispose_harness_prompt(
    segment: &mut writer::Segment,
    event_id: &str,
    event: &Value,
    at: &str,
) -> std::io::Result<()> {
    if !harness_generated(event) {
        return Ok(());
    }
    let id = segment.next_id();
    let mut disposition = record::disposition(&id, event_id, TRANSIENT, None, at);
    disposition["reason"] = json!(HARNESS_PROMPT_REASON);
    segment.append(&disposition)
}

fn answer(
    segment: &mut writer::Segment,
    root: &Path,
    harness: &str,
    event: &str,
    captured: &Captured,
    prompts: Option<&[String]>,
) -> Reply {
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
        reply_to(segment, root, harness, event, captured, prompts)
    }));
    let failure = match outcome {
        Ok(Ok(reply)) => return reply,
        Ok(Err(message)) => message,
        Err(_) => "the response aborted on an internal error".to_string(),
    };
    note(&failure);
    if let Err(error) = links::record_gap(root, RESPONSE_GAP, &failure) {
        note(&format!("cannot record the capture gap: {error}"));
    }
    Reply::Allow
}

fn can_inject(harness: &str, event: &str) -> bool {
    match harness {
        "claude-code" | "codex" => matches!(event, SESSION_START | SUBAGENT_START | PROMPT),
        "copilot" => matches!(event, SESSION_START | SUBAGENT_START),
        "cursor" => event == SESSION_START,
        _ => false,
    }
}

fn can_block(harness: &str) -> bool {
    harness != FALLBACK_HARNESS
}

fn skewed(root: &Path, event: &str) -> std::result::Result<bool, String> {
    let pin = requires::check(root);
    let detail = match &pin {
        Pin::Absent | Pin::Ok => return Ok(false),
        Pin::Behind { .. } => requires::refusal_detail(&pin).unwrap_or_default(),
        Pin::Mismatch { range, installed } => {
            format!("the workspace requires napl {range}, {installed} is installed")
        }
        Pin::Invalid(problem) => format!("the version pin does not read: {problem}"),
    };
    if matches!(event, SESSION_START | PROMPT) {
        links::record_gap(root, requires::SKEW_REASON, &detail)
            .map_err(|error| format!("cannot record the version gap: {error}"))?;
    }
    Ok(!matches!(pin, Pin::Behind { .. }))
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn digest_of(root: &Path, delegated: bool) -> std::result::Result<Reply, String> {
    let open = links::recent_undispositioned(root)
        .map_err(|error| format!("cannot read the event store: {error}"))?;
    Ok(Reply::Inject(digest::state_digest(root, &open, delegated)))
}

fn reply_to(
    segment: &mut writer::Segment,
    root: &Path,
    harness: &str,
    event: &str,
    captured: &Captured,
    prompts: Option<&[String]>,
) -> std::result::Result<Reply, String> {
    let injects = can_inject(harness, event);
    let stops = event == STOP && can_block(harness);
    let gates = event == PRE_TOOL && can_block(harness);
    if skewed(root, event)? || !(injects || stops || gates) {
        return Ok(Reply::Allow);
    }
    match event {
        SESSION_START => digest_of(root, false),
        SUBAGENT_START => digest_of(root, true),
        PROMPT => {
            let prompt = text(&captured.event, "prompt");
            if prompt.starts_with(REMINDER_MARKER) || harness_generated(&captured.event) {
                return Ok(Reply::Allow);
            }
            let cwd = PathBuf::from(text(&captured.event, "cwd"));
            Ok(Reply::Inject(digest::prompt_context(
                root,
                &cwd,
                &captured.id,
                prompt,
                prompts,
            )))
        }
        STOP => stop_reply(segment, root, harness, captured),
        PRE_TOOL => gate_reply(harness, captured),
        _ => Ok(Reply::Allow),
    }
}

fn gate_reply(harness: &str, captured: &Captured) -> std::result::Result<Reply, String> {
    let home = home().map(PathBuf::from);
    let refusal = gate::refusal(&gate::Call {
        harness,
        session: text(&captured.event, "session"),
        cwd: text(&captured.event, "cwd"),
        payload: &captured.payload,
        home: home.as_deref(),
    })
    .map_err(|error| format!("cannot check the commit gate: {error}"))?;
    Ok(refusal.map_or(Reply::Allow, Reply::Block))
}

fn already_continued(harness: &str, payload: &Map<String, Value>) -> bool {
    let flagged = payload.get("stop_hook_active") == Some(&json!(true));
    let looped = payload
        .get("loop_count")
        .and_then(Value::as_u64)
        .is_some_and(|count| count > 0);
    let interrupted = harness == "cursor"
        && payload
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status != "completed");
    flagged || looped || interrupted
}

fn reminder_text(events: &[String]) -> String {
    let newest = &events[events.len().saturating_sub(REMINDED_IDS)..];
    let quoted: Vec<String> = newest.iter().map(|id| format!("\"{id}\"")).collect();
    format!(
        "{REMINDER_MARKER} {} prompt event(s) of this turn have no disposition. Call napl_propose once with promptEventIds [{}] and a disposition: amended (with module and ops, changing or removing the sentence it replaces), no-spec-change, or transient, deferred, abandoned (each with a reason). Then finish. This reminder is sent once.",
        events.len(),
        quoted.join(", ")
    )
}

fn stop_reply(
    segment: &mut writer::Segment,
    root: &Path,
    harness: &str,
    captured: &Captured,
) -> std::result::Result<Reply, String> {
    if already_continued(harness, &captured.payload) {
        return Ok(Reply::Allow);
    }
    let session = text(&captured.event, "session");
    let turn = captured.event.get("turn").and_then(Value::as_str);
    let pending = links::pending_at_stop(root, session, turn, &captured.id)
        .map_err(|error| format!("cannot read the event store: {error}"))?;
    if pending.is_empty() {
        return Ok(Reply::Allow);
    }
    let id = segment.next_id();
    let at = clock::rfc3339(clock::now_millis());
    segment
        .append(&record::reminder(&id, session, turn, &pending, &at))
        .map_err(|error| format!("cannot record the reminder, so it is not sent: {error}"))?;
    Ok(Reply::Block(reminder_text(&pending)))
}

fn event_name(event: &str) -> &'static str {
    match event {
        SESSION_START => "SessionStart",
        SUBAGENT_START => "SubagentStart",
        _ => "UserPromptSubmit",
    }
}

fn render(harness: &str, event: &str, reply: &Reply) -> Vec<u8> {
    let body = match (reply, harness) {
        (Reply::Allow, _) => return Vec::new(),
        (Reply::Inject(context), "claude-code" | "codex") => json!({
            "hookSpecificOutput": {
                "hookEventName": event_name(event),
                "additionalContext": context,
            }
        }),
        (Reply::Inject(context), "cursor") => json!({"additional_context": context}),
        (Reply::Inject(context), _) => json!({"additionalContext": context}),
        (Reply::Block(reason), "cursor") if event == PRE_TOOL => {
            json!({"permission": "deny", "user_message": reason, "agent_message": reason})
        }
        (Reply::Block(reason), "copilot") if event == PRE_TOOL => {
            json!({"permissionDecision": "deny", "permissionDecisionReason": reason})
        }
        (Reply::Block(reason), _) if event == PRE_TOOL => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        }),
        (Reply::Block(reason), "cursor") => json!({"followup_message": reason}),
        (Reply::Block(reason), _) => json!({"decision": "block", "reason": reason}),
        (Reply::Warn(message), "claude-code" | "codex") if event == STOP => {
            json!({"systemMessage": message})
        }
        (Reply::Warn(message), "claude-code" | "codex") => json!({
            "hookSpecificOutput": {
                "hookEventName": event_name(event),
                "additionalContext": message,
            },
            "systemMessage": message,
        }),
        (Reply::Warn(message), "cursor") if event == SESSION_START => {
            json!({"additional_context": message})
        }
        (Reply::Warn(message), "copilot") if can_inject(harness, event) => {
            json!({"additionalContext": message})
        }
        (Reply::Warn(_), _) => return Vec::new(),
    };
    canonical_bytes(&body)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::event_store::reader::scan;
    use crate::event_store::test_support::scratch;

    fn contract_fixtures() -> Vec<(String, bool, Value)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/contracts/I-04");
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let valid = name.starts_with("valid-");
                assert!(valid || name.starts_with("invalid-"), "{name}");
                (
                    name,
                    valid,
                    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn i04_replies_render_as_the_contract_fixtures_say() {
        let found = contract_fixtures();
        for wanted in [true, false] {
            assert!(
                found
                    .iter()
                    .filter(|(_, valid, _)| *valid == wanted)
                    .count()
                    >= 5
            );
        }
        for (name, valid, fixture) in found {
            let harness = fixture["harness"].as_str().unwrap();
            let event = fixture["event"].as_str().unwrap();
            let said = |key: &str| fixture["reply"][key].as_str().map(str::to_string);
            let reply = match (said("inject"), said("block")) {
                (Some(context), _) => Reply::Inject(context),
                (None, Some(reason)) => Reply::Block(reason),
                _ => Reply::Allow,
            };
            let permitted = match reply {
                Reply::Allow => true,
                Reply::Inject(_) => can_inject(harness, event),
                Reply::Block(_) => matches!(event, STOP | PRE_TOOL) && can_block(harness),
                Reply::Warn(_) => false,
            };
            let expected = match &fixture["output"] {
                Value::Null => Vec::new(),
                output => canonical_bytes(output),
            };
            let conforms = permitted && render(harness, event, &reply) == expected;
            assert_eq!(conforms, valid, "{name}");
        }
    }

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn written(label: &str, payload: &[u8], overflowed: bool) -> Vec<(String, Value)> {
        let dir = scratch(label).join("segments");
        let mut segment = open_segment(&dir, "codex", "prompt").unwrap();
        record_payload(
            &mut segment,
            "codex",
            "prompt",
            Path::new("/w"),
            payload,
            overflowed,
        )
        .unwrap();
        let scanned = scan(&dir).unwrap();
        assert!(scanned.gaps.is_empty(), "{:?}", scanned.gaps);
        scanned
            .records
            .into_iter()
            .map(|record| {
                (
                    record.value["kind"].as_str().unwrap().to_string(),
                    record.value,
                )
            })
            .collect()
    }

    #[test]
    fn the_harness_and_event_follow_the_verb_word() {
        assert_eq!(
            invocation(&words(&["hook", "codex", "stop"])),
            ("codex", "stop".to_string())
        );
        assert_eq!(
            invocation(&words(&["--workspace", "/w", "hook", "cursor", "pre-tool"])),
            ("cursor", "pre-tool".to_string())
        );
    }

    #[test]
    fn an_unknown_harness_and_a_missing_event_fall_back() {
        assert_eq!(invocation(&words(&["hook", "vim", "stop"])).0, "generic");
        assert_eq!(
            invocation(&words(&["hook", "codex"])),
            ("codex", "unknown".to_string())
        );
        assert_eq!(
            invocation(&words(&["hook"])),
            ("generic", "unknown".to_string())
        );
        assert_eq!(invocation(&[]), ("generic", "unknown".to_string()));
    }

    #[test]
    fn a_good_payload_is_a_started_record_then_a_normalized_event() {
        let records = written(
            "hook-good",
            br#"{"session_id":"s1","cwd":"/p","prompt":"Add a retry"}"#,
            false,
        );
        let kinds: Vec<&str> = records.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(kinds, vec!["started", "event"]);
        assert_eq!(records[1].1["event"]["prompt"], "Add a retry");
        assert_eq!(records[1].1["event"]["session"], "s1");
    }

    #[test]
    fn a_malformed_payload_leaves_a_capture_gap() {
        let records = written("hook-malformed", b"{\"prompt\":\"cut", false);
        assert_eq!(records[1].1["kind"], "gap");
        assert_eq!(records[1].1["reason"], "malformed-payload");
    }

    #[test]
    fn an_empty_payload_and_a_non_object_payload_leave_gaps() {
        assert_eq!(
            written("hook-empty", b"", false)[1].1["reason"],
            "malformed-payload"
        );
        assert_eq!(
            written("hook-array", b"[1,2]", false)[1].1["reason"],
            "payload-not-object"
        );
    }

    #[test]
    fn an_overflowing_payload_leaves_a_gap_and_never_the_bytes() {
        let records = written("hook-overflow", b"{\"prompt\":\"x\"}", true);
        assert_eq!(records[1].1["reason"], "payload-too-large");
    }

    #[test]
    fn a_one_mebibyte_prompt_is_stored_whole() {
        let prompt = "napl ".repeat(1 << 18);
        let payload =
            serde_json::to_vec(&serde_json::json!({"session_id": "s", "prompt": prompt})).unwrap();
        let records = written("hook-one-mebibyte", &payload, false);
        assert_eq!(
            records[1].1["event"]["prompt"].as_str().unwrap().len(),
            prompt.len()
        );
    }

    #[test]
    fn an_unwritable_store_is_an_error_the_caller_swallows() {
        let root = scratch("hook-blocked");
        let blocked = root.join("file");
        fs::write(&blocked, b"x").unwrap();
        assert!(open_segment(&blocked.join("segments"), "codex", "prompt").is_err());
    }

    fn rendered(harness: &str, event: &str, reply: Reply) -> Value {
        serde_json::from_slice(&render(harness, event, &reply)).unwrap()
    }

    #[test]
    fn each_harness_renders_in_its_own_shape_and_the_generic_one_only_allows() {
        let inject = || Reply::Inject("c".to_string());
        for harness in ["claude-code", "codex"] {
            assert_eq!(
                rendered(harness, "prompt", inject()),
                json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": "c"}})
            );
            assert_eq!(
                rendered(harness, "stop", Reply::Block("r".to_string())),
                json!({"decision": "block", "reason": "r"})
            );
        }
        assert_eq!(
            rendered("cursor", "session-start", inject()),
            json!({"additional_context": "c"})
        );
        assert_eq!(
            rendered("cursor", "stop", Reply::Block("r".to_string())),
            json!({"followup_message": "r"})
        );
        assert_eq!(
            rendered("copilot", "subagent-start", inject()),
            json!({"additionalContext": "c"})
        );
        assert!(!can_inject("cursor", "prompt") && !can_inject("copilot", "prompt"));
        assert!(!can_inject("generic", "session-start") && !can_block("generic"));
        assert!(render("codex", "stop", &Reply::Allow).is_empty());
    }

    #[test]
    fn a_continued_looping_or_interrupted_stop_is_never_blocked() {
        let payload = |value: Value| value.as_object().unwrap().clone();
        assert!(already_continued(
            "codex",
            &payload(json!({"stop_hook_active": true}))
        ));
        assert!(already_continued(
            "cursor",
            &payload(json!({"loop_count": 1}))
        ));
        assert!(already_continued(
            "cursor",
            &payload(json!({"status": "aborted"}))
        ));
        assert!(!already_continued(
            "cursor",
            &payload(json!({"status": "completed", "loop_count": 0}))
        ));
        assert!(!already_continued(
            "copilot",
            &payload(json!({"stop_hook_active": false}))
        ));
    }

    #[test]
    fn the_command_table_registers_exactly_hook_with_an_open_grammar() {
        let table = commands();
        assert_eq!(table.len(), 1);
        assert_eq!(table[0].name, "hook");
        assert!(table[0].passthrough);
    }
}
