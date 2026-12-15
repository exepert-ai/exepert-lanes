# Changelog

## 0.1.0 (unreleased)

First public release, taken out of EXEPERT Desktop, where the same code drives
the Brain's lanes, Live Diff and the PLAN tracker.

- Readers for Claude Code transcripts, Codex rollouts (live `.jsonl` and
  archived `.jsonl.zst`) and ILMUcode's SQLite store, all turned into one
  `SessionEvent` stream.
- `LanesWorker`: follows every session written in the last minute, and each
  new one as it starts; quiet sessions retire after five minutes.
- `exepert-lanes` CLI: `list`, `watch` and `read`, printing JSON lines.
- `json` module: the CLI's output format, for other tools.
- A test that plants secrets in every agent's credential and settings files
  and checks none of it reaches the output.
