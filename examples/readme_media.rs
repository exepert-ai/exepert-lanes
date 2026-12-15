//! Builds the README pictures in `docs/media/` from made-up sessions.
//!
//! ```text
//! cargo build --release --bins
//! cargo run --release --example readme_media -- docs/media
//! ```
//!
//! It writes fake Claude Code, Codex and ILMUcode homes into a temporary
//! folder, points the readers (and the `exepert-lanes` binary) at them, and
//! draws:
//!
//! - `top.svg`: the dashboard, animated over four moments
//! - `list.svg`, `stats.svg`, `read.svg`: the CLI's own output
//! - `how-it-works.svg`: the diagram
//! - `social.svg`: the 1280×640 social preview (export it to PNG)
//!
//! Every project, prompt and path in them is invented. Nothing here reads
//! your own sessions.

use exepert_lanes::{
    dashboard::Dashboard,
    lanes::{self, Discovery, LaneReport},
    tui::{self, Ui},
    SessionEvent,
};
use ratatui::{backend::TestBackend, buffer::Buffer, style::Color, style::Modifier, Terminal};
use serde_json::{json, Value};
use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const COLS: u16 = 132;
const ROWS: u16 = 24;
const CELL_W: f64 = 7.8;
const LINE_H: f64 = 18.0;
const FONT: &str = "ui-monospace, SFMono-Regular, Menlo, Consolas, 'Liberation Mono', monospace";
const WINDOW_BG: &str = "#0f1115";
const WINDOW_EDGE: &str = "#c8f000";
const TEXT: &str = "#d4d7dd";
const DIM: &str = "#8a8f98";
const ACCENT: &str = "#c8f000";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "docs/media".to_owned()),
    );
    fs::create_dir_all(&out)?;
    let root = std::env::temp_dir().join(format!("exepert-lanes-demo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let now = (now_ms() / 1_000) * 1_000;
    let homes = Homes::write(&root, now)?;
    homes.point_here();

    // The dashboard, as it moves through four moments.
    let mut found = lanes::discover(&mut Discovery::default(), Duration::from_secs(3_600));
    found.sort_by_key(|(key, _)| format!("{key:?}"));
    let mut sessions = Vec::new();
    for (key, modified) in &found {
        let (mut tail, meta, mut events) =
            lanes::open(key, *modified).ok_or("a demo session did not open")?;
        events.extend(tail.read());
        sessions.push((key.clone(), meta, events));
    }
    if sessions.len() != 4 {
        return Err(format!("expected 4 demo sessions, found {}", sessions.len()).into());
    }
    let cuts = [now - 60_000, now - 30_000, now - 12_000, now];
    let mut dashboard = Dashboard::default();
    let mut frames = Vec::new();
    let mut ui = Ui::default();
    // The busiest session, so its feed fills the lower half.
    ui.selected = 1;
    for (index, cut) in cuts.iter().enumerate() {
        for (key, meta, events) in &sessions {
            let upto = |event: &&SessionEvent| event.at_ms().is_none_or(|at| at <= *cut);
            if index == 0 {
                dashboard.apply(LaneReport::Born {
                    key: key.clone(),
                    meta: meta.clone(),
                    events: events.iter().filter(upto).cloned().collect(),
                });
            } else {
                let after = cuts[index - 1];
                let fresh = events
                    .iter()
                    .filter(|event| event.at_ms().is_some_and(|at| at > after && at <= *cut))
                    .cloned()
                    .collect::<Vec<_>>();
                if !fresh.is_empty() {
                    dashboard.apply(LaneReport::Events {
                        key: key.clone(),
                        events: fresh,
                    });
                }
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(COLS, ROWS))?;
        let at = cut + 2_000 + index as i64 * 300;
        terminal.draw(|frame| tui::draw(frame, &dashboard, &mut ui, at))?;
        frames.push(buffer_screen(terminal.backend().buffer()));
    }
    write(
        &out,
        "top.svg",
        &terminal_svg("exepert-lanes top", &frames, 2.2),
    )?;

    // The CLI's own output against the same homes.
    let binary = binary()?;
    let run = |args: &[&str]| -> Result<String, Box<dyn std::error::Error>> {
        let output = homes.command(&binary).args(args).output()?;
        if !output.status.success() {
            return Err(format!(
                "exepert-lanes {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?)
    };
    let list = run(&["list"])?;
    write(
        &out,
        "list.svg",
        &terminal_svg(
            "exepert-lanes list",
            &[text_screen("exepert-lanes list", &list, table_style)],
            0.0,
        ),
    )?;
    let stats = run(&["stats", "--days", "1", "--by", "project"])?;
    write(
        &out,
        "stats.svg",
        &terminal_svg(
            "exepert-lanes stats",
            &[text_screen(
                "exepert-lanes stats --days 1 --by project",
                &stats,
                table_style,
            )],
            0.0,
        ),
    )?;
    let transcript = homes.acme.to_string_lossy().into_owned();
    let read = run(&["read", &transcript])?;
    // The demo home stands in for `~`: show the session path as a reader
    // would see it in their own home.
    let shown = read
        .lines()
        .filter(|line| !line.contains("\"type\":\"title\""))
        .take(9)
        .map(|line| {
            let mut value: Value = serde_json::from_str(line).expect("JSON lines");
            if value.get("session").is_some() {
                value["session"] = json!("~/.claude/projects/-work-acme-web/5b0d3c1e.jsonl");
            }
            value.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    write(
        &out,
        "read.svg",
        &terminal_svg(
            "exepert-lanes read",
            &[text_screen(
                "exepert-lanes read ~/.claude/projects/-work-acme-web/5b0d3c1e.jsonl | head -n 9",
                &shown,
                json_style,
            )],
            0.0,
        ),
    )?;
    write(&out, "how-it-works.svg", HOW_IT_WORKS)?;
    write(&out, "social.svg", &social_svg(&frames[2]))?;
    let _ = fs::remove_dir_all(&root);
    println!("wrote 6 files to {}", out.display());
    Ok(())
}

fn write(dir: &Path, name: &str, svg: &str) -> std::io::Result<()> {
    fs::write(dir.join(name), svg)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as i64)
}

/// The `exepert-lanes` binary next to this example.
fn binary() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let here = std::env::current_exe()?;
    let profile = here
        .parent()
        .and_then(Path::parent)
        .ok_or("cannot find the target folder")?;
    let name = if cfg!(windows) {
        "exepert-lanes.exe"
    } else {
        "exepert-lanes"
    };
    let binary = profile.join(name);
    if !binary.is_file() {
        return Err(format!(
            "{} is missing: run `cargo build --bins` with the same profile first",
            binary.display()
        )
        .into());
    }
    Ok(binary)
}

// ---------------------------------------------------------------------------
// The made-up sessions

struct Homes {
    root: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    ilmu: PathBuf,
    acme: PathBuf,
}

impl Homes {
    fn write(root: &Path, now: i64) -> Result<Self, Box<dyn std::error::Error>> {
        let claude = root.join("claude");
        let codex = root.join("codex");
        let ilmu = root.join("ilmucode");
        let acme = write_lines(
            &claude
                .join("projects")
                .join("-work-acme-web")
                .join("5b0d3c1e.jsonl"),
            &acme_web(now),
        )?;
        write_lines(
            &claude
                .join("projects")
                .join("-work-billing-api")
                .join("9c41e7a2.jsonl"),
            &billing_api(now),
        )?;
        let day = iso(now);
        let day_dir = codex
            .join("sessions")
            .join(&day[0..4])
            .join(&day[5..7])
            .join(&day[8..10]);
        write_lines(
            &day_dir.join("rollout-2026-12-16T09-00-00-01a2b3c4-d5e6-7f80-9a1b-2c3d4e5f6a7b.jsonl"),
            &docs_site(now),
        )?;
        write_lines(
            &codex.join("session_index.jsonl"),
            &[
                json!({"id": "01a2b3c4-d5e6-7f80-9a1b-2c3d4e5f6a7b", "thread_name": "Full-text search for the docs"}),
            ],
        )?;
        mailer_database(&ilmu, now)?;
        Ok(Self {
            root: root.to_owned(),
            claude,
            codex,
            ilmu,
            acme,
        })
    }

    fn point_here(&self) {
        std::env::set_var("USERPROFILE", &self.root);
        std::env::set_var("HOME", &self.root);
        std::env::set_var("CLAUDE_CONFIG_DIR", &self.claude);
        std::env::set_var("CODEX_HOME", &self.codex);
        std::env::set_var(exepert_lanes::ilmucode::ILMU_HOME_ENV, &self.ilmu);
    }

    fn command(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .env("USERPROFILE", &self.root)
            .env("HOME", &self.root)
            .env("CLAUDE_CONFIG_DIR", &self.claude)
            .env("CODEX_HOME", &self.codex)
            .env(exepert_lanes::ilmucode::ILMU_HOME_ENV, &self.ilmu);
        command
    }
}

fn write_lines(path: &Path, lines: &[Value]) -> std::io::Result<PathBuf> {
    fs::create_dir_all(path.parent().expect("a parent folder"))?;
    let mut text = String::new();
    for line in lines {
        text.push_str(&line.to_string());
        text.push('\n');
    }
    fs::write(path, text)?;
    Ok(path.to_owned())
}

/// `2026-12-16T09:30:05.000Z`.
fn iso(at_ms: i64) -> String {
    let day = exepert_lanes::stats::utc_day(at_ms);
    let seconds = at_ms.rem_euclid(86_400_000) / 1_000;
    format!(
        "{day}T{:02}:{:02}:{:02}.000Z",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    )
}

struct Claude {
    session: &'static str,
    cwd: &'static str,
    branch: &'static str,
    model: &'static str,
    lines: Vec<Value>,
    next: u32,
}

impl Claude {
    fn new(session: &'static str, cwd: &'static str, branch: &'static str, title: &str) -> Self {
        Self {
            session,
            cwd,
            branch,
            model: "claude-opus-5-5",
            lines: vec![
                json!({"type": "custom-title", "customTitle": title, "sessionId": session}),
            ],
            next: 0,
        }
    }

    fn base(&mut self, kind: &str, at: i64) -> Value {
        self.next += 1;
        json!({
            "type": kind,
            "uuid": format!("u{}", self.next),
            "isSidechain": false,
            "timestamp": iso(at),
            "cwd": self.cwd,
            "sessionId": self.session,
            "gitBranch": self.branch,
        })
    }

    fn prompt(&mut self, at: i64, text: &str) {
        let mut line = self.base("user", at);
        line["message"] = json!({"role": "user", "content": text});
        self.lines.push(line);
    }

    fn reply(&mut self, at: i64, blocks: Value, stop: &str, output: u64) {
        let mut line = self.base("assistant", at);
        let id = format!("msg_{}", self.next);
        line["message"] = json!({
            "id": id,
            "type": "message",
            "role": "assistant",
            "model": self.model,
            "content": blocks,
            "stop_reason": stop,
            "usage": {
                "input_tokens": 6,
                "cache_creation_input_tokens": 1_800,
                "cache_read_input_tokens": 24_000 + u64::from(self.next) * 900,
                "output_tokens": output,
            },
        });
        self.lines.push(line);
    }

    fn think(&mut self, at: i64, thought: &str) {
        self.reply(
            at,
            json!([{"type": "thinking", "thinking": thought}]),
            "tool_use",
            120,
        );
    }

    fn tool(&mut self, at: i64, id: &str, name: &str, input: Value, output: u64) {
        self.reply(
            at,
            json!([{"type": "tool_use", "id": id, "name": name, "input": input}]),
            "tool_use",
            output,
        );
    }

    fn result(&mut self, at: i64, id: &str, content: &str, extra: Option<Value>) {
        let mut line = self.base("user", at);
        line["message"] = json!({
            "role": "user",
            "content": [{"tool_use_id": id, "type": "tool_result", "content": content}],
        });
        if let Some(extra) = extra {
            line["toolUseResult"] = extra;
        }
        self.lines.push(line);
    }

    fn todos(&mut self, at: i64, id: &str, steps: &[(&str, &str)]) {
        let todos = steps
            .iter()
            .map(|(text, status)| json!({"content": text, "status": status, "activeForm": text}))
            .collect::<Vec<_>>();
        self.tool(at, id, "TodoWrite", json!({"todos": todos}), 90);
        self.result(
            at + 1_000,
            id,
            "Todos have been modified successfully.",
            None,
        );
    }

    fn edit(&mut self, at: i64, id: &str, path: &str, old_start: u32, lines: &[&str]) {
        self.tool(
            at,
            id,
            "Edit",
            json!({"file_path": path, "old_string": "…", "new_string": "…"}),
            420,
        );
        let removed = lines.iter().filter(|line| line.starts_with('-')).count();
        let added = lines.iter().filter(|line| line.starts_with('+')).count();
        let context = lines.len() - removed - added;
        self.result(
            at + 1_000,
            id,
            "The file has been updated.",
            Some(json!({
                "filePath": path,
                "oldString": "…",
                "newString": "…",
                "structuredPatch": [{
                    "oldStart": old_start,
                    "oldLines": context + removed,
                    "newStart": old_start,
                    "newLines": context + added,
                    "lines": lines,
                }],
                "userModified": false,
                "replaceAll": false,
            })),
        );
    }

    fn bash(&mut self, at: i64, id: &str, command: &str, description: &str, output: &str) {
        self.tool(
            at,
            id,
            "Bash",
            json!({"command": command, "description": description}),
            60,
        );
        self.result(at + 4_000, id, output, None);
    }
}

fn acme_web(now: i64) -> Vec<Value> {
    let s = |seconds: i64| now - seconds * 1_000;
    let mut c = Claude::new(
        "5b0d3c1e",
        "/work/acme-web",
        "feat/dark-mode",
        "Dark mode toggle in Settings",
    );
    let plan = |done: usize| {
        let steps = [
            "Find the colour tokens",
            "Add a ThemeProvider",
            "Wire the toggle into Settings",
            "Remember the choice",
            "Test both themes",
        ];
        steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let status = match index.cmp(&done) {
                    std::cmp::Ordering::Less => "completed",
                    std::cmp::Ordering::Equal => "in_progress",
                    std::cmp::Ordering::Greater => "pending",
                };
                (*step, status)
            })
            .collect::<Vec<_>>()
    };
    c.prompt(
        s(560),
        "Add a dark mode toggle to the settings page, and remember what people pick.",
    );
    c.think(s(555), "Find where the colours are defined first.");
    c.todos(s(550), "toolu_t1", &plan(0));
    c.tool(
        s(530),
        "toolu_r1",
        "Read",
        json!({"file_path": "/work/acme-web/src/styles/tokens.css"}),
        80,
    );
    c.result(s(529), "toolu_r1", "(file contents)", None);
    c.todos(s(480), "toolu_t2", &plan(1));
    c.edit(
        s(450),
        "toolu_e1",
        "/work/acme-web/src/theme/ThemeProvider.tsx",
        1,
        &[
            "+import { createContext, useState } from 'react'",
            "+",
            "+export const ThemeContext = createContext({ theme: 'light', setTheme: (_: string) => {} })",
            "+",
            "+export function ThemeProvider({ children }) {",
            "+  const [theme, setTheme] = useState('light')",
            "+  return <ThemeContext.Provider value={{ theme, setTheme }}>{children}</ThemeContext.Provider>",
            "+}",
        ],
    );
    c.todos(s(400), "toolu_t3", &plan(2));
    c.edit(
        s(330),
        "toolu_e2",
        "/work/acme-web/src/settings/SettingsPage.tsx",
        40,
        &[
            "   <Section title=\"Appearance\">",
            "-    <p>Light theme</p>",
            "+    <ThemeToggle />",
            "   </Section>",
        ],
    );
    c.bash(
        s(240),
        "toolu_b1",
        "npm test -- theme",
        "Run the theme tests",
        "Tests: 12 passed, 12 total",
    );
    c.edit(
        s(150),
        "toolu_e3",
        "/work/acme-web/src/settings/ThemeToggle.tsx",
        1,
        &[
            "+export function ThemeToggle() {",
            "+  const { theme, setTheme } = useContext(ThemeContext)",
            "+  const next = theme === 'dark' ? 'light' : 'dark'",
            "+  return <Switch checked={theme === 'dark'} onChange={() => setTheme(next)} label=\"Dark mode\" />",
            "+}",
        ],
    );
    // What happens while the dashboard is open.
    c.todos(s(45), "toolu_t4", &plan(3));
    c.edit(
        s(25),
        "toolu_e4",
        "/work/acme-web/src/theme/useThemePreference.ts",
        1,
        &[
            "+export function useThemePreference() {",
            "+  const saved = localStorage.getItem('theme')",
            "+  return saved === 'dark' ? 'dark' : 'light'",
            "+}",
        ],
    );
    c.bash(
        s(14),
        "toolu_b2",
        "npm run lint",
        "Lint the changed files",
        "No problems found.",
    );
    c.think(
        s(3),
        "The preference has to load before the first paint, or the page flashes.",
    );
    c.lines
}

fn billing_api(now: i64) -> Vec<Value> {
    let s = |seconds: i64| now - seconds * 1_000;
    let mut c = Claude::new(
        "9c41e7a2",
        "/work/billing-api",
        "fix/invoice-rounding",
        "Invoice rounding for zero-decimal currencies",
    );
    c.model = "claude-sonnet-5-5";
    c.prompt(
        s(900),
        "Invoices for JPY show 0.5 yen remainders. Fix the rounding.",
    );
    c.think(
        s(895),
        "Zero-decimal currencies should never get a fractional minor unit.",
    );
    c.tool(
        s(880),
        "toolu_g1",
        "Grep",
        json!({"pattern": "round", "path": "/work/billing-api/src"}),
        70,
    );
    c.result(s(879), "toolu_g1", "src/money/round.rs", None);
    c.edit(
        s(700),
        "toolu_e1",
        "/work/billing-api/src/money/round.rs",
        12,
        &[
            " pub fn to_minor(amount: Decimal, currency: Currency) -> i64 {",
            "-    (amount * Decimal::from(100)).round().to_i64()",
            "+    let scale = currency.minor_units();",
            "+    (amount * Decimal::from(10_i64.pow(scale))).round_dp(0).to_i64()",
            " }",
        ],
    );
    c.bash(
        s(620),
        "toolu_b1",
        "cargo test money::",
        "Run the money tests",
        "test result: ok. 31 passed",
    );
    c.tool(
        s(90),
        "toolu_q1",
        "AskUserQuestion",
        json!({"questions": [{"question": "Should existing invoices be re-rounded, or only new ones?", "header": "Existing", "options": []}]}),
        110,
    );
    c.lines
}

fn docs_site(now: i64) -> Vec<Value> {
    let at = |seconds: i64| now - seconds * 1_000;
    let thread = "01a2b3c4-d5e6-7f80-9a1b-2c3d4e5f6a7b";
    let turn = "01a2b3c4-aaaa-7f80-9a1b-2c3d4e5f6a7b";
    let mut lines = vec![
        json!({"timestamp": iso(at(400)), "type": "session_meta", "payload": {"session_id": thread, "id": thread, "timestamp": iso(at(400)), "cwd": "/work/handbook", "originator": "codex_cli_rs", "git": {"commit_hash": "4f2a9c1", "branch": "docs/search"}}}),
        json!({"timestamp": iso(at(399)), "type": "event_msg", "payload": {"type": "task_started", "turn_id": turn, "started_at": 0}}),
        json!({"timestamp": iso(at(398)), "type": "event_msg", "payload": {"type": "item_completed", "thread_id": thread, "turn_id": turn, "item": {"type": "UserMessage", "id": "u1", "content": [{"type": "text", "text": "Add full-text search to the docs site"}]}, "started_at_ms": at(398), "completed_at_ms": at(398)}}),
        json!({"timestamp": iso(at(390)), "type": "response_item", "payload": {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Index at build time"}], "encrypted_content": "x"}}),
    ];
    let plan = |done: usize| {
        let steps = [
            "Build a search index at build time",
            "Add the search box",
            "Rank headings above body text",
            "Check the index size",
        ];
        let plan = steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let status = if index < done {
                    "completed"
                } else if index == done {
                    "in_progress"
                } else {
                    "pending"
                };
                json!({"step": step, "status": status})
            })
            .collect::<Vec<_>>();
        json!({"plan": plan}).to_string()
    };
    let mut call = 0;
    let mut push_plan = |lines: &mut Vec<Value>, seconds: i64, done: usize| {
        call += 1;
        lines.push(json!({"timestamp": iso(at(seconds)), "type": "response_item", "payload": {"type": "function_call", "status": "completed", "id": format!("fc_{call}"), "name": "update_plan", "arguments": plan(done), "call_id": format!("call_p{call}")}}));
        lines.push(json!({"timestamp": iso(at(seconds - 1)), "type": "response_item", "payload": {"type": "function_call_output", "id": format!("fco_{call}"), "call_id": format!("call_p{call}"), "output": "Plan updated"}}));
    };
    let command = |seconds: i64, id: &str, cmd: &str, exit: i32| json!({"timestamp": iso(at(seconds)), "type": "event_msg", "payload": {"type": "item_completed", "thread_id": thread, "turn_id": turn, "item": {"type": "CommandExecution", "id": id, "command": ["bash", "-lc", cmd], "parsed_cmd": [{"type": "unknown", "cmd": cmd}], "status": if exit == 0 { "completed" } else { "failed" }, "aggregated_output": "", "exit_code": exit}, "started_at_ms": at(seconds + 3), "completed_at_ms": at(seconds)}});
    push_plan(&mut lines, 385, 0);
    lines.push(command(360, "exec-1", "npm install --save-dev pagefind", 0));
    lines.push(command(300, "exec-2", "npm run build", 0));
    push_plan(&mut lines, 260, 1);
    lines.push(command(200, "exec-3", "npm run build", 0));
    push_plan(&mut lines, 50, 2);
    lines.push(command(20, "exec-4", "npx pagefind --site dist --serve", 0));
    lines.push(json!({"timestamp": iso(at(6)), "type": "response_item", "payload": {"type": "reasoning", "id": "rs_2", "summary": [{"type": "summary_text", "text": "Weight headings"}], "encrypted_content": "x"}}));
    lines
}

fn mailer_database(home: &Path, now: i64) -> Result<(), Box<dyn std::error::Error>> {
    let db = exepert_lanes::ilmucode::database(home);
    fs::create_dir_all(db.parent().ok_or("no parent")?)?;
    let connection = rusqlite::Connection::open(&db)?;
    connection.execute_batch(
        "CREATE TABLE session (id text primary key, project_id text not null,
           workspace_id text, parent_id text, slug text not null, directory text not null,
           path text, title text not null, version text not null, time_created integer not null,
           time_updated integer not null, time_archived integer,
           task_type text not null default 'interactive');
         CREATE TABLE message (id text primary key, session_id text not null,
           time_created integer not null, time_updated integer not null, data text not null,
           sequence integer);
         CREATE TABLE part (id text primary key, message_id text not null,
           session_id text not null, time_created integer not null,
           time_updated integer not null, data text not null, sequence integer);",
    )?;
    let at = |seconds: i64| now - seconds * 1_000;
    connection.execute(
        "INSERT INTO session (id, project_id, slug, directory, title, version, time_created, time_updated, task_type)
         VALUES ('sess_mailer', 'proj', 's', '/work/mailer', 'Translate the onboarding emails', '1.1', ?1, ?2, 'interactive')",
        rusqlite::params![at(1_500), at(150)],
    )?;
    let messages = [
        (
            "msg_u",
            at(1_500),
            json!({"role": "user", "semantics": {"kind": "user_prompt"}, "model": {"modelID": "ilmu-glm-5.3"}, "contextSnapshot": {"envInfo": {"gitBranch": "feat/i18n"}}}),
        ),
        (
            "msg_a",
            at(1_400),
            json!({"role": "assistant", "modelID": "ilmu-glm-5.3", "tokens": {"input": 4_200, "output": 1_900, "reasoning": 300, "cache": {"read": 88_000, "write": 0}}, "finish": "stop"}),
        ),
    ];
    for (id, time, data) in messages {
        connection.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, 'sess_mailer', ?2, ?2, ?3)",
            rusqlite::params![id, time, data.to_string()],
        )?;
    }
    let todos = json!({"todos": [
        {"content": "Extract the strings", "status": "completed"},
        {"content": "Translate to Malay and Japanese", "status": "completed"},
        {"content": "Preview every email", "status": "completed"},
    ]});
    let parts = [
        (
            "p1",
            "msg_u",
            at(1_500),
            json!({"type": "text", "text": "Translate the onboarding emails into Malay and Japanese"}),
        ),
        (
            "p2",
            "msg_a",
            at(1_450),
            json!({"type": "tool", "callID": "call_todo", "tool": "TodoWrite", "state": {"status": "completed", "input": todos, "time": {"start": 1, "end": 2}}}),
        ),
        (
            "p3",
            "msg_a",
            at(400),
            json!({"type": "tool", "callID": "call_bash", "tool": "Bash", "state": {"status": "completed", "input": {"command": "npm run email:preview", "description": "Render every email"}, "time": {"start": 1, "end": 2}}}),
        ),
        (
            "p4",
            "msg_a",
            at(150),
            json!({"type": "text", "text": "All three emails are translated and previewed."}),
        ),
        (
            "p5",
            "msg_a",
            at(149),
            json!({"type": "step-finish", "reason": "stop", "tokens": {"input": 4_200, "output": 1_900, "reasoning": 300, "cache": {"read": 88_000, "write": 0}}}),
        ),
    ];
    for (sequence, (id, message, time, data)) in parts.into_iter().enumerate() {
        connection.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data, sequence)
             VALUES (?1, ?2, 'sess_mailer', ?3, ?3, ?4, ?5)",
            rusqlite::params![id, message, time, data.to_string(), sequence as i64],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Screens and SVG

/// A run of same-styled text on one row.
struct Run {
    col: usize,
    text: String,
    fg: String,
    bg: Option<String>,
    bold: bool,
}

type Screen = Vec<Vec<Run>>;

fn color(color: Color, fallback: &str) -> String {
    match color {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Black => "#0b0c0e".to_owned(),
        Color::Reset => fallback.to_owned(),
        Color::DarkGray => "#4a4f58".to_owned(),
        Color::Gray | Color::White => TEXT.to_owned(),
        _ => fallback.to_owned(),
    }
}

fn buffer_screen(buffer: &Buffer) -> Screen {
    let area = *buffer.area();
    let mut screen = Vec::new();
    for y in 0..area.height {
        let mut runs: Vec<Run> = Vec::new();
        for x in 0..area.width {
            let cell = &buffer[(x, y)];
            let fg = color(cell.fg, TEXT);
            let bg = (cell.bg != Color::Reset).then(|| color(cell.bg, WINDOW_BG));
            let bold = cell.modifier.contains(Modifier::BOLD);
            match runs.last_mut() {
                Some(run) if run.fg == fg && run.bg == bg && run.bold == bold => {
                    run.text.push_str(cell.symbol())
                }
                _ => runs.push(Run {
                    col: x as usize,
                    text: cell.symbol().to_owned(),
                    fg,
                    bg,
                    bold,
                }),
            }
        }
        screen.push(runs);
    }
    screen
}

/// A shell prompt with `command`, then `output`, each line styled by `style`.
fn text_screen(command: &str, output: &str, style: fn(usize, &str) -> Vec<Run>) -> Screen {
    let mut screen = vec![vec![
        Run {
            col: 0,
            text: "$ ".to_owned(),
            fg: ACCENT.to_owned(),
            bg: None,
            bold: true,
        },
        Run {
            col: 2,
            text: command.to_owned(),
            fg: TEXT.to_owned(),
            bg: None,
            bold: true,
        },
    ]];
    for (index, line) in output.lines().enumerate() {
        let clipped = if line.chars().count() > COLS as usize {
            format!(
                "{}…",
                line.chars().take(COLS as usize - 1).collect::<String>()
            )
        } else {
            line.to_owned()
        };
        screen.push(style(index, &clipped));
    }
    screen
}

fn table_style(index: usize, line: &str) -> Vec<Run> {
    let plain = |fg: &str, bold| {
        vec![Run {
            col: 0,
            text: line.to_owned(),
            fg: fg.to_owned(),
            bg: None,
            bold,
        }]
    };
    if index == 0 && line.chars().next().is_some_and(char::is_uppercase) {
        return plain(DIM, true);
    }
    if line.starts_with('─') || line.starts_with("INPUT") || line.starts_with("and leaves") {
        return plain("#5a606a", false);
    }
    if line.starts_with("total") {
        return plain(TEXT, true);
    }
    // The agent name in the list, in its colour.
    for (name, hex) in [
        ("claude-code", "#d97757"),
        ("codex", "#10a37f"),
        ("ilmucode", "#4f8cf7"),
    ] {
        if let Some(rest) = line.strip_prefix(name) {
            return vec![
                Run {
                    col: 0,
                    text: name.to_owned(),
                    fg: hex.to_owned(),
                    bg: None,
                    bold: true,
                },
                Run {
                    col: name.len(),
                    text: rest.to_owned(),
                    fg: TEXT.to_owned(),
                    bg: None,
                    bold: false,
                },
            ];
        }
    }
    plain(TEXT, false)
}

/// Keys dim, strings green, numbers and booleans amber.
fn json_style(_: usize, line: &str) -> Vec<Run> {
    let mut runs = Vec::new();
    let chars = line.chars().collect::<Vec<_>>();
    let mut i = 0;
    let mut push = |col: usize, text: String, fg: &str| {
        runs.push(Run {
            col,
            text,
            fg: fg.to_owned(),
            bg: None,
            bold: false,
        })
    };
    while i < chars.len() {
        let start = i;
        if chars[i] == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(chars.len());
            let text = chars[start..i].iter().collect::<String>();
            let key = chars.get(i) == Some(&':');
            push(start, text, if key { "#8a8f98" } else { "#a6e3a1" });
        } else if chars[i].is_ascii_digit() || chars[i] == '-' || chars[i] == 't' || chars[i] == 'f'
        {
            while i < chars.len() && !matches!(chars[i], ',' | '}' | ']') {
                i += 1;
            }
            push(start, chars[start..i].iter().collect(), "#f5b731");
        } else {
            i += 1;
            push(start, chars[start..i].iter().collect(), "#5a606a");
        }
    }
    runs
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A terminal window with one or more screens; several screens play in a
/// loop, `seconds` each.
fn terminal_svg(title: &str, screens: &[Screen], seconds: f64) -> String {
    let rows = screens.iter().map(Vec::len).max().unwrap_or(1);
    let cols = screens
        .iter()
        .flat_map(|screen| screen.iter())
        .map(|runs| {
            runs.last()
                .map_or(0, |run| run.col + run.text.chars().count())
        })
        .max()
        .unwrap_or(1)
        .max(60);
    let pad = 18.0;
    let bar = 34.0;
    let width = (cols as f64 * CELL_W + pad * 2.0).ceil();
    let height = (rows as f64 * LINE_H + bar + pad * 1.4).ceil();
    let mut svg = String::new();
    let _ = write!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" role="img" aria-label="{title}"><defs><pattern id="scan" width="4" height="3" patternUnits="userSpaceOnUse"><rect width="4" height="1" fill="#000" opacity=".3"/></pattern></defs>"##
    );
    let _ = write!(
        svg,
        "<style>text{{font-family:{FONT};font-size:13px;white-space:pre}}.b{{font-weight:700}}"
    );
    if screens.len() > 1 {
        let total = seconds * screens.len() as f64;
        let share = 100.0 / screens.len() as f64;
        let _ = write!(
            svg,
            ".f{{opacity:0;animation:show {total}s steps(1,end) infinite}}@keyframes show{{0%{{opacity:1}}{share:.3}%{{opacity:0}}100%{{opacity:0}}}}"
        );
        for index in 0..screens.len() {
            let _ = write!(
                svg,
                ".f{index}{{animation-delay:{}s}}",
                seconds * index as f64
            );
        }
        let _ = write!(svg, ".f0{{opacity:1}}");
    }
    svg.push_str("</style>");
    let _ = write!(
        svg,
        r#"<rect x="0.5" y="0.5" width="{}" height="{}" rx="10" fill="{WINDOW_BG}" stroke="{WINDOW_EDGE}" stroke-opacity=".35"/>"#,
        width - 1.0,
        height - 1.0
    );
    for (index, hex) in ["#ff3ea5", "#febc2e", "#2de2e6"].iter().enumerate() {
        let _ = write!(
            svg,
            r#"<circle cx="{}" cy="17" r="6" fill="{hex}"/>"#,
            20.0 + index as f64 * 18.0
        );
    }
    let _ = write!(
        svg,
        r#"<text x="{}" y="21" fill="{ACCENT}" text-anchor="middle">// {}</text>"#,
        width / 2.0,
        escape(title)
    );
    for (index, screen) in screens.iter().enumerate() {
        let class = if screens.len() > 1 {
            format!(r#" class="f f{index}""#)
        } else {
            String::new()
        };
        let _ = write!(svg, r#"<g{class} transform="translate({pad},{bar})">"#);
        for (row, runs) in screen.iter().enumerate() {
            let y = row as f64 * LINE_H;
            for run in runs {
                let len = run.text.chars().count() as f64;
                if let Some(bg) = &run.bg {
                    let _ = write!(
                        svg,
                        r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{LINE_H}" fill="{bg}"/>"#,
                        run.col as f64 * CELL_W,
                        y,
                        len * CELL_W
                    );
                }
                let trimmed = run.text.trim_end();
                if trimmed.trim().is_empty() {
                    continue;
                }
                let lead = run.text.chars().take_while(|c| *c == ' ').count();
                let text = trimmed.trim_start();
                let count = text.chars().count() as f64;
                let bold = if run.bold { r#" class="b""# } else { "" };
                let _ = write!(
                    svg,
                    r#"<text x="{:.1}" y="{:.1}" fill="{}" textLength="{:.1}" lengthAdjust="spacingAndGlyphs"{bold}>{}</text>"#,
                    (run.col + lead) as f64 * CELL_W,
                    y + 13.5,
                    run.fg,
                    count * CELL_W,
                    escape(text)
                );
            }
        }
        svg.push_str("</g>");
    }
    let _ = write!(
        svg,
        r#"<rect width="{width}" height="{height}" rx="10" fill="url(#scan)"/>"#
    );
    svg.push_str("</svg>\n");
    svg
}

fn social_svg(frame: &Screen) -> String {
    let inner = terminal_svg("exepert-lanes top", std::slice::from_ref(frame), 0.0);
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="1280" height="640" viewBox="0 0 1280 640">
<rect width="1280" height="640" fill="#0b0c0e"/>
<text x="96" y="104" fill="#c8f000" style="font-family:{FONT};font-size:58px;font-weight:700">exepert-lanes</text>
<text x="96" y="154" fill="#d4d7dd" style="font-family:system-ui,-apple-system,'Segoe UI',sans-serif;font-size:28px">See what your coding agents are doing, live.</text>
<text x="96" y="192" fill="#8a8f98" style="font-family:system-ui,-apple-system,'Segoe UI',sans-serif;font-size:20px">Claude Code · Codex · ILMUcode: one read-only event stream, a live dashboard, usage stats</text>
<g transform="translate(224,226) scale(0.78)">{inner}</g>
</svg>
"##
    )
}

const HOW_IT_WORKS: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="960" height="360" viewBox="0 0 960 360" role="img" aria-label="How exepert-lanes works">
<style>
text{font-family:system-ui,-apple-system,'Segoe UI',sans-serif;fill:#d4d7dd}
.m{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12px;fill:#8a8f98}
.h{font-size:15px;font-weight:700}
.s{font-size:12px;fill:#8a8f98}
.box{fill:#161920;stroke:#2a2e36}
.line{stroke:#4a4f58;stroke-width:1.5;fill:none;marker-end:url(#a)}
</style>
<defs><marker id="a" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto"><path d="M0 0L10 5L0 10z" fill="#4a4f58"/></marker></defs>
<rect x="0.5" y="0.5" width="959" height="359" rx="12" fill="#0f1115" stroke="#c8f000" stroke-opacity=".35"/>
<text x="32" y="40" class="s">THE FILES AGENTS ALREADY WRITE</text>
<rect class="box" x="32" y="56" width="236" height="74" rx="8"/><circle cx="52" cy="80" r="5" fill="#d97757"/><text x="64" y="85" class="h">Claude Code</text><text x="48" y="112" class="m">~/.claude/projects/*.jsonl</text>
<rect class="box" x="32" y="144" width="236" height="74" rx="8"/><circle cx="52" cy="168" r="5" fill="#10a37f"/><text x="64" y="173" class="h">Codex</text><text x="48" y="200" class="m">~/.codex/sessions/**/rollout-*</text>
<rect class="box" x="32" y="232" width="236" height="74" rx="8"/><circle cx="52" cy="256" r="5" fill="#4f8cf7"/><text x="64" y="261" class="h">ILMUcode</text><text x="48" y="288" class="m">db.sqlite, opened read-only</text>
<path class="line" d="M268 93 C 300 93, 300 180, 330 180"/><path class="line" d="M268 181 L 330 181"/><path class="line" d="M268 269 C 300 269, 300 182, 330 182"/>
<text x="332" y="40" class="s">TAILED, NEVER WRITTEN</text>
<rect x="332" y="120" width="250" height="124" rx="10" fill="#1b1f0a" stroke="#c8f000"/>
<text x="352" y="152" class="h" style="fill:#c8f000">one SessionEvent stream</text>
<text x="352" y="180" class="m" style="fill:#d4d7dd">prompt · edit (+/−) · command</text>
<text x="352" y="200" class="m" style="fill:#d4d7dd">plan step · activity · tokens</text>
<text x="352" y="220" class="m" style="fill:#d4d7dd">background task · retry · stop</text>
<path class="line" d="M582 160 C 620 160, 620 82, 660 82"/><path class="line" d="M582 172 C 625 172, 625 148, 660 148"/><path class="line" d="M582 196 C 625 196, 625 214, 660 214"/><path class="line" d="M582 210 C 620 210, 620 282, 660 282"/>
<text x="662" y="40" class="s">WHAT YOU GET</text>
<rect class="box" x="662" y="56" width="266" height="52" rx="8"/><text x="680" y="79" class="h">exepert-lanes top</text><text x="680" y="98" class="s">live dashboard: who works, who waits on you</text>
<rect class="box" x="662" y="122" width="266" height="52" rx="8"/><text x="680" y="145" class="h">watch · read</text><text x="680" y="164" class="s">JSON lines for jq, scripts, alerts</text>
<rect class="box" x="662" y="188" width="266" height="52" rx="8"/><text x="680" y="211" class="h">stats</text><text x="680" y="230" class="s">tokens, active time, edits per day</text>
<rect class="box" x="662" y="254" width="266" height="52" rx="8"/><text x="680" y="277" class="h">your tool</text><text x="680" y="296" class="s">the Rust library: LanesWorker, Dashboard</text>
<text x="32" y="338" class="s">No network, no uploads. Credential and settings files are never opened (a test plants secrets there to prove it).</text>
</svg>
"##;
