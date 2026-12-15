# Changelog

## 0.1.0

First public release, taken out of EXEPERT Desktop, where the same code drives
the Brain lanes, Live Diff and the PLAN tracker.

- Readers for Claude Code transcripts, Codex rollouts (live `.jsonl` and
  archived `.jsonl.zst`) and ILMUcode's SQLite store, all turned into one
  `SessionEvent` stream.
- `LanesWorker`: follows every session written in the last minute, and each
  new one as it starts; quiet sessions retire after five minutes.
- `exepert-lanes top`: a live terminal dashboard (default `tui` feature, built
  on ratatui). Sessions waiting on you come first, and each row shows the
  current activity, plan step, tokens and edits, with a feed per session.
- `exepert-lanes stats`: tokens, active time, prompts, edits and commands per
  UTC day, project, model or agent, as a table or JSON lines.
- `exepert-lanes list`, `watch` and `read`, printing JSON lines with `"type"`
  first.
- Library modules `dashboard` (the state behind `top`, without terminal code),
  `stats` and `json` (the CLI's output format).
- A test that plants secrets in every agent's credential and settings files
  and checks that none of it reaches the output.
- README pictures built from made-up sessions by `examples/readme_media.rs`.
