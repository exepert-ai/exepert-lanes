//! Codex sessions for the PLAN tracker: the newest rollout under
//! `$CODEX_HOME/sessions` (default `~/.codex`), tailed like a Claude Code
//! transcript.
//!
//! A rollout is one JSON record per line: `{timestamp, type, payload}`.
//! Codex's update_plan sends the whole list each time
//! (`{"plan":[{"step","status"}]}` in a function call's `arguments`, itself a
//! JSON string). Commands, MCP calls and other items arrive complete, with
//! their start and end in milliseconds; `exec` and other function calls are
//! seen when they start and when their output comes back. Turns start and
//! end with `task_started` and `task_complete`; a plan-mode turn ends with a
//! `Plan` item holding the plan's Markdown.
//!
//! Live sessions are plain `.jsonl`; Codex compresses finished ones, which
//! are not read. Lines are pre-filtered by substring, outputs and reasoning
//! are skipped, and every text is scrubbed and capped. Nothing is written.

use crate::{
    plan::{CheckpointKind, PlanDocument, PlanOp, PlanTracker, SessionInfo},
    plan_records::{
        self, note_text, short_path, PlanItem, PlanRecord, PlanRecordKind, NOTE_CHARS,
        TOOL_DETAIL_CHARS,
    },
    transcript::{
        parse_timestamp_ms, sanitize_prompt, tool_kind, ActivityDetail, ActivityKind,
        AgentActivity, Prompt, SessionEvent, SignalKind, Stamp, StopReason,
    },
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

/// How often the followed rollout is read.
const POLL_INTERVAL: Duration = Duration::from_millis(400);
/// How often the sessions folder is listed for a newer rollout.
const DISCOVER_INTERVAL: Duration = Duration::from_secs(2);
/// A newer rollout takes over once it was written this recently and the
/// followed one has been quiet this long.
const SWITCH_QUIET: Duration = Duration::from_secs(10);
const READ_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// A record longer than this is skipped.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// The most of a plan item's Markdown kept.
const PLAN_TEXT_BYTES: usize = 512 * 1024;
/// How much of the end of `session_index.jsonl` is searched for a title.
const INDEX_TAIL_BYTES: u64 = 512 * 1024;
const PLAN_TOOL: &str = "update_plan";

const MARKERS: [&str; 7] = [
    "\"type\":\"session_meta\"",
    "\"type\":\"function_call",
    "\"type\":\"custom_tool_call",
    "\"type\":\"task_started\"",
    "\"type\":\"task_complete\"",
    "\"type\":\"item_completed\"",
    "\"type\":\"compacted\"",
];
/// Items that are not tool calls.
const NOT_TOOLS: [&str; 6] = [
    "Reasoning",
    "AgentMessage",
    "UserMessage",
    "Plan",
    "ContextCompaction",
    "HookPrompt",
];

pub fn codex_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home));
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| PathBuf::from(home).join(".codex"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexRecord {
    Session {
        id: Arc<str>,
        cwd: Option<Arc<str>>,
        branch: Option<Arc<str>>,
    },
    Prompt {
        text: Option<Arc<str>>,
        at_ms: Option<i64>,
    },
    TurnStarted {
        at_ms: Option<i64>,
    },
    TurnEnded {
        at_ms: Option<i64>,
    },
    Plan {
        seq: u64,
        at_ms: Option<i64>,
        items: Vec<PlanItem>,
    },
    ToolStarted {
        id: Arc<str>,
        name: Arc<str>,
        detail: Option<Arc<str>>,
        at_ms: Option<i64>,
    },
    ToolEnded {
        id: Arc<str>,
        at_ms: Option<i64>,
        failed: bool,
    },
    ToolCompleted {
        id: Arc<str>,
        name: Arc<str>,
        detail: Option<Arc<str>>,
        started_ms: i64,
        ended_ms: i64,
        failed: bool,
    },
    Document {
        title: Arc<str>,
        text: Arc<str>,
        at_ms: Option<i64>,
    },
    Compacted {
        at_ms: Option<i64>,
    },
}

#[derive(Deserialize)]
struct RawLine {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    payload: Option<RawPayload>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    cwd: Option<String>,
    git: Option<RawGit>,
    name: Option<String>,
    call_id: Option<String>,
    arguments: Option<String>,
    input: Option<Capped>,
    status: Option<String>,
    item: Option<RawItem>,
    started_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawGit {
    branch: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawItem {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    kind_name: Option<String>,
    #[serde(rename = "kind")]
    extension_kind: Option<String>,
    command: Option<Value>,
    parsed_cmd: Option<Vec<RawParsedCommand>>,
    status: Option<String>,
    exit_code: Option<i64>,
    server: Option<String>,
    tool: Option<String>,
    text: Option<Capped>,
    content: Option<Vec<RawText>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawParsedCommand {
    #[serde(rename = "type")]
    kind: Option<String>,
    cmd: Option<String>,
    path: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawText {
    text: Option<String>,
}

/// A string read up to [`PLAN_TEXT_BYTES`]; any other value reads as none.
#[derive(Default)]
struct Capped(Option<String>);

impl<'de> Deserialize<'de> for Capped {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Capped(value.as_str().map(|text| {
            let mut end = text.len().min(PLAN_TEXT_BYTES);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text[..end].to_owned()
        })))
    }
}

fn arc_note(text: &str, limit: usize) -> Option<Arc<str>> {
    let note = note_text(text, limit);
    (!note.is_empty()).then(|| Arc::from(note))
}

/// The records one rollout line yields; `seq` is the line's byte offset.
pub fn parse_line(line: &str, seq: u64) -> Vec<CodexRecord> {
    if !MARKERS.iter().any(|marker| line.contains(marker)) {
        return Vec::new();
    }
    let Ok(record) = serde_json::from_str::<RawLine>(line.trim()) else {
        return Vec::new();
    };
    let at_ms = record.timestamp.as_deref().and_then(parse_timestamp_ms);
    let payload = record.payload.unwrap_or_default();
    let mut out = Vec::new();
    match (record.kind.as_str(), payload.kind.as_deref()) {
        ("session_meta", _) => {
            if let Some(id) = payload.id.as_deref().filter(|id| !id.is_empty()) {
                out.push(CodexRecord::Session {
                    id: Arc::from(id),
                    cwd: payload.cwd.as_deref().map(Arc::from),
                    branch: payload
                        .git
                        .and_then(|git| git.branch)
                        .filter(|branch| !branch.is_empty())
                        .map(|branch| Arc::from(branch.as_str())),
                });
            }
        }
        ("compacted", _) => out.push(CodexRecord::Compacted { at_ms }),
        ("event_msg", Some("task_started")) => out.push(CodexRecord::TurnStarted { at_ms }),
        ("event_msg", Some("task_complete")) => out.push(CodexRecord::TurnEnded { at_ms }),
        ("event_msg", Some("item_completed")) => {
            if let Some(item) = payload.item {
                item_record(
                    item,
                    payload.started_at_ms,
                    payload.completed_at_ms,
                    at_ms,
                    &mut out,
                );
            }
        }
        ("response_item", Some("function_call")) => {
            let name = payload.name.unwrap_or_default();
            if name == PLAN_TOOL {
                let items = payload
                    .arguments
                    .as_deref()
                    .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
                    .and_then(|arguments| arguments.get("plan").map(plan_records::plan_items))
                    .unwrap_or_default();
                if !items.is_empty() {
                    out.push(CodexRecord::Plan { seq, at_ms, items });
                }
            } else if let Some(id) = payload.call_id.filter(|id| !id.is_empty()) {
                out.push(CodexRecord::ToolStarted {
                    id: Arc::from(id),
                    name: Arc::from(name),
                    detail: None,
                    at_ms,
                });
            }
        }
        ("response_item", Some("custom_tool_call")) => {
            if let Some(id) = payload.call_id.filter(|id| !id.is_empty()) {
                let detail = payload.input.and_then(|input| input.0).and_then(|code| {
                    code.lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty() && !line.starts_with("//"))
                        .and_then(|line| arc_note(line, TOOL_DETAIL_CHARS))
                });
                out.push(CodexRecord::ToolStarted {
                    id: Arc::from(id),
                    name: Arc::from(payload.name.unwrap_or_else(|| "tool".to_owned())),
                    detail,
                    at_ms,
                });
            }
        }
        ("response_item", Some("function_call_output" | "custom_tool_call_output")) => {
            if let Some(id) = payload.call_id.filter(|id| !id.is_empty()) {
                out.push(CodexRecord::ToolEnded {
                    id: Arc::from(id),
                    at_ms,
                    failed: payload.status.as_deref() == Some("failed"),
                });
            }
        }
        _ => {}
    }
    out
}

fn item_record(
    item: RawItem,
    started_ms: Option<i64>,
    completed_ms: Option<i64>,
    at_ms: Option<i64>,
    out: &mut Vec<CodexRecord>,
) {
    let kind = item.kind.clone().unwrap_or_default();
    match kind.as_str() {
        "UserMessage" => {
            let text = item
                .content
                .unwrap_or_default()
                .into_iter()
                .filter_map(|part| part.text)
                .filter(|text| !text.trim_start().starts_with("# Files mentioned"))
                .collect::<Vec<_>>()
                .join("\n");
            out.push(CodexRecord::Prompt {
                text: sanitize_prompt(&text).map(Arc::from),
                at_ms,
            });
        }
        "Plan" => {
            if let Some(text) = item.text.and_then(|text| text.0) {
                let title = text
                    .lines()
                    .find_map(|line| line.strip_prefix("# "))
                    .and_then(|title| arc_note(title, NOTE_CHARS))
                    .unwrap_or_else(|| Arc::from("Codex plan"));
                out.push(CodexRecord::Document {
                    title,
                    text: Arc::from(text),
                    at_ms,
                });
            }
        }
        "ContextCompaction" => out.push(CodexRecord::Compacted { at_ms }),
        kind if NOT_TOOLS.contains(&kind) || kind.is_empty() => {}
        _ => {
            let Some(id) = item.id.clone().filter(|id| !id.is_empty()) else {
                return;
            };
            let ended = completed_ms.or(at_ms).unwrap_or_default();
            let started = started_ms.unwrap_or(ended).min(ended);
            let failed = matches!(
                item.status.as_deref(),
                Some("failed" | "declined" | "error")
            ) || item.exit_code.is_some_and(|code| code != 0);
            let (name, detail) = item_label(&kind, &item);
            out.push(CodexRecord::ToolCompleted {
                id: Arc::from(id),
                name: Arc::from(name),
                detail,
                started_ms: started,
                ended_ms: ended,
                failed,
            });
        }
    }
}

fn item_label(kind: &str, item: &RawItem) -> (String, Option<Arc<str>>) {
    match kind {
        "CommandExecution" => {
            let parsed = item
                .parsed_cmd
                .as_ref()
                .and_then(|commands| commands.first());
            let detail = match parsed {
                Some(command) if command.kind.as_deref() == Some("read") => command
                    .path
                    .as_deref()
                    .map(|path| format!("read {}", short_path(path))),
                Some(command) => command.cmd.clone(),
                None => match &item.command {
                    Some(Value::Array(parts)) => {
                        parts.last().and_then(Value::as_str).map(str::to_owned)
                    }
                    Some(Value::String(command)) => Some(command.clone()),
                    _ => None,
                },
            };
            (
                "shell".to_owned(),
                detail.and_then(|text| arc_note(&text, TOOL_DETAIL_CHARS)),
            )
        }
        "McpToolCall" => {
            let server = item.server.as_deref().unwrap_or("mcp");
            let tool = item.tool.as_deref().unwrap_or("call");
            (format!("{server}.{tool}"), None)
        }
        "Extension" => (
            item.extension_kind
                .clone()
                .or_else(|| item.kind_name.clone())
                .unwrap_or_else(|| "extension".to_owned()),
            None,
        ),
        other => (other.to_owned(), None),
    }
}

/// Apply a rollout record to the tracker.
pub fn apply(tracker: &mut PlanTracker, record: CodexRecord) {
    match record {
        CodexRecord::Session { id, cwd, branch } => {
            if tracker.session.id.as_deref() != Some(&*id) {
                let project = cwd.as_deref().and_then(|cwd| {
                    Path::new(cwd)
                        .file_name()
                        .map(|name| Arc::from(name.to_string_lossy().as_ref()))
                });
                tracker.reset(SessionInfo {
                    id: Some(id),
                    title: None,
                    project,
                    branch,
                    cwd,
                    first_prompt: None,
                    started_ms: None,
                });
            }
        }
        CodexRecord::Prompt { text, at_ms } => tracker.prompt(text.as_deref(), at_ms),
        CodexRecord::TurnStarted { at_ms } => tracker.turn_started(at_ms),
        CodexRecord::TurnEnded { at_ms } => {
            tracker.close_open_tools(at_ms);
            tracker.turn_ended(at_ms);
        }
        CodexRecord::Plan { seq, at_ms, items } => {
            tracker.activity(at_ms, false);
            tracker.plan_op(seq, at_ms, PlanOp::Snapshot { items });
        }
        CodexRecord::ToolStarted {
            id,
            name,
            detail,
            at_ms,
        } => tracker.tool_started(id, name, detail, at_ms, false),
        CodexRecord::ToolEnded { id, at_ms, failed } => tracker.tool_ended(&id, at_ms, failed),
        CodexRecord::ToolCompleted {
            id,
            name,
            detail,
            started_ms,
            ended_ms,
            failed,
        } => tracker.tool_completed(id, name, detail, started_ms, ended_ms, failed, false),
        CodexRecord::Document { title, text, at_ms } => {
            tracker.set_document(PlanDocument::Text { title, text });
            tracker.checkpoint(CheckpointKind::PlanProposed, None, at_ms);
        }
        CodexRecord::Compacted { at_ms } => {
            tracker.checkpoint(CheckpointKind::Compacted, None, at_ms);
        }
    }
}

/// Where a Codex session runs, for the stamps of its Brain events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexPlace {
    pub id: Option<Arc<str>>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
}

/// The kind of activity a Codex tool is, by Codex's own names.
pub fn codex_tool_kind(name: &str) -> ActivityKind {
    match name {
        "shell" | "exec" | "exec_command" | "local_shell" | "CommandExecution" => {
            ActivityKind::Running
        }
        "apply_patch" | "FileChange" => ActivityKind::Editing,
        "web_search" | "WebSearch" => ActivityKind::Researching,
        "view_image" | "read_file" => ActivityKind::Reading,
        PLAN_TOOL => ActivityKind::Planning,
        "spawn_agent" | "send_message" => ActivityKind::Delegating,
        other => tool_kind(other),
    }
}

/// A rollout record as the events a Claude transcript gives, so the Brain's
/// lanes take Codex sessions the same way. A plan document has no event.
pub fn brain_events(record: &CodexRecord, place: &mut CodexPlace) -> Vec<SessionEvent> {
    let stamp = |at_ms: Option<i64>, place: &CodexPlace| Stamp {
        at_ms,
        cwd: place.cwd.clone(),
        branch: place.branch.clone(),
        subagent: false,
    };
    let activity = |kind, tool: Option<&str>, id: Option<&Arc<str>>, stamp, stop| {
        SessionEvent::Activity(AgentActivity {
            kind,
            tool: tool.map(str::to_owned),
            usage: None,
            model: None,
            message_id: None,
            stamp,
            detail: ActivityDetail {
                tool_use_id: id.cloned(),
                stop_reason: stop,
                ..ActivityDetail::default()
            },
        })
    };
    let ended = |id: &Arc<str>, failed: bool, stamp: Stamp| {
        if failed {
            activity(ActivityKind::Error, None, Some(id), stamp, None)
        } else {
            SessionEvent::Signal {
                kind: SignalKind::ToolDone {
                    tool_use_id: id.clone(),
                },
                stamp,
            }
        }
    };
    let detail = |id: &Arc<str>, detail: &Option<Arc<str>>, stamp: Stamp| {
        detail.clone().map(|detail| {
            SessionEvent::Plan(Arc::new(PlanRecord {
                kind: PlanRecordKind::ToolDetail {
                    tool_use_id: id.clone(),
                    detail,
                },
                stamp,
                seq: 0,
            }))
        })
    };
    match record {
        CodexRecord::Session { id, cwd, branch } => {
            place.id = Some(id.clone());
            place.cwd = cwd.as_deref().map(str::to_owned);
            place.branch = branch.as_deref().map(str::to_owned);
            Vec::new()
        }
        CodexRecord::Prompt { text, at_ms } => vec![SessionEvent::Prompt(Prompt {
            text: text.as_deref().unwrap_or_default().to_owned(),
            stamp: stamp(*at_ms, &*place),
        })],
        CodexRecord::TurnStarted { .. } | CodexRecord::Document { .. } => Vec::new(),
        CodexRecord::TurnEnded { at_ms } => vec![activity(
            ActivityKind::Responding,
            None,
            None,
            stamp(*at_ms, &*place),
            Some(StopReason::EndTurn),
        )],
        CodexRecord::Plan { seq, at_ms, items } => vec![
            activity(
                ActivityKind::Planning,
                Some(PLAN_TOOL),
                None,
                stamp(*at_ms, &*place),
                None,
            ),
            SessionEvent::Plan(Arc::new(PlanRecord {
                kind: PlanRecordKind::Snapshot {
                    items: items.clone(),
                },
                stamp: stamp(*at_ms, &*place),
                seq: *seq,
            })),
        ],
        CodexRecord::ToolStarted {
            id,
            name,
            detail: text,
            at_ms,
        } => {
            let mut out = vec![activity(
                codex_tool_kind(name),
                Some(name),
                Some(id),
                stamp(*at_ms, &*place),
                None,
            )];
            out.extend(detail(id, text, stamp(*at_ms, &*place)));
            out
        }
        CodexRecord::ToolEnded { id, at_ms, failed } => {
            vec![ended(id, *failed, stamp(*at_ms, &*place))]
        }
        CodexRecord::ToolCompleted {
            id,
            name,
            detail: text,
            started_ms,
            ended_ms,
            failed,
        } => {
            let mut out = vec![activity(
                codex_tool_kind(name),
                Some(name),
                Some(id),
                stamp(Some(*started_ms), &*place),
                None,
            )];
            out.extend(detail(id, text, stamp(Some(*started_ms), &*place)));
            out.push(ended(id, *failed, stamp(Some(*ended_ms), &*place)));
            out
        }
        CodexRecord::Compacted { at_ms } => vec![activity(
            ActivityKind::Compacted,
            None,
            None,
            stamp(*at_ms, &*place),
            None,
        )],
    }
}

/// Plain rollouts in the two newest day folders written within `within`,
/// newest first: the Codex sessions running now.
pub fn recent_rollouts(sessions: &Path, within: Duration) -> Vec<(PathBuf, SystemTime)> {
    let newest_dirs = |dir: &Path, count: usize| -> Vec<PathBuf> {
        let mut names = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        names.sort();
        names.into_iter().rev().take(count).collect()
    };
    let mut days = Vec::new();
    for year in newest_dirs(sessions, 2) {
        for month in newest_dirs(&year, 2) {
            days.extend(newest_dirs(&month, 2));
        }
    }
    days.sort();
    let mut found = days
        .into_iter()
        .rev()
        .take(2)
        .flat_map(|day| fs::read_dir(day).into_iter().flatten().flatten())
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("rollout-") && name.ends_with(".jsonl")
        })
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            let fresh = modified.elapsed().map_or(true, |age| age <= within);
            fresh.then(|| (entry.path(), modified))
        })
        .collect::<Vec<_>>();
    found.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    found
}

/// The title Codex gave a thread, from the end of its session index.
pub fn thread_title(home: &Path, id: &str) -> Option<Arc<str>> {
    let path = home.join("session_index.jsonl");
    let mut file = fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(INDEX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(INDEX_TAIL_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .rev()
        .filter(|line| line.contains(id))
        .find_map(|line| {
            let value = serde_json::from_str::<Value>(line).ok()?;
            (value.get("id")?.as_str()? == id)
                .then(|| value.get("thread_name")?.as_str().map(str::to_owned))
                .flatten()
        })
        .and_then(|title| arc_note(&title, NOTE_CHARS))
}

/// The newest plain rollout in the two newest day folders, and when it was
/// written.
pub fn newest_rollout(sessions: &Path) -> Option<(PathBuf, SystemTime)> {
    let newest_dirs = |dir: &Path, count: usize| -> Vec<PathBuf> {
        let mut names = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        names.sort();
        names.into_iter().rev().take(count).collect()
    };
    let mut days = Vec::new();
    for year in newest_dirs(sessions, 2) {
        for month in newest_dirs(&year, 2) {
            days.extend(newest_dirs(&month, 2));
        }
    }
    days.sort();
    days.into_iter()
        .rev()
        .take(2)
        .flat_map(|day| fs::read_dir(day).into_iter().flatten().flatten())
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("rollout-") && name.ends_with(".jsonl")
        })
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((entry.path(), modified))
        })
        .max_by_key(|(_, modified)| *modified)
}

pub enum CodexCommand {
    /// Read only while someone watches.
    Active(bool),
    /// Follow this rollout and stay on it (`Some`), or go back to the newest
    /// one (`None`).
    Follow(Option<PathBuf>),
    Shutdown,
}

pub enum CodexReport {
    /// A new rollout is followed; its title, when Codex named it.
    Following {
        path: PathBuf,
        title: Option<Arc<str>>,
    },
    Records(Vec<CodexRecord>),
}

pub struct CodexReader {
    commands: Sender<CodexCommand>,
    reports: Receiver<CodexReport>,
}

impl CodexReader {
    pub fn spawn(home: PathBuf) -> std::io::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (report_tx, reports) = mpsc::channel();
        thread::Builder::new()
            .name("exepert-plan-codex".to_owned())
            .spawn(move || run(home, command_rx, report_tx))?;
        Ok(Self { commands, reports })
    }

    pub fn send(&self, command: CodexCommand) {
        let _ = self.commands.send(command);
    }

    pub fn try_iter(&self) -> impl Iterator<Item = CodexReport> + '_ {
        self.reports.try_iter()
    }
}

impl Drop for CodexReader {
    fn drop(&mut self) {
        let _ = self.commands.send(CodexCommand::Shutdown);
    }
}

struct Followed {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
    skipping: bool,
    last_growth: Instant,
}

fn run(home: PathBuf, commands: Receiver<CodexCommand>, reports: Sender<CodexReport>) {
    let sessions = home.join("sessions");
    let mut active = false;
    let mut followed: Option<Followed> = None;
    let mut last_discover: Option<Instant> = None;
    // A rollout the user chose to follow; no switching while set.
    let mut pinned: Option<PathBuf> = None;
    loop {
        loop {
            match commands.try_recv() {
                Ok(CodexCommand::Active(on)) => active = on,
                Ok(CodexCommand::Follow(path)) => {
                    pinned = path;
                    last_discover = None;
                    if pinned.is_none() {
                        // Back to the newest: switch at once if it differs.
                        followed = None;
                    }
                }
                Ok(CodexCommand::Shutdown) | Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => break,
            }
        }
        if active {
            if last_discover.is_none_or(|last| last.elapsed() >= DISCOVER_INTERVAL) {
                last_discover = Some(Instant::now());
                let candidate = match &pinned {
                    Some(path) => fs::metadata(path)
                        .and_then(|meta| meta.modified())
                        .ok()
                        .map(|modified| (path.clone(), modified)),
                    None => newest_rollout(&sessions),
                };
                if let Some((path, modified)) = candidate {
                    let switch = match &followed {
                        None => true,
                        Some(current) if current.path == path => false,
                        Some(_) if pinned.is_some() => true,
                        Some(current) => {
                            let fresh = modified.elapsed().map_or(true, |age| age <= SWITCH_QUIET);
                            fresh && current.last_growth.elapsed() >= SWITCH_QUIET
                        }
                    };
                    if switch {
                        let title = path
                            .file_stem()
                            .and_then(|stem| stem.to_str())
                            .and_then(rollout_id)
                            .and_then(|id| thread_title(&home, id));
                        if reports
                            .send(CodexReport::Following {
                                path: path.clone(),
                                title,
                            })
                            .is_err()
                        {
                            return;
                        }
                        followed = Some(Followed {
                            path,
                            offset: 0,
                            pending: Vec::new(),
                            skipping: false,
                            last_growth: Instant::now(),
                        });
                    }
                }
            }
            if let Some(current) = followed.as_mut() {
                let records = read_new(current);
                if !records.is_empty() && reports.send(CodexReport::Records(records)).is_err() {
                    return;
                }
            }
        }
        thread::sleep(if active {
            POLL_INTERVAL
        } else {
            POLL_INTERVAL * 5
        });
    }
}

/// A plain rollout read from its start, then only what is appended: the
/// peek worker's reader for a Codex session.
pub struct RolloutTail(Followed);

impl RolloutTail {
    pub fn new(path: PathBuf) -> Self {
        Self(Followed {
            path,
            offset: 0,
            pending: Vec::new(),
            skipping: false,
            last_growth: Instant::now(),
        })
    }

    pub fn read_new(&mut self) -> Vec<CodexRecord> {
        read_new(&mut self.0)
    }
}

/// Every record of an archived (`.zst`) rollout, decoded as a stream; each
/// record's sequence is its line's offset in the decoded text.
pub fn read_archive(path: &Path) -> std::io::Result<Vec<CodexRecord>> {
    use std::io::{BufRead, BufReader};
    let mut source = BufReader::new(fs::File::open(path)?);
    let mut records = Vec::new();
    let mut offset = 0u64;
    let mut line = Vec::new();
    // An archive may hold several frames, one after another.
    while !source.fill_buf()?.is_empty() {
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(&mut source)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let mut lines = BufReader::new(&mut decoder);
        loop {
            line.clear();
            let read = lines.read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            if line.len() <= MAX_LINE_BYTES {
                let text = String::from_utf8_lossy(&line);
                records.extend(parse_line(text.trim_end_matches(['\r', '\n']), offset));
            }
            offset += read as u64;
        }
    }
    Ok(records)
}

/// The session id at the end of a rollout's name:
/// `rollout-2026-11-19T20-30-39-<uuid>`.
pub fn rollout_id(stem: &str) -> Option<&str> {
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    (id.len() == 36 && id.chars().filter(|character| *character == '-').count() == 4).then_some(id)
}

fn read_new(current: &mut Followed) -> Vec<CodexRecord> {
    let mut records = Vec::new();
    let Ok(mut file) = fs::File::open(&current.path) else {
        return records;
    };
    let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
        return records;
    };
    if length < current.offset {
        current.offset = 0;
        current.pending.clear();
        current.skipping = false;
    }
    if length == current.offset || file.seek(SeekFrom::Start(current.offset)).is_err() {
        return records;
    }
    current.last_growth = Instant::now();
    let mut chunk = vec![0; READ_CHUNK_BYTES];
    while current.offset < length {
        let wanted = ((length - current.offset) as usize).min(READ_CHUNK_BYTES);
        let read = match file.read(&mut chunk[..wanted]) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let chunk_start = current.offset;
        current.offset += read as u64;
        let mut rest = &chunk[..read];
        let mut consumed = 0u64;
        while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
            let (line, after) = rest.split_at(newline);
            rest = &after[1..];
            let line_end = chunk_start + consumed + newline as u64;
            consumed += newline as u64 + 1;
            if current.skipping {
                current.skipping = false;
                current.pending.clear();
                continue;
            }
            let (bytes, start) = if current.pending.is_empty() {
                (line.to_vec(), line_end - line.len() as u64)
            } else {
                let mut joined = std::mem::take(&mut current.pending);
                let start = line_end - (joined.len() + line.len()) as u64;
                joined.extend_from_slice(line);
                (joined, start)
            };
            records.extend(parse_line(&String::from_utf8_lossy(&bytes), start));
        }
        if !current.skipping {
            current.pending.extend_from_slice(rest);
            if current.pending.len() > MAX_LINE_BYTES {
                current.pending.clear();
                current.skipping = true;
            }
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{AgentKind, Status};
    use crate::plan_records::ItemStatus;

    const FIXTURE: &str = include_str!("../tests/fixtures/codex-plan-rollout.jsonl");

    fn replay() -> PlanTracker {
        let mut tracker = PlanTracker::new(AgentKind::Codex);
        let mut offset = 0u64;
        for line in FIXTURE.lines() {
            for record in parse_line(line, offset) {
                apply(&mut tracker, record);
            }
            offset += line.len() as u64 + 1;
        }
        tracker
    }

    #[test]
    fn brain_events_carry_the_same_plan_and_tools_as_the_rollout() {
        // The Brain's lanes read Codex through brain_events and the Claude
        // path; the plan and tool calls must come out as the reader's do.
        let mut place = CodexPlace::default();
        let mut tracker = PlanTracker::new(AgentKind::Codex);
        let mut offset = 0u64;
        let mut events = Vec::new();
        for line in FIXTURE.lines() {
            for record in parse_line(line, offset) {
                events.extend(brain_events(&record, &mut place));
            }
            offset += line.len() as u64 + 1;
        }
        for event in &events {
            crate::claude_code::plan::observe(&mut tracker, event);
        }
        let direct = replay();
        assert_eq!(place.branch.as_deref(), Some("main"));
        let steps = |tracker: &PlanTracker| {
            tracker
                .current_run()
                .map(|run| {
                    run.steps
                        .iter()
                        .map(|step| (step.text.clone(), step.status))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        assert_eq!(steps(&tracker), steps(&direct));
        assert_eq!(tracker.tools().len(), direct.tools().len());
        assert!(events.iter().any(|event| matches!(
            event,
            SessionEvent::Activity(activity)
                if activity.detail.stop_reason == Some(StopReason::EndTurn)
        )));
        assert_eq!(codex_tool_kind("exec_command"), ActivityKind::Running);
        assert_eq!(codex_tool_kind("apply_patch"), ActivityKind::Editing);
    }

    #[test]
    fn a_rollout_replays_its_plan_snapshots() {
        let tracker = replay();
        assert_eq!(
            tracker.session.id.as_deref(),
            Some("01a1f3c9-9d4f-78a1-bff0-42df78d44952")
        );
        assert_eq!(tracker.session.branch.as_deref(), Some("main"));
        let run = tracker.current_run().unwrap();
        let statuses = run.steps.iter().map(|step| step.status).collect::<Vec<_>>();
        assert_eq!(
            statuses,
            [
                ItemStatus::Completed,
                ItemStatus::InProgress,
                ItemStatus::Pending
            ]
        );
        assert!(run.steps[0].ended_ms.is_some());
        assert!(run.steps[1].started_ms.is_some());
    }

    #[test]
    fn commands_and_calls_become_tool_calls() {
        let tracker = replay();
        let shell = tracker
            .tools()
            .iter()
            .find(|tool| &*tool.name == "shell")
            .unwrap();
        assert_eq!(shell.detail.as_deref(), Some("read …/src/atlas/window.rs"));
        assert_eq!(shell.ended_ms.unwrap() - shell.started_ms, 400);
        let failed = tracker.tools().iter().find(|tool| tool.failed).unwrap();
        assert_eq!(failed.detail.as_deref(), Some("cargo test"));
        let exec = tracker
            .tools()
            .iter()
            .find(|tool| &*tool.name == "exec")
            .unwrap();
        assert!(exec.ended_ms.is_some());
        assert!(
            matches!(tracker.document, Some(PlanDocument::Text { ref title, .. }) if &**title == "Plan tracker")
        );
        assert_eq!(tracker.status(i64::MAX / 2), Status::Paused);
        assert_eq!(
            tracker.session.first_prompt.as_deref(),
            Some("Build the plan tracker")
        );
    }

    #[test]
    fn rollout_ids_come_from_the_file_name() {
        assert_eq!(
            rollout_id("rollout-2026-11-19T20-30-39-01a1f3c9-9d4f-78a1-bff0-42df78d44952"),
            Some("01a1f3c9-9d4f-78a1-bff0-42df78d44952")
        );
        assert_eq!(rollout_id("short"), None);
    }

    #[test]
    fn the_newest_plain_rollout_is_followed() {
        let root = crate::claude_code::sessions::tests::scratch_dir("codex-rollouts");
        let old_day = root.join("2026").join("11").join("18");
        let new_day = root.join("2026").join("11").join("19");
        fs::create_dir_all(&old_day).unwrap();
        fs::create_dir_all(&new_day).unwrap();
        fs::write(old_day.join("rollout-a.jsonl"), "{}\n").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(new_day.join("rollout-b.jsonl.zst"), "x").unwrap();
        fs::write(new_day.join("rollout-c.jsonl"), "{}\n").unwrap();
        let (path, _) = newest_rollout(&root).unwrap();
        assert!(path.ends_with("rollout-c.jsonl"));
        let _ = fs::remove_dir_all(&root);
    }
}
