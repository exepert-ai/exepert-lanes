# exepert-lanes

See what your coding agents are doing, live, from the files they already write.

`exepert-lanes` finds the Claude Code, Codex and ILMUcode sessions on your
machine and turns each one into the same stream of events: prompts, tool calls,
file edits with diffs, shell commands, background tasks, plans and to-dos,
token use, retries and stops. It is a Rust library and a small CLI that prints
JSON lines, so you can build dashboards, usage meters, notifications, HUDs or
replays on top of it.

It only reads. It never writes to an agent's files, and it never opens their
credential, certificate or settings files. A test checks that.

This is the code behind the Brain lanes, Live Diff and PLAN tracker in
[EXEPERT Desktop](https://www.exepert.com/), taken out so others can use it.

## Agents

| Agent | Reads | Override |
|---|---|---|
| Claude Code | `~/.claude/projects/<project>/<session>.jsonl` (+ subagent transcripts) | `CLAUDE_CONFIG_DIR` |
| Codex | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` (`.jsonl.zst` archives with `read`) | `CODEX_HOME` |
| ILMUcode | `~/.ilmucode/cli/db/db.sqlite`, opened read-only (an opencode-style store) | `EXEPERT_ILMU_HOME` |

Want another agent? See [adding an adapter](docs/adding-an-adapter.md).
Gemini CLI, opencode, Cursor, Aider, Amp and Cline are all open.

## CLI

```sh
cargo install --git https://github.com/exepert-ai/exepert-lanes
```

```text
exepert-lanes list  [--within <seconds>] [--json]
exepert-lanes watch [--agent <name>]... [--history] [--diffs]
exepert-lanes read  <file> [--diffs]
```

- `list` shows the sessions written in the last hour (or `--within`), newest
  first: agent, idle time, project, branch, title.
- `watch` follows every session written in the last minute, and each new one
  as it starts, printing one JSON object per line. Use `--history` to also get
  what a session wrote before it was found, and `--diffs` to include every
  edit's hunks.
- `read` prints the events of one session file: a Claude Code transcript, or a
  Codex rollout, archived or not.

```sh
# Every file an agent touches, as it happens
exepert-lanes watch | jq -r 'select(.type == "edit") | "\(.agent)  +\(.added) -\(.removed)  \(.path)"'

# A line whenever an agent finishes its turn
exepert-lanes watch | jq -r 'select(.stop_reason == "end_turn") | "\(.agent) done in \(.cwd // .session)"'
```

The output contains your prompts and commands. Keep it on your machine.

### Output

Every line is one object with `"type"`. Events also carry `"agent"`
(`claude-code`, `codex`, `ilmucode`) and `"session"` (the file path, or the
ILMUcode session id). Where the record says them, they also carry `"at_ms"`
(ms since 1970), `"cwd"`, `"branch"` and `"subagent": true`.

| `type` | Fields |
|---|---|
| `lane` | A session was found: `title`, `project`, `branch`, `folder`, `began_ms` |
| `gone` | A session was quiet for five minutes |
| `prompt` | `text` (scrubbed: anything that looks like a key or token is replaced) |
| `title` | `title` (only when it changes) |
| `activity` | `activity` (`thinking`, `responding`, `planning`, `reading`, `researching`, `editing`, `running`, `delegating`, `tool`, `error`, `compacted`), `tool`, `model`, `usage` {`context`, `input`, `output`, `thinking`, `cache_write`, `cache_read`}, `stop_reason`, `tool_use_id` |
| `edit` | `path`, `edit` (`create`, `update`, `edit`), `added`, `removed`, `redacted`, and with `--diffs` `hunks` [{`old_start`, `new_start`, `lines`}] |
| `command` | `tool`, `command` (scrubbed), `description`, `background`, `tool_use_id` |
| `task_started` | `task_id`, `task` (`shell`, `agent`), `description`, `output_path` |
| `task_finished` | `task_id`, `outcome`, `summary`, `exit_code`, `usage` |
| `plan` | `plan` (`replace`, `advance`, `mark`, `todos`, `document`, `exit_plan`, `chapter`, `wrap_up`, `tool_detail`, `step_report`, `pull_request`), then `items` [{`text`, `status`}], `done`, `start`, `path`, `title`, ... |
| `signal` | `signal` (`tool_done`, `interrupted`, `api_retry`, `compacted`), then `attempt`, `max`, `reason`, `pre_tokens`, `auto` |

Edits to files that look like secrets (`.env*`, private keys, `credentials.*`,
`.npmrc` and the like) come through with `"redacted": true`, and their hunks
are never printed.

## Library

```toml
[dependencies]
exepert-lanes = { git = "https://github.com/exepert-ai/exepert-lanes" }
```

```rust
use exepert_lanes::{LaneCommand, LaneReport, LanesWorker, SessionEvent};
use std::time::Duration;

let worker = LanesWorker::spawn()?;
worker.send(LaneCommand::Active(true));
while let Some(report) = worker.recv_timeout(Duration::from_secs(60)) {
    if let LaneReport::Events { key, events } = report {
        for event in events {
            if let SessionEvent::Edit(edit) = event {
                println!("{:?} edited {} (+{} -{})", key.agent(), edit.path, edit.added(), edit.removed());
            }
        }
    }
}
```

To drive the reading yourself, use `lanes::discover`, `lanes::open` and
`Tail::read`. Each agent's own reader is in `claude_code`, `codex` and
`ilmucode`. `json` holds the CLI's output format.

Rust 1.89 or newer. ILMUcode support compiles SQLite in (rusqlite `bundled`),
so building needs a C compiler. One is there on every usual setup.

## Status

0.1, pulled out of a desktop app. Expect the API to move before 1.0. The JSON
output changes only by adding fields, and any change goes in the
[changelog](CHANGELOG.md).

## Contributing

Issues and pull requests are welcome. Sign off your commits (`git commit -s`,
[DCO](https://developercertificate.org/)). The rules for adapters are in
[docs/adding-an-adapter.md](docs/adding-an-adapter.md).

## Licence

MIT. See [LICENSE](LICENSE).
