use super::json_doc::{object, text, Node};

pub const EVENTS: [&str; 8] = [
    "session-start",
    "prompt",
    "pre-tool",
    "post-tool",
    "subagent-start",
    "subagent-stop",
    "stop",
    "session-end",
];

pub const BLOCK_BEGIN: &str = "<!-- napl:instructions:begin -->";
pub const BLOCK_END: &str = "<!-- napl:instructions:end -->";

pub const INSTRUCTIONS: &str = "\
## napl keeps this project's requirements

The requirements of this workspace live in `.napl` prompt files. Two tools of the `napl` MCP server read and amend them: `napl_state` and `napl_propose`.

- Before you change behaviour, call `napl_state` (depth `full` when you will amend) and read the sentences of the modules you touch.
- Before you end a turn, call `napl_propose` once, with the prompt event ids napl gave you for that turn and one disposition:
  - `amended` when the request sets lasting behaviour. Send the `module`, the `ops` that state the change, a one line `rationale` and, for code you changed, `attribution` claims.
  - `no-spec-change` for a question, a fix that restores stated behaviour, or a refactor.
  - `transient`, `deferred` or `abandoned`, with a `reason`, for anything else.
- A claim says which lines implement which sentence. Say you add the sentence \"A discount never takes the amount below zero.\" to `pricing.napl`, where it becomes line 15, and you change line 6 of `pricing/cart.py`. Send `\"attribution\": [{\"sentence\": {\"promptLines\": [15, 15]}, \"path\": \"pricing/cart.py\", \"lines\": [6, 6]}]`. `promptLines` are the lines of the sentence in the amended module file and `lines` are code lines; name a sentence that already exists by its id.
- If the answer lists `unclaimed` lines, send the same call again with claims for the lines your sentences implement. It replaces the draft. Claims are optional: leave out a line that implements no sentence.
- A refused call names a code, a place and a hint. Repair the call and send it again.
- Never approve a proposal and never edit `.napl/` by hand. A person approves with `napl review`; say that the proposal is waiting.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Harness {
    ClaudeCode,
    Codex,
    Cursor,
    Copilot,
}

pub const HARNESSES: [Harness; 4] = [
    Harness::ClaudeCode,
    Harness::Codex,
    Harness::Cursor,
    Harness::Copilot,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hook {
    pub event: &'static str,
    pub native: &'static str,
    pub matcher: Option<&'static str>,
    pub timeout: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub parent: Vec<&'static str>,
    pub key: &'static str,
    pub value: Node,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookEntry {
    pub native: &'static str,
    pub command: String,
    pub upgrades: Vec<(String, String)>,
    pub node: Node,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Artifact {
    Json {
        path: &'static str,
        settings: Vec<Setting>,
        hooks: Vec<HookEntry>,
    },
    Toml {
        path: &'static str,
        block: &'static str,
    },
    Block {
        path: &'static str,
    },
    Owned {
        path: &'static str,
        content: String,
    },
}

pub const CODEX_MCP_BLOCK: &str = "[mcp_servers.napl]\ncommand = \"napl\"\nargs = [\"mcp\"]\n";

impl Harness {
    pub fn name(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude-code",
            Harness::Codex => "codex",
            Harness::Cursor => "cursor",
            Harness::Copilot => "copilot",
        }
    }

    pub fn parse(name: &str) -> Option<Harness> {
        HARNESSES.into_iter().find(|harness| harness.name() == name)
    }

    pub fn hook_file(self) -> &'static str {
        match self {
            Harness::ClaudeCode => ".claude/settings.json",
            Harness::Codex => ".codex/hooks.json",
            Harness::Cursor => ".cursor/hooks.json",
            Harness::Copilot => ".github/hooks/napl.json",
        }
    }

    pub fn mcp_file(self) -> &'static str {
        match self {
            Harness::ClaudeCode => ".mcp.json",
            Harness::Codex => ".codex/config.toml",
            Harness::Cursor => ".cursor/mcp.json",
            Harness::Copilot => ".github/mcp.json",
        }
    }

    pub fn instruction_file(self) -> &'static str {
        match self {
            Harness::ClaudeCode => ".claude/rules/napl.md",
            Harness::Codex => "AGENTS.md",
            Harness::Cursor => ".cursor/rules/napl.mdc",
            Harness::Copilot => ".github/instructions/napl.instructions.md",
        }
    }

    pub fn next_step(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "start Claude Code here and approve the napl MCP server when it asks",
            Harness::Codex => "trust this project in Codex and run /hooks to trust the napl hooks; Codex asks again whenever a hook changes",
            Harness::Cursor => "reload Cursor so it reads .cursor/hooks.json and .cursor/mcp.json",
            Harness::Copilot => "trust this folder in Copilot so it loads .github/mcp.json and the hooks",
        }
    }
}

const fn hook(
    event: &'static str,
    native: &'static str,
    matcher: Option<&'static str>,
    timeout: u64,
) -> Hook {
    Hook {
        event,
        native,
        matcher,
        timeout,
    }
}

pub fn hooks(harness: Harness) -> [Hook; 8] {
    match harness {
        Harness::ClaudeCode => [
            hook("session-start", "SessionStart", None, 10),
            hook("prompt", "UserPromptSubmit", None, 10),
            hook("pre-tool", "PreToolUse", Some("Bash"), 10),
            hook(
                "post-tool",
                "PostToolUse",
                Some("Edit|Write|MultiEdit|NotebookEdit"),
                10,
            ),
            hook("subagent-start", "SubagentStart", None, 10),
            hook("subagent-stop", "SubagentStop", None, 10),
            hook("stop", "Stop", None, 10),
            hook("session-end", "SessionEnd", None, 10),
        ],
        Harness::Codex => [
            hook("session-start", "SessionStart", None, 10),
            hook("prompt", "UserPromptSubmit", None, 10),
            hook("pre-tool", "PreToolUse", Some("Bash"), 10),
            hook(
                "post-tool",
                "PostToolUse",
                Some("apply_patch|Edit|Write"),
                10,
            ),
            hook("subagent-start", "SubagentStart", None, 10),
            hook("subagent-stop", "SubagentStop", None, 10),
            hook("stop", "Stop", None, 10),
            hook("session-end", "SessionEnd", None, 3),
        ],
        Harness::Cursor => [
            hook("session-start", "sessionStart", None, 10),
            hook("prompt", "beforeSubmitPrompt", None, 10),
            hook("pre-tool", "preToolUse", Some("Shell"), 10),
            hook("post-tool", "postToolUse", Some("Write"), 10),
            hook("subagent-start", "subagentStart", None, 10),
            hook("subagent-stop", "subagentStop", None, 10),
            hook("stop", "stop", None, 10),
            hook("session-end", "sessionEnd", None, 10),
        ],
        Harness::Copilot => [
            hook("session-start", "sessionStart", None, 10),
            hook("prompt", "userPromptSubmitted", None, 10),
            hook("pre-tool", "preToolUse", Some("bash|powershell"), 10),
            hook(
                "post-tool",
                "postToolUse",
                Some("edit|create|apply_patch"),
                10,
            ),
            hook("subagent-start", "subagentStart", None, 10),
            hook("subagent-stop", "subagentStop", None, 10),
            hook("stop", "agentStop", None, 10),
            hook("session-end", "sessionEnd", None, 10),
        ],
    }
}

pub fn command_line(harness: Harness, event: &str) -> String {
    format!("napl hook {} {event}", harness.name())
}

pub fn fail_open(harness: Harness, command: &str) -> String {
    match harness {
        Harness::Codex => format!("{command} || exit 0"),
        Harness::ClaudeCode | Harness::Cursor | Harness::Copilot => format!("{command}; exit 0"),
    }
}

fn shells(harness: Harness, hook: &Hook) -> Vec<(&'static str, String)> {
    let command = command_line(harness, hook.event);
    if harness == Harness::Copilot && hook.event == "pre-tool" {
        vec![
            (
                "bash",
                format!("command -v napl >/dev/null 2>&1 || exit 0; {command}"),
            ),
            (
                "powershell",
                format!("if (Get-Command napl -ErrorAction SilentlyContinue) {{ {command} }}"),
            ),
        ]
    } else {
        vec![("command", command)]
    }
}

pub fn upgrades(harness: Harness, hook: &Hook) -> Vec<(String, String)> {
    shells(harness, hook)
        .into_iter()
        .map(|(_, old)| {
            let new = fail_open(harness, &old);
            (old, new)
        })
        .collect()
}

fn matcher_member(matcher: Option<&'static str>) -> Vec<(&'static str, Node)> {
    matcher
        .map(|value| ("matcher", text(value)))
        .into_iter()
        .collect()
}

pub fn entry(harness: Harness, hook: &Hook) -> Node {
    let command = fail_open(harness, &command_line(harness, hook.event));
    match harness {
        Harness::ClaudeCode | Harness::Codex => {
            let mut group = matcher_member(hook.matcher);
            group.push((
                "hooks",
                Node::Arr(vec![object(vec![
                    ("type", text("command")),
                    ("command", text(&command)),
                    ("timeout", Node::Num(hook.timeout)),
                ])]),
            ));
            object(group)
        }
        Harness::Cursor => {
            let mut members = vec![("command", text(&command))];
            members.extend(matcher_member(hook.matcher));
            members.push(("timeout", Node::Num(hook.timeout)));
            object(members)
        }
        Harness::Copilot => {
            let mut members = vec![("type", text("command"))];
            members.extend(matcher_member(hook.matcher));
            for (shell, line) in shells(harness, hook) {
                members.push((shell, text(&fail_open(harness, &line))));
            }
            members.push(("timeoutSec", Node::Num(hook.timeout)));
            object(members)
        }
    }
}

fn hook_entries(harness: Harness) -> Vec<HookEntry> {
    hooks(harness)
        .iter()
        .map(|hook| HookEntry {
            native: hook.native,
            command: command_line(harness, hook.event),
            upgrades: upgrades(harness, hook),
            node: entry(harness, hook),
        })
        .collect()
}

fn mcp_server(harness: Harness) -> Node {
    let args = ("args", Node::Arr(vec![text("mcp")]));
    match harness {
        Harness::Copilot => object(vec![
            ("type", text("local")),
            ("command", text("napl")),
            args,
            ("tools", Node::Arr(vec![text("*")])),
        ]),
        _ => object(vec![
            ("type", text("stdio")),
            ("command", text("napl")),
            args,
        ]),
    }
}

pub fn instructions(harness: Harness) -> String {
    let front = match harness {
        Harness::Cursor => "---\ndescription: Keep the project requirements current with the napl tools.\nalwaysApply: true\n---\n\n",
        Harness::Copilot => "---\napplyTo: \"**\"\n---\n\n",
        Harness::ClaudeCode | Harness::Codex => "",
    };
    format!("{front}{INSTRUCTIONS}")
}

fn versioned(harness: Harness) -> Vec<Setting> {
    match harness {
        Harness::Cursor | Harness::Copilot => vec![Setting {
            parent: Vec::new(),
            key: "version",
            value: Node::Num(1),
        }],
        Harness::ClaudeCode | Harness::Codex => Vec::new(),
    }
}

pub fn artifacts(harness: Harness) -> Vec<Artifact> {
    let hooks = Artifact::Json {
        path: harness.hook_file(),
        settings: versioned(harness),
        hooks: hook_entries(harness),
    };
    let mcp = match harness {
        Harness::Codex => Artifact::Toml {
            path: harness.mcp_file(),
            block: CODEX_MCP_BLOCK,
        },
        _ => Artifact::Json {
            path: harness.mcp_file(),
            settings: vec![Setting {
                parent: vec!["mcpServers"],
                key: "napl",
                value: mcp_server(harness),
            }],
            hooks: Vec::new(),
        },
    };
    let instruction = match harness {
        Harness::Codex => Artifact::Block {
            path: harness.instruction_file(),
        },
        _ => Artifact::Owned {
            path: harness.instruction_file(),
            content: instructions(harness),
        },
    };
    vec![hooks, mcp, instruction]
}
