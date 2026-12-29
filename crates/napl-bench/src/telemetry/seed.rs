use super::golden::{CANARY, PROJECT};
use crate::mcp::client::{Server, LEGACY, MODERN};
use crate::sandbox::Sandbox;
use crate::store::Rng;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEVELOPERS: [&str; 2] = ["dev-one@bench.invalid", "dev-two@bench.invalid"];
pub const PLACES: [&str; 25] = [
    "prompt",
    "session",
    "turn",
    "cwd",
    "transcript",
    "model",
    "toolname",
    "toolinput",
    "toolresponse",
    "agent",
    "endreason",
    "harness",
    "eventname",
    "malformed",
    "reason",
    "rationale",
    "sentence",
    "unknownmodule",
    "module",
    "question",
    "summary",
    "client",
    "revision",
    "decision",
    "remote",
];

const HARNESSES: [&str; 5] = ["claude-code", "codex", "cursor", "copilot", "generic"];
const EXTRAS: usize = 9;
const DISPOSED: usize = 60;
const DECISIONS: usize = 24;
const WORKERS: usize = 8;
const MODULE: &str = "zqcanary_module";

pub struct Seeder<'a> {
    pub sandbox: &'a Sandbox,
    pub bin: &'a Path,
    pub workspace: PathBuf,
    pub seed: u64,
}

#[derive(Default)]
pub struct Sent {
    pub hook_runs: usize,
    pub events: Vec<String>,
}

fn canary(place: &str, index: usize) -> String {
    format!("{CANARY}-{place}-{index}")
}

fn must(sandbox: &Sandbox, bin: &Path, args: &[&str], cwd: &Path) -> Result<Value, String> {
    let ran = sandbox.run(bin, args, cwd, b"")?;
    if ran.code == Some(0) {
        Ok(ran.json())
    } else {
        Err(ran.failure(&format!("napl {}", args.join(" "))))
    }
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(path, text).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

impl Seeder<'_> {
    pub fn prepare(&self) -> Result<(), String> {
        let ws = &self.workspace;
        write(
            &ws.join(MODULE).join(format!("{MODULE}.napl")),
            &format!(
                "---\nmodule: {MODULE}\ntargets: [rust]\n---\n# {}\n\n## Rules\n\nThe {} holds.\n",
                canary("module", 0),
                canary("module", 1)
            ),
        )?;
        write(
            &ws.join(MODULE).join("src").join(format!("{MODULE}.rs")),
            &format!("pub const NOTE: &str = \"{}\";\n", canary("module", 2)),
        )?;
        fs::create_dir_all(ws.join(".napl")).map_err(|error| error.to_string())?;
        must(self.sandbox, self.bin, &["init"], ws)?;
        must(
            self.sandbox,
            self.bin,
            &["config", "principal", DEVELOPERS[0]],
            ws,
        )?;
        let remote =
            json!({"project": PROJECT, "url": canary("remote", 0), "note": canary("remote", 1)});
        write(&ws.join(".napl").join("remote.json"), &remote.to_string())
    }

    fn payload(&self, index: usize) -> Value {
        json!({
            "session_id": canary("session", index),
            "prompt_id": canary("turn", index),
            "cwd": self.workspace.join(canary("cwd", index)).to_string_lossy(),
            "transcript_path": format!("/nowhere/{}", canary("transcript", index)),
            "model": canary("model", index),
        })
    }

    fn hook(&self, harness: &str, event: &str, input: &[u8]) -> Result<String, String> {
        let ran = self
            .sandbox
            .run(self.bin, &["hook", harness, event], &self.workspace, input)?;
        if ran.code != Some(0) {
            return Err(ran.failure(&format!("napl hook {harness} {event}")));
        }
        Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
    }

    fn extra(&self, index: usize, which: usize) -> (String, String, Vec<u8>) {
        let mut body = self.payload(index);
        let file = self.workspace.join(MODULE).join(canary("toolinput", index));
        let tool = json!({
            "file_path": file.to_string_lossy(),
            "content": canary("toolinput", index),
            "command": canary("toolinput", index),
        });
        let mut harness = HARNESSES[index % HARNESSES.len()].to_string();
        let mut event = match which {
            0 => "session-start",
            1 => "pre-tool",
            2 => "post-tool",
            3 => "stop",
            4 => "session-end",
            5 => "subagent-start",
            _ => "post-tool",
        }
        .to_string();
        match which {
            0 => body["source"] = json!(canary("endreason", index)),
            1 | 2 => {
                body["tool_name"] = json!(if index.is_multiple_of(2) {
                    "Write".to_string()
                } else {
                    canary("toolname", index)
                });
                body["tool_input"] = tool;
                body["tool_response"] = json!(canary("toolresponse", index));
            }
            4 => body["reason"] = json!(canary("endreason", index)),
            5 => {
                body["agent_id"] = json!(canary("agent", index));
                body["agent_type"] = json!(canary("agent", index));
                body["prompt"] = json!(canary("agent", index));
            }
            6 => {
                harness = canary("harness", index);
                event = canary("eventname", index);
                body["prompt"] = json!(canary("eventname", index));
            }
            _ => {}
        }
        let input = match which {
            7 => format!("{{{}", canary("malformed", index)).into_bytes(),
            8 => json!([canary("malformed", index)]).to_string().into_bytes(),
            _ => body.to_string().into_bytes(),
        };
        (harness, event, input)
    }

    fn session(&self, index: usize, sent: &mut Sent) -> Result<(), String> {
        let harness = HARNESSES[index % HARNESSES.len()];
        let mut body = self.payload(index);
        body["prompt"] = json!(format!("Please change {}", canary("prompt", index)));
        let reply = self.hook(harness, "prompt", body.to_string().as_bytes())?;
        if let Some((_, rest)) = reply.split_once("this prompt is event ") {
            sent.events.push(
                rest.chars()
                    .take_while(char::is_ascii_alphanumeric)
                    .collect(),
            );
        }
        let which = Rng::stream(self.seed, index as u64 + 1).below(EXTRAS);
        let (harness, event, input) = self.extra(index, which);
        self.hook(&harness, &event, &input)?;
        sent.hook_runs += 2;
        Ok(())
    }

    pub fn sessions(&self, count: usize) -> Result<Sent, String> {
        let next = AtomicUsize::new(0);
        let work = || {
            let mut sent = Sent::default();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
                    return Ok::<Sent, String>(sent);
                }
                self.session(index, &mut sent)?;
            }
        };
        let results: Vec<Result<Sent, String>> = thread::scope(|scope| {
            let workers: Vec<_> = (0..WORKERS).map(|_| scope.spawn(work)).collect();
            workers
                .into_iter()
                .map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|_| Err("a session worker died".to_string()))
                })
                .collect()
        });
        let mut all = Sent::default();
        for result in results {
            let sent = result?;
            all.hook_runs += sent.hook_runs;
            all.events.extend(sent.events);
        }
        all.events.sort();
        Ok(all)
    }

    fn server(&self) -> Result<Server, String> {
        Server::start(self.sandbox.command(self.bin, &["mcp"], &self.workspace))
    }

    pub fn agent_work(&self, events: &[String]) -> Result<(), String> {
        let timeout = Duration::from_secs(60);
        let mut legacy = self.server()?;
        legacy.initialize(LEGACY, &canary("client", 0))?;
        for (index, event) in events.iter().take(DISPOSED).enumerate() {
            let ids = json!([event]);
            let arguments = match index % 6 {
                0 => {
                    json!({"promptEventIds": ids, "disposition": "transient", "reason": canary("reason", index)})
                }
                1 => {
                    json!({"promptEventIds": ids, "disposition": "deferred", "reason": canary("reason", index)})
                }
                2 => {
                    json!({"promptEventIds": ids, "disposition": "abandoned", "reason": canary("reason", index)})
                }
                3 => {
                    json!({"promptEventIds": ids, "disposition": "no-spec-change", "reason": canary("reason", index)})
                }
                4 => {
                    json!({"promptEventIds": ids, "disposition": "amended", "module": canary("unknownmodule", index),
                    "ops": [{"op": "add-sentence", "section": "rules", "text": canary("sentence", index)}],
                    "rationale": canary("rationale", index)})
                }
                _ => json!({"promptEventIds": ids, "disposition": "amended", "module": MODULE,
                    "ops": [{"op": "add-sentence", "section": "rules", "text": format!("The {} is kept.", canary("sentence", index))}],
                    "rationale": canary("rationale", index)}),
            };
            legacy.call("napl_propose", arguments, timeout)?;
        }
        let event = events.first().ok_or("no prompt hook named an event")?;
        legacy.call(
            "napl_note_decision",
            json!({"kind": "question", "question": canary("question", 0), "answerPromptEventId": event, "summary": canary("summary", 0)}),
            timeout,
        )?;
        legacy.close();
        let mut modern = self.server()?;
        modern.request(
            "tools/list",
            json!({"_meta": {
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {"name": canary("client", 1), "version": "1"},
            }}),
            timeout,
        )?;
        modern.close();
        let mut unknown = self.server()?;
        unknown.initialize(&canary("revision", 0), &canary("client", 2))?;
        unknown.close();
        Ok(())
    }

    fn local_area(&self) -> Result<PathBuf, String> {
        let base = self
            .sandbox
            .home
            .join("data")
            .join("napl")
            .join("workspaces");
        fs::read_dir(&base)
            .map_err(|error| format!("cannot read {}: {error}", base.display()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.join("segments").is_dir())
            .ok_or_else(|| "napl wrote no local workspace data".to_string())
    }

    pub fn decisions(&self) -> Result<usize, String> {
        let dir = self.local_area()?.join("decisions");
        let mut rng = Rng::stream(self.seed, 0);
        let at = rfc3339_now();
        for index in 0..DECISIONS {
            let outcome = match index % 4 {
                0 => "approved".to_string(),
                1 => "edited".to_string(),
                2 => "rejected".to_string(),
                _ => canary("decision", index),
            };
            let decision = json!({
                "v": 1,
                "subject": {"kind": "proposal", "id": canary("decision", index)},
                "outcome": outcome,
                "principal": DEVELOPERS[index % DEVELOPERS.len()],
                "surface": "tty",
                "at": at,
                "durationMs": rng.between(1, 400_000),
                "note": canary("decision", index),
            });
            write(
                &dir.join(format!("{index:064x}.json")),
                &decision.to_string(),
            )?;
        }
        Ok(DECISIONS)
    }

    pub fn places_on_disk(&self) -> Result<BTreeSet<&'static str>, String> {
        let mut found = BTreeSet::new();
        scan(&self.sandbox.home.join("data"), &mut found)?;
        scan(&self.workspace, &mut found)?;
        Ok(found)
    }
}

fn scan(dir: &Path, found: &mut BTreeSet<&'static str>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
        let path = entry.map_err(|error| error.to_string())?.path();
        if path.is_dir() {
            scan(&path, found)?;
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for tail in text.split(CANARY).skip(1) {
            let place = PLACES.iter().find(|place| {
                tail.strip_prefix('-')
                    .and_then(|rest| rest.strip_prefix(**place))
                    .is_some_and(|rest| rest.starts_with('-'))
            });
            found.extend(place.copied());
        }
    }
    Ok(())
}

fn civil(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let of_era = shifted % 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + u64::from(month <= 2), month, day)
}

fn rfc3339(seconds: u64) -> String {
    let (year, month, day) = civil(seconds / 86_400);
    let of_day = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

fn rfc3339_now() -> String {
    rfc3339(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_of_day_is_written_as_the_store_writes_it() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(1_798_462_861), "2026-12-28T13:01:01.000Z");
    }
}
