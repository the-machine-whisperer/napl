# NAPL plugin for Claude Code

The plugin registers the eight `napl hook claude-code <event>` hooks, the `napl mcp` server and one skill on writing spec amendments. The server's own instructions tell the agent when to record a turn and to share a waiting proposal before it commits the code. It needs the `napl` binary on `PATH` and a workspace (`napl init`) in the project.

Use the plugin or `napl init --agent claude-code`, not both. Claude Code runs a plugin's copy of a hook as well as the project's copy, so with both every prompt is recorded twice.

Try it from a checkout of this repository:

```sh
claude --plugin-dir plugins/claude-code
```

Check it:

```sh
claude plugin validate plugins/claude-code
```

This directory is not published to any marketplace.
