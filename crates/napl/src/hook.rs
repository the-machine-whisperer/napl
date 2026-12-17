#[cfg(feature = "proto-hook")]
use std::io::{Read as _, Write as _};
#[cfg(feature = "proto-hook")]
use std::path::{Path, PathBuf};

#[cfg(feature = "proto-hook")]
use serde_json::Value;

#[cfg(feature = "proto-hook")]
use crate::cli::CliResult;
use crate::cli::CommandSpec;
#[cfg(feature = "proto-hook")]
use crate::error::Result;
#[cfg(feature = "proto-hook")]
use crate::event_store::{clock, layout, normalize, record, writer};

#[cfg(feature = "proto-hook")]
pub const HARNESSES: [&str; 5] = ["claude-code", "codex", "cursor", "copilot", "generic"];
#[cfg(feature = "proto-hook")]
pub const MAX_PAYLOAD_BYTES: usize = 8 << 20;
#[cfg(feature = "proto-hook")]
const UNKNOWN_EVENT: &str = "unknown";
#[cfg(feature = "proto-hook")]
const FALLBACK_HARNESS: &str = "generic";

#[cfg(feature = "proto-hook")]
pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "hook",
        example: "napl hook claude-code prompt < payload.json",
        summary: "append one harness event to the local prompt event store and always allow",
        usage: "napl hook <harness> <event>",
        flags: &[],
        passthrough: true,
        run: run_hook,
    }]
}

#[cfg(not(feature = "proto-hook"))]
pub fn commands() -> &'static [CommandSpec] {
    &[]
}

#[cfg(feature = "proto-hook")]
pub(crate) fn run_hook(cwd: &Path, args: &[String]) -> Result<CliResult> {
    std::panic::set_hook(Box::new(|_| {}));
    let outcome = std::panic::catch_unwind(|| capture(cwd, args));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(message)) => note(&message),
        Err(_) => note("capture aborted by an internal error"),
    }
    Ok(CliResult {
        stdout: Vec::new(),
        exit_code: 0,
    })
}

#[cfg(feature = "proto-hook")]
fn note(message: &str) {
    let _ = writeln!(std::io::stderr(), "napl hook: {message}");
}

#[cfg(feature = "proto-hook")]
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

#[cfg(feature = "proto-hook")]
fn workspace_root(cwd: &Path) -> PathBuf {
    crate::workspace::find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf())
}

#[cfg(feature = "proto-hook")]
fn segments_for(cwd: &Path) -> std::result::Result<PathBuf, String> {
    let home = layout::data_home(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
        .ok_or("neither XDG_DATA_HOME nor HOME names an absolute data home")?;
    let id = layout::workspace_id(&workspace_root(cwd));
    Ok(layout::segments_dir(&layout::workspace_dir(&home, &id)))
}

#[cfg(feature = "proto-hook")]
fn capture(cwd: &Path, args: &[String]) -> std::result::Result<(), String> {
    let (harness, event) = invocation(args);
    let opened = segments_for(cwd).and_then(|dir| open_segment(&dir, harness, &event));
    let (payload, overflowed) = read_payload();
    let mut segment = opened?;
    record_payload(&mut segment, harness, &event, cwd, &payload, overflowed)
}

#[cfg(feature = "proto-hook")]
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

#[cfg(feature = "proto-hook")]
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

#[cfg(feature = "proto-hook")]
fn record_payload(
    segment: &mut writer::Segment,
    harness: &str,
    event: &str,
    cwd: &Path,
    payload: &[u8],
    overflowed: bool,
) -> std::result::Result<(), String> {
    let id = segment.next_id();
    let at = clock::rfc3339(clock::now_millis());
    let appended = if overflowed {
        let detail = format!("the payload exceeds {MAX_PAYLOAD_BYTES} bytes");
        segment.append(&record::gap(&id, "payload-too-large", &detail, &at))
    } else {
        match serde_json::from_slice::<Value>(payload) {
            Ok(Value::Object(fields)) => {
                let normalized =
                    normalize::normalize(harness, event, &fields, &cwd.to_string_lossy(), &at);
                segment.append(&record::event(&id, normalized))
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
    appended.map_err(|error| format!("cannot append the event record: {error}"))
}

#[cfg(all(test, feature = "proto-hook"))]
mod tests {
    use std::fs;

    use super::*;
    use crate::event_store::reader::scan;
    use crate::event_store::test_support::scratch;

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

    #[test]
    fn the_command_table_registers_exactly_hook_with_an_open_grammar() {
        let table = commands();
        assert_eq!(table.len(), 1);
        assert_eq!(table[0].name, "hook");
        assert!(table[0].passthrough);
    }
}
