use std::io::IsTerminal as _;
use std::path::Path;

use serde_json::Value;

pub const HARNESS_MARKERS: [&str; 11] = [
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_MANAGED_BY_NPM",
    "CODEX_SANDBOX",
    "COPILOT_AGENT",
    "CURSOR_AGENT",
    "CURSOR_TRACE_ID",
    "GITHUB_COPILOT_CLI",
    "NAPL_HARNESS",
    "OPENCODE",
];

pub const HARNESS_PROCESSES: [&str; 5] = ["claude", "codex", "copilot", "cursor-agent", "gemini"];

const ELICITATION_EVENTS: [&str; 2] = ["Elicitation", "ElicitationResult"];
const HARNESS_CONFIGS: [&str; 2] = [".claude/settings.json", ".claude/settings.local.json"];
const MAX_ANCESTORS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub terminal: bool,
    pub verifiable: bool,
    pub markers: Vec<String>,
    pub ancestors: Vec<String>,
    pub elicitation: Vec<String>,
}

pub fn environment_pairs(raw: &[u8]) -> Vec<(String, String)> {
    raw.split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let text = String::from_utf8_lossy(entry);
            text.split_once('=').map(|(name, value)| (name.to_string(), value.to_string()))
        })
        .collect()
}

pub fn marker_names(pairs: &[(String, String)]) -> Vec<String> {
    HARNESS_MARKERS
        .iter()
        .filter(|marker| pairs.iter().any(|(name, value)| name == *marker && !value.is_empty()))
        .map(|marker| (*marker).to_string())
        .collect()
}

fn parent_and_name(stat: &str) -> Option<(u32, String)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat.get(open + 1..close)?.to_string();
    let parent = stat.get(close + 1..)?.split_whitespace().nth(1)?.parse().ok()?;
    Some((parent, name))
}

fn is_harness_word(word: &str) -> bool {
    let base = word.rsplit('/').next().unwrap_or(word);
    HARNESS_PROCESSES.contains(&base)
}

fn names_a_harness(proc_root: &Path, pid: u32, comm: &str) -> bool {
    if is_harness_word(comm) {
        return true;
    }
    std::fs::read(proc_root.join(pid.to_string()).join("cmdline")).is_ok_and(|raw| {
        raw.split(|byte| *byte == 0)
            .take(2)
            .any(|word| is_harness_word(&String::from_utf8_lossy(word)))
    })
}

pub fn ancestry(proc_root: &Path, start: u32) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut pid = start;
    for _ in 0..MAX_ANCESTORS {
        let Ok(stat) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) else {
            break;
        };
        let Some((parent, name)) = parent_and_name(&stat) else {
            break;
        };
        if pid != start && names_a_harness(proc_root, pid, &name) {
            found.push(format!("{name}:{pid}"));
        }
        if parent == 0 || parent == pid {
            break;
        }
        pid = parent;
    }
    found
}

fn registers_elicitation(config: &Value) -> bool {
    config.get("hooks").and_then(Value::as_object).is_some_and(|hooks| {
        ELICITATION_EVENTS.iter().any(|event| {
            hooks
                .get(*event)
                .is_some_and(|entry| entry.as_array().is_none_or(|list| !list.is_empty()))
        })
    })
}

pub fn elicitation_hooks(workspace: &Path) -> Vec<String> {
    HARNESS_CONFIGS
        .iter()
        .filter(|config| {
            std::fs::read(workspace.join(config)).is_ok_and(|raw| match serde_json::from_slice::<Value>(&raw) {
                Ok(parsed) => registers_elicitation(&parsed),
                Err(_) => ELICITATION_EVENTS
                    .iter()
                    .any(|event| String::from_utf8_lossy(&raw).contains(event)),
            })
        })
        .map(|config| (*config).to_string())
        .collect()
}

fn terminal_present() -> bool {
    std::io::stdin().is_terminal() && std::fs::File::open("/dev/tty").is_ok()
}

pub fn probe(workspace: &Path) -> Probe {
    let environment = std::fs::read("/proc/self/environ").ok();
    let pairs = environment.as_deref().map(environment_pairs).unwrap_or_default();
    Probe {
        terminal: terminal_present(),
        verifiable: environment.is_some(),
        markers: marker_names(&pairs),
        ancestors: ancestry(Path::new("/proc"), std::process::id()),
        elicitation: elicitation_hooks(workspace),
    }
}

pub fn refusal(probe: &Probe) -> Option<(&'static str, String)> {
    if !probe.terminal {
        return Some((
            "no-controlling-terminal",
            "napl review needs a terminal a person is typing at; standard input is not one, or the process has no controlling terminal"
                .to_string(),
        ));
    }
    if !probe.verifiable {
        return Some((
            "presence-unverifiable",
            "the process environment could not be read, so harness markers cannot be ruled out".to_string(),
        ));
    }
    if !probe.markers.is_empty() {
        return Some((
            "harness-markers",
            format!("an agent harness marks this environment ({}); a person approves from their own terminal", probe.markers.join(", ")),
        ));
    }
    if !probe.ancestors.is_empty() {
        return Some((
            "harness-ancestor",
            format!("an agent harness is an ancestor of this process ({}); a person approves from their own terminal", probe.ancestors.join(", ")),
        ));
    }
    if !probe.elicitation.is_empty() {
        return Some((
            "elicitation-hook",
            format!("the project's harness config registers an elicitation hook ({}) that could answer this prompt programmatically", probe.elicitation.join(", ")),
        ));
    }
    None
}

pub fn principal() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|ids| ids.split_whitespace().next().map(str::to_string))
        })
        .map_or_else(|| "local".to_string(), |uid| format!("local-uid-{uid}"))
}
