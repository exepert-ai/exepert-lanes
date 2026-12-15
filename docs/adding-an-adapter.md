# Adding an agent

Each supported agent has an adapter. An adapter finds the agent's sessions on
disk and turns its records into `SessionEvent`s. Gemini CLI, opencode, Cursor,
Aider, Amp and Cline are all still open.

Open an issue with the **New adapter or environment** template first, so two people don't
build the same one.

## Rules

1. **Read only.** Never write, lock, rename or delete anything in the agent's
   folders. Open SQLite stores read-only (see `ilmucode::open`).
2. **Never open credential, certificate or settings files.** Only open the
   session files you need. Add every secret file your agent keeps to
   `tests/credential_paths.rs`, so the trap test proves none of it comes out.
3. **Synthetic fixtures only.** Write test transcripts by hand, or rewrite a
   real one until nothing of the original is left: no real prompts, paths,
   names, hosts or ids.
4. **Tail, don't re-read.** A session can be hundreds of megabytes. Remember
   where you stopped (a byte offset, a row id, a timestamp) and read only
   what came after.
5. **Scrub what you report.** Pass prompts through `transcript::sanitize_prompt`
   and commands through `transcript::command_text`, which remove anything that
   looks like a key or token.

## Steps

1. **Module.** Add `src/<agent>.rs`. Give it:
   - `<agent>_home() -> Option<PathBuf>`: the agent's data folder. Honour the
     agent's own environment variable if it has one (like `CODEX_HOME`).
   - A function listing the sessions written since a given time, newest first.
   - A tail type with `new(...)` and `read_new(&mut self) -> Vec<SessionEvent>`.
2. **Kinds and keys.** Add a variant to `plan::AgentKind` and `lanes::LaneKey`.
   Fill in the new match arms: the compiler lists them in `lanes::discover`,
   `lanes::open`, `lanes::peek`, `lanes::Tail::read`, `json::agent_name`,
   `tui::agent_name`, `tui::agent_color` and `tui::Ui::cycle_agent`, and the
   `--agent` names in `src/bin/exepert-lanes.rs`.
3. **Map records to events.** Use the events that already exist (`Prompt`,
   `Activity`, `Edit`, `Command`, `Task`, `Plan`, `Signal`, `Title`). If your
   agent has something none of them fits, say so in the issue before adding a
   new one: every consumer has to handle it.
4. **Tests.** Unit tests next to your module, reading your synthetic fixture
   from `tests/fixtures/`. Add your agent's fake home and its secret files to
   `tests/credential_paths.rs`.
5. **Docs.** Add a row to the agent table in `README.md` and a line to
   `CHANGELOG.md`.

Then check that `cargo fmt --all --check`,
`cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and sign
off every commit (`git commit -s`).
