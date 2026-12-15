<p align="center">
  <img src="https://raw.githubusercontent.com/exepert-ai/exepert-lanes/main/docs/media/banner.svg" width="100%" alt="exepert-lanes: see what your coding agents are doing, live. A pixel watcher beside four live agent lanes, one waiting on you.">
</p>

<p align="center">
  One read-only event stream from your Claude Code, Codex and ILMUcode sessions,<br>
  a live terminal dashboard, and usage stats.
</p>

<p align="center">
  <a href="https://github.com/exepert-ai/exepert-lanes/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/exepert-ai/exepert-lanes/ci.yml?branch=main&style=for-the-badge&label=CI&labelColor=0b0c10&color=c8f000"></a>
  <a href="https://crates.io/crates/exepert-lanes"><img alt="crates.io" src="https://img.shields.io/crates/v/exepert-lanes?style=for-the-badge&labelColor=0b0c10&color=c8f000"></a>
  <a href="https://docs.rs/exepert-lanes"><img alt="docs.rs" src="https://img.shields.io/docsrs/exepert-lanes?style=for-the-badge&labelColor=0b0c10&color=2de2e6"></a>
  <a href="LICENSE"><img alt="MIT licence" src="https://img.shields.io/badge/LICENCE-MIT-2de2e6?style=for-the-badge&labelColor=0b0c10"></a>
</p>

Running three agents at once and losing track of which one is waiting on you?
`exepert-lanes` follows every session on your machine from the files the agents
already write. No plugins, no proxies, no API keys. It only reads.

- **`top`**: a live dashboard. Each session shows what it is doing, its plan
  step, its tokens and its edits, and the ones waiting on you come first.
- **`watch` and `read`**: the same events as JSON lines, for `jq`, scripts and alerts.
- **`stats`**: tokens, active time, prompts, edits and commands, per day,
  project, model or agent.
- **A Rust library** if you're building your own tool on top.

## `// install`

```sh
cargo install exepert-lanes          # build from source
cargo binstall exepert-lanes         # or download a prebuilt binary
```

Prebuilt binaries for Windows, macOS (Apple silicon) and Linux (x86_64 and
arm64) are on the [releases page](https://github.com/exepert-ai/exepert-lanes/releases).
Building from source needs Rust 1.89 or newer and a C compiler, because SQLite
is compiled in to read ILMUcode's store.

## `// tour`

### `exepert-lanes top`

<img src="https://raw.githubusercontent.com/exepert-ai/exepert-lanes/main/docs/media/top.svg" alt="exepert-lanes top: a live dashboard of four coding-agent sessions, one waiting on you" width="100%">

One row per session written in the last minute, plus each new one as it
starts.

- **State.** A session can be waiting on you (◆), working (with what it is
  doing: thinking, editing, running…), paused, done or idle. The ones waiting
  on you come first.
- **Plan step.** The step in progress, from the agent's own to-do list or plan.
- **Feed.** The selected session's prompts, edits (±), commands ($) and plan
  changes.
- **Keys.** ↑/↓ select, Enter expands the feed, `a` filters by agent, `q` quits.

### `exepert-lanes list`

<img src="https://raw.githubusercontent.com/exepert-ai/exepert-lanes/main/docs/media/list.svg" alt="exepert-lanes list: four sessions with agent, idle time, project, branch and title" width="100%">

Sessions written in the last hour (`--within <seconds>`), newest first. Add
`--json` for JSON lines.

### `exepert-lanes watch` and `read`

<img src="https://raw.githubusercontent.com/exepert-ai/exepert-lanes/main/docs/media/read.svg" alt="exepert-lanes read: JSON lines for a prompt, activities, a plan and tool signals" width="100%">

`watch` prints every event of every live session as one JSON object per line.
`read <file>` does the same for one transcript or Codex rollout, archived or
not. Add `--diffs` to include each edit's hunks. A few things to do with the
output:

```sh
# Every file an agent touches, as it happens
exepert-lanes watch | jq -r 'select(.type == "edit") | "\(.agent)  +\(.added) -\(.removed)  \(.path)"'

# A line whenever an agent finishes its turn
exepert-lanes watch | jq -r 'select(.stop_reason == "end_turn") | "\(.agent) done in \(.cwd // .session)"'
```

The output contains your prompts and commands. Keep it on your machine.

### `exepert-lanes stats`

<img src="https://raw.githubusercontent.com/exepert-ai/exepert-lanes/main/docs/media/stats.svg" alt="exepert-lanes stats by project: sessions, active time, tokens, prompts, edits, lines and commands" width="100%">

Covers the last 7 days by default (`--days <n>`). Rows are UTC days unless you
choose `--by project`, `--by model` or `--by agent`. Add `--json` for one
object per row.
- Each reply counts its tokens once, even though Claude Code writes them again
  on every part of the reply.
- Active time leaves out pauses over five minutes, and adds up sessions that
  ran at the same time.

## `// how it works`

<img src="https://raw.githubusercontent.com/exepert-ai/exepert-lanes/main/docs/media/how-it-works.svg" alt="Agents' files go through one adapter each into a single SessionEvent stream, which feeds top, watch, read, stats and your own tool" width="100%">

- **Reading.** Each agent has an adapter that tails the files it appends to,
  remembers where it stopped, and turns new records into the same
  `SessionEvent`s.
- **Load.** It polls file lengths rather than watching files. That's cheap,
  and it works the same on every OS.
- **Read only.** Nothing is written, nothing is uploaded, and nothing touches
  the network.
- **Secrets.** Credential, certificate and settings files are never opened.
  `tests/credential_paths.rs` plants a secret in each of them and checks it
  never comes out. Prompts and commands pass through a scrubber that replaces
  anything that looks like a key or token, and edits to files that look like
  secrets (`.env*`, private keys, `credentials.*`) are marked `redacted` with no
  diff.

## `// agents`

| Agent | Reads | Prompts | Plans | Edits | Commands | Tokens | Override |
|---|---|:-:|:-:|:-:|:-:|:-:|---|
| Claude Code | `~/.claude/projects/*/<session>.jsonl` and subagent transcripts | ✓ | ✓ | ✓ with diffs | ✓ | ✓ | `CLAUDE_CONFIG_DIR` |
| Codex | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` (`.zst` archives with `read`) | ✓ | ✓ | activity only | activity only | not yet | `CODEX_HOME` |
| ILMUcode | `~/.ilmucode/cli/db/db.sqlite`, read-only (an opencode-style store) | ✓ | ✓ | activity only | ✓ | ✓ | `EXEPERT_ILMU_HOME` |

Gemini CLI, opencode, Cursor, Aider, Amp and Cline aren't covered yet, and
neither are Codex's token and command records. Each is a self-contained first
contribution: see [adding an adapter](docs/adding-an-adapter.md) and the
[open issues](https://github.com/exepert-ai/exepert-lanes/issues).

## `// output`

Every line is one object, starting with `"type"`.
- Events also carry `"agent"` (`claude-code`, `codex`, `ilmucode`) and
  `"session"` (the file path, or the ILMUcode session id).
- Where the record says them, events also carry `"at_ms"` (ms since 1970),
  `"cwd"`, `"branch"` and `"subagent": true`.

| `type` | Fields |
|---|---|
| `lane` | A session was found: `title`, `project`, `branch`, `folder`, `began_ms` |
| `gone` | A session was quiet for five minutes |
| `prompt` | `text` (scrubbed) |
| `title` | `title` (only when it changes) |
| `activity` | `activity` (`thinking`, `responding`, `planning`, `reading`, `researching`, `editing`, `running`, `delegating`, `tool`, `error`, `compacted`), `tool`, `model`, `usage` {`context`, `input`, `output`, `thinking`, `cache_write`, `cache_read`}, `stop_reason`, `tool_use_id` |
| `edit` | `path`, `edit` (`create`, `update`, `edit`), `added`, `removed`, `redacted`, and with `--diffs` `hunks` [{`old_start`, `new_start`, `lines`}] |
| `command` | `tool`, `command` (scrubbed), `description`, `background`, `tool_use_id` |
| `task_started` | `task_id`, `task` (`shell`, `agent`), `description`, `output_path` |
| `task_finished` | `task_id`, `outcome`, `summary`, `exit_code`, `usage` |
| `plan` | `plan` (`replace`, `advance`, `mark`, `todos`, `document`, `exit_plan`, `chapter`, `wrap_up`, `tool_detail`, `step_report`, `pull_request`), then `items` [{`text`, `status`}], `done`, `start`, `path`, `title`, ... |
| `signal` | `signal` (`tool_done`, `interrupted`, `api_retry`, `compacted`), then `attempt`, `max`, `reason`, `pre_tokens`, `auto` |
| `stats` | (`stats --json`) the group key (`day`, `project`, `model` or `agent`), `sessions`, `active_ms`, `prompts`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, `edits`, `lines_added`, `lines_removed`, `commands` |

The JSON only gains fields between versions. Any other change goes in the
[changelog](CHANGELOG.md).

## `// library`

```toml
[dependencies]
exepert-lanes = "0.1"
# or, without the dashboard and its ratatui dependency:
# exepert-lanes = { version = "0.1", default-features = false }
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

- `dashboard::Dashboard` keeps the live state that `top` shows: state, plan
  step, tokens, edits and feed per session. It has no terminal code, so it
  works under any front end.
- `stats::collect` and `stats::tally` do the counting behind `stats`.
- To drive the reading yourself, use `lanes::discover`, `lanes::open` and
  `Tail::read`. Each agent's own reader is in `claude_code`, `codex` and
  `ilmucode`.
- `json` holds the CLI's output format.

## `// pictures`

They come from made-up sessions, not anyone's real work. Rebuild them with:

```sh
cargo build --release --bins
cargo run --release --example readme_media -- docs/media
```

The banner comes from the org's art script,
[`profile/assets/make_art.py`](https://github.com/exepert-ai/.github/blob/main/profile/assets/make_art.py)
(`python make_art.py banners <lanes docs/media> <runner docs/media>`).

## `// status`

Version 0.1, taken out of [EXEPERT](https://www.exepert.com/) Desktop, where the
same code drives the Brain lanes and the PLAN tracker. Expect the Rust API to
change before 1.0.

## `// contributing`

Issues and pull requests are welcome. Sign off your commits (`git commit -s`,
[DCO](https://developercertificate.org/)). The rules for adapters are in
[docs/adding-an-adapter.md](docs/adding-an-adapter.md).

## `// licence`

MIT. See [LICENSE](LICENSE).
