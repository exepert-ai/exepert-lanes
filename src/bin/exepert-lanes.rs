//! `exepert-lanes`: list and follow the coding-agent sessions on this machine.

use exepert_lanes::{
    claude_code::tailer::TrackedSession,
    codex::{self, CodexPlace, RolloutTail},
    json,
    lanes::{self, Discovery, LaneCommand, LaneKey, LaneReport, LanesWorker},
    SessionEvent,
};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, SystemTime},
};

const USAGE: &str = "\
exepert-lanes: follow the coding-agent sessions on this machine (read-only)

Usage:
  exepert-lanes list  [--within <seconds>] [--json]
  exepert-lanes watch [--agent <name>]... [--history] [--diffs]
  exepert-lanes read  <file> [--diffs]

Agents: claude-code, codex, ilmucode

list   Sessions written in the last <seconds> (default 3600), newest first.
watch  Follows every session written in the last minute, and each new one
       as it starts, printing one JSON object per line:
         {\"type\":\"lane\", \"agent\", \"session\", \"title\", \"project\", ...}
         event objects (\"prompt\", \"edit\", \"activity\", \"command\", \"plan\", ...)
         with \"agent\" and \"session\" added
         {\"type\":\"gone\", \"agent\", \"session\"} after five quiet minutes
       --history  also print what each session wrote before it was found
       --diffs    include every edit's hunks
read   Prints the events of one session file as JSON lines: a Claude Code
       transcript (.jsonl) or a Codex rollout (rollout-*.jsonl or .jsonl.zst).

The output holds your prompts and commands: keep it on your machine.
";

fn main() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let result = match args.first().map(String::as_str) {
        Some("list") => list(&args[1..]),
        Some("watch") => watch(&args[1..]),
        Some("read") => read(&args[1..]),
        Some("--version" | "-V") => {
            println!("exepert-lanes {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help" | "-h" | "help") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command `{other}`")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) if message == BROKEN_PIPE => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("exepert-lanes: {message}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

const BROKEN_PIPE: &str = "\u{0}broken pipe";

fn list(args: &[String]) -> Result<(), String> {
    let mut within = Duration::from_secs(3600);
    let mut as_json = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--within" => {
                let seconds = rest
                    .next()
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or("--within needs a number of seconds")?;
                within = Duration::from_secs(seconds);
            }
            "--json" => as_json = true,
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    let mut discovery = Discovery::default();
    let mut out = io::stdout().lock();
    for (key, modified) in lanes::discover(&mut discovery, within) {
        let Some(meta) = lanes::peek(&key, modified) else {
            continue;
        };
        let age = SystemTime::now()
            .duration_since(modified)
            .map_or(0, |age| age.as_secs());
        if as_json {
            let mut object = Map::new();
            object.insert("type".into(), json!("lane"));
            object.extend(json::lane(&key));
            object.extend(json::meta(&meta));
            object.insert("idle_seconds".into(), json!(age));
            line(&mut out, object)?;
        } else {
            let title = meta.title.as_deref().unwrap_or("(untitled)");
            let project = meta.project.as_deref().unwrap_or("-");
            let branch = meta.branch.as_deref().unwrap_or("-");
            writeln!(
                out,
                "{:<12} {:>5}  {:<24} {:<28} {}",
                json::agent_name(&key),
                idle(age),
                clip(project, 24),
                clip(branch, 28),
                clip(title, 80),
            )
            .map_err(write_error)?;
        }
    }
    Ok(())
}

fn watch(args: &[String]) -> Result<(), String> {
    let mut agents = Vec::new();
    let mut history = false;
    let mut options = json::Options::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--agent" => {
                let name = rest.next().ok_or("--agent needs a name")?;
                if !matches!(name.as_str(), "claude-code" | "codex" | "ilmucode") {
                    return Err(format!("unknown agent `{name}`"));
                }
                agents.push(name.clone());
            }
            "--history" => history = true,
            "--diffs" => options.diffs = true,
            // Accepted for symmetry with `list`: watch always prints JSON.
            "--json" => {}
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    let wanted = |key: &LaneKey| {
        agents.is_empty() || agents.iter().any(|agent| agent == json::agent_name(key))
    };
    let worker = LanesWorker::spawn().map_err(|error| format!("cannot start: {error}"))?;
    worker.send(LaneCommand::Active(true));
    let mut out = io::stdout().lock();
    let mut titles = Titles::default();
    loop {
        let Some(report) = worker.recv_timeout(Duration::from_secs(1)) else {
            continue;
        };
        match report {
            LaneReport::Born { key, meta, events } if wanted(&key) => {
                let mut object = Map::new();
                object.insert("type".into(), json!("lane"));
                object.extend(json::lane(&key));
                object.extend(json::meta(&meta));
                line(&mut out, object)?;
                titles.seen(&key, meta.title.as_deref());
                if history {
                    for event in events.iter().filter(|event| titles.is_new(&key, event)) {
                        let mut object = json::event(event, options);
                        object.extend(json::lane(&key));
                        line(&mut out, object)?;
                    }
                }
            }
            LaneReport::Events { key, events } if wanted(&key) => {
                for event in events.iter().filter(|event| titles.is_new(&key, event)) {
                    let mut object = json::event(event, options);
                    object.extend(json::lane(&key));
                    line(&mut out, object)?;
                }
            }
            LaneReport::Gone { key } if wanted(&key) => {
                titles.forget(&key);
                let mut object = Map::new();
                object.insert("type".into(), json!("gone"));
                object.extend(json::lane(&key));
                line(&mut out, object)?;
            }
            _ => {}
        }
    }
}

fn read(args: &[String]) -> Result<(), String> {
    let mut file = None;
    let mut options = json::Options::default();
    for arg in args {
        match arg.as_str() {
            "--diffs" => options.diffs = true,
            other if other.starts_with("--") => return Err(format!("unknown option `{other}`")),
            other if file.is_none() => file = Some(PathBuf::from(other)),
            other => return Err(format!("one file at a time (`{other}`)")),
        }
    }
    let file = file.ok_or("read needs a file")?;
    if !file.is_file() {
        return Err(format!("no such file: {}", file.display()));
    }
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (key, events): (LaneKey, Vec<SessionEvent>) = if name.starts_with("rollout-") {
        let records = if name.ends_with(".zst") {
            codex::read_archive(&file).map_err(|error| format!("cannot read: {error}"))?
        } else {
            RolloutTail::new(file.clone()).read_new()
        };
        let mut place = CodexPlace::default();
        let events = records
            .iter()
            .flat_map(|record| codex::brain_events(record, &mut place))
            .collect();
        (LaneKey::Codex(file), events)
    } else {
        let events = TrackedSession::new(file.clone()).read_new();
        (LaneKey::Claude(file), events)
    };
    let mut out = io::stdout().lock();
    let mut titles = Titles::default();
    for event in events.iter().filter(|event| titles.is_new(&key, event)) {
        let mut object = json::event(event, options);
        object.extend(json::lane(&key));
        line(&mut out, object)?;
    }
    Ok(())
}

/// The title each lane has: agents write it again and again, and a
/// title event is only printed when it changes.
#[derive(Default)]
struct Titles(HashMap<LaneKey, String>);

impl Titles {
    fn seen(&mut self, key: &LaneKey, title: Option<&str>) {
        if let Some(title) = title {
            self.0.insert(key.clone(), title.to_owned());
        }
    }

    fn is_new(&mut self, key: &LaneKey, event: &SessionEvent) -> bool {
        let SessionEvent::Title(title) = event else {
            return true;
        };
        if self.0.get(key) == Some(title) {
            return false;
        }
        self.0.insert(key.clone(), title.clone());
        true
    }

    fn forget(&mut self, key: &LaneKey) {
        self.0.remove(key);
    }
}

fn line(out: &mut impl Write, object: Map<String, Value>) -> Result<(), String> {
    writeln!(out, "{}", Value::Object(object)).map_err(write_error)?;
    out.flush().map_err(write_error)
}

fn write_error(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::BrokenPipe {
        BROKEN_PIPE.to_owned()
    } else {
        format!("cannot write: {error}")
    }
}

fn idle(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        _ => format!("{}h", seconds / 3600),
    }
}

fn clip(text: &str, width: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= width {
        text
    } else {
        let mut clipped = text.chars().take(width - 1).collect::<String>();
        clipped.push('…');
        clipped
    }
}
