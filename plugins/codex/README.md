# NAPL configuration for Codex

`napl init --agent codex` writes these into a repository for you. The files here are the same settings, for administrators who distribute them another way.

| File | Where it goes |
|---|---|
| `hooks.json` | `<repository>/.codex/hooks.json`, or `~/.codex/hooks.json` for one user |
| `config.toml` | append to `<repository>/.codex/config.toml` or `~/.codex/config.toml` |
| `requirements.toml` | merge into the managed `requirements.toml` of your fleet |

Project files load only in a trusted project, and Codex skips a new or changed hook until it is trusted with `/hooks`. Hooks declared in `requirements.toml` are trusted by policy. They call `/usr/local/bin/napl`; change the path if you install napl elsewhere.

Also tell the agent when to record what a prompt meant, and to share a waiting proposal before it commits the code. `napl init --agent codex` adds a block to `AGENTS.md`; copy that block if you set things up by hand.
