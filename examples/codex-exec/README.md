# Capture a `codex exec` run

`codex-capture.sh` runs `codex exec --json` and feeds what it says to `napl hook generic`, so
a headless run leaves a record: the prompt, the tool calls, the files that changed, and a
prompt event that stays open until somebody says what it meant.

You need `napl` on your `PATH` ([install it](../../apps/site/content/docs/install.mdx)), git
and `jq`. To run it for real you need the Codex CLI, signed in.

## 1. Copy the sample out

From the root of a napl checkout:

```bash
cp -R examples/codex-exec ~/napl-codex-exec
cd ~/napl-codex-exec
git init
```

## 2. Try it without Codex

`stand-in-codex.sh` plays Codex: it adds a function to `greet.py` and prints the events in
`recorded.jsonl`. That file is written by hand after the event stream Codex documents; it is
not a recording of a live run.

```bash
CODEX=./stand-in-codex.sh sh codex-capture.sh "Add a farewell function to greet.py."
napl status
```

The events are printed as they arrive, and the prompt is listed under `undispositioned`.

## 3. Run it with Codex

The same script runs the `codex` on your `PATH`:

```bash
sh codex-capture.sh "Add a docstring to every function in greet.py."
napl status
```

It exits with the exit code of `codex exec`.

## How it works

| In the stream of `codex exec --json`                              | Sent to napl                    |
| ----------------------------------------------------------------- | ------------------------------- |
| (before Codex starts)                                             | `session-start`, then `prompt`  |
| `item.completed`: a command, a file change or an MCP tool call    | `post-tool`                     |
| (after the stream ends)                                           | `stop`, then `session-end`      |

The prompt is sent before Codex starts, so that napl can compare the working tree from before
the first edit with the one after the last.

If you have set Codex up with `napl init --agent codex`, its hooks already record the run: use
one or the other. To give the open prompt a disposition, see
[recording what the prompt meant](../../apps/site/content/docs/headless.mdx#recording-what-the-prompt-meant).
