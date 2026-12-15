//! Claude Code transcript records that the Live Diff window renders.
//!
//! Claude Code appends one JSON record per line to
//! `~/.claude/projects/<cwd-slug>/<session-id>.jsonl`. The shapes that matter
//! here: typed prompts, Edit/Write tool results carrying a `structuredPatch`,
//! session titles, assistant turns (what the agent does, for the Brain), and a
//! few signals about the turn: tool results, interrupts, API retries and
//! compaction. Lines are pre-filtered by unescaped substrings, and the records
//! that are read skip their large parts (reply text, tool input and output);
//! a thinking block is read only up to the Brain's snippet.
//!
//! [`parse_events`] also reads what the TASKS tab and the Git window need:
//! the shell commands the agent runs (scrubbed and capped), the background
//! tasks it starts, and the `<task-notification>`s that report them done.
//! Claude Code's `api-request*` records repeat whole prompts and are never
//! parsed.

use crate::plan_records::{self, PlanRecord, ToolFields};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::{
    fmt, fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    sync::Arc,
};

pub const MAX_PROMPT_CHARS: usize = 200;
pub const REDACTED_LINE: &str = "•••• redacted";

const EDIT_MARKER: &str = "\"structuredPatch\"";
const USER_MARKER: &str = "\"type\":\"user\"";
const TOOL_RESULT_MARKER: &str = "\"tool_use_id\"";
const TITLE_MARKER: &str = "\"type\":\"custom-title\"";
const ASSISTANT_MARKER: &str = "\"type\":\"assistant\"";
const TOOL_ERROR_MARKER: &str = "\"is_error\":true";
const COMPACT_MARKER: &str = "\"isCompactSummary\":true";
const INTERRUPT_MARKER: &str = "[Request interrupted by user";
const SYSTEM_MARKER: &str = "\"type\":\"system\"";
const API_ERROR_MARKER: &str = "\"subtype\":\"api_error\"";
const COMPACT_BOUNDARY_MARKER: &str = "\"subtype\":\"compact_boundary\"";
/// Background launches: a shell task's id, or an agent started async.
const BACKGROUND_TASK_MARKER: &str = "\"backgroundTaskId\"";
const ASYNC_AGENT_MARKER: &str = "\"async_launched\"";
/// Task notifications arrive in a queue operation (always), and sometimes in
/// a queued-command attachment or a user turn.
const TASK_NOTIFICATION_MARKER: &str = "<task-notification>";
const QUEUE_OPERATION_MARKER: &str = "\"type\":\"queue-operation\"";
const QUEUED_COMMAND_MARKER: &str = "\"type\":\"queued_command\"";
/// `api-request-shape` and `api-request-blob` records carry whole prompts,
/// task notifications included; their type sits at the start of the line.
const API_REQUEST_MARKER: &str = "\"type\":\"api-request";
const API_REQUEST_PREFIX_BYTES: usize = 64;
/// Shell tools whose `command` input is read.
const COMMAND_TOOLS: [&str; 3] = ["Bash", "PowerShell", "Monitor"];
/// How much of a command is read, and how much is kept once scrubbed.
const COMMAND_CAPTURE: usize = 4 * 1024;
pub const COMMAND_BYTES: usize = 2 * 1024;
/// How much of a command's description or a task summary is kept.
pub const TASK_TEXT_CHARS: usize = 200;

/// The most of a thinking block the Brain shows: about 25 lines in its HUD
/// reader. At most this much per thinking record stays in a hub's history.
pub const THOUGHT_CHARS: usize = 1_600;
/// How much of a thinking block is read: a little more than the snippet,
/// since whitespace runs fold away.
const THOUGHT_CAPTURE: usize = 2_000;
/// What a scrubbed credential reads as.
pub const SCRUBBED: &str = "••••";

/// Harness-generated user turns that are not the person's own words.
const SKIPPED_PROMPT_PREFIXES: [&str; 11] = [
    "<command-name>",
    "<command-message>",
    "<local-command",
    "<task-notification>",
    "<ci-monitor-event>",
    "<side-sessions-event>",
    "<bash-",
    "<user-prompt-submit-hook>",
    "[Request interrupted",
    "Caveat:",
    "This session is being continued",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Removed,
    Added,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    /// `Write` of a new file.
    Create,
    /// `Write` over an existing file.
    Update,
    /// `Edit` string replacement.
    Edit,
}

/// Where and when a record was written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stamp {
    pub at_ms: Option<i64>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub subagent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdit {
    pub path: String,
    pub kind: EditKind,
    pub hunks: Vec<Hunk>,
    pub stamp: Stamp,
    pub redacted: bool,
    /// Where the record sits in its transcript, so the full file text can be
    /// read back for highlighting without being held in memory.
    pub source: Option<RecordSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordSource {
    pub path: PathBuf,
    pub offset: u64,
    pub len: u64,
}

#[derive(Deserialize)]
struct RawSourceRecord {
    #[serde(rename = "toolUseResult")]
    tool_use_result: RawSourceResult,
}

#[derive(Deserialize)]
struct RawSourceResult {
    #[serde(rename = "originalFile", default)]
    original_file: Option<String>,
    #[serde(default)]
    content: Option<Value>,
}

/// The text before and after an edit, as recorded in the transcript.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SourceTexts {
    pub before: Option<String>,
    pub after: Option<String>,
}

/// The file text before and, for a Write, after the edit, read back from
/// the transcript record. Never called for redacted files.
pub fn read_source_texts(source: &RecordSource) -> Option<SourceTexts> {
    let mut file = fs::File::open(&source.path).ok()?;
    file.seek(SeekFrom::Start(source.offset)).ok()?;
    let mut line = vec![0; usize::try_from(source.len).ok()?];
    file.read_exact(&mut line).ok()?;
    let record = serde_json::from_slice::<RawSourceRecord>(&line).ok()?;
    let result = record.tool_use_result;
    Some(SourceTexts {
        before: result.original_file,
        after: result
            .content
            .as_ref()
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

impl FileEdit {
    pub fn added(&self) -> usize {
        self.count(LineKind::Added)
    }

    pub fn removed(&self) -> usize {
        self.count(LineKind::Removed)
    }

    fn count(&self, kind: LineKind) -> usize {
        self.hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .filter(|line| line.kind == kind)
            .count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub stamp: Stamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    Prompt(Prompt),
    Edit(Arc<FileEdit>),
    Title(String),
    /// What the agent is doing, for the brain view.
    Activity(AgentActivity),
    /// Something about the turn that is not an activity: a tool finishing,
    /// an interrupt, an API retry, a compaction.
    Signal {
        kind: SignalKind,
        stamp: Stamp,
    },
    /// A shell command the agent ran, for the Git window's timeline and the
    /// TASKS tab. Only [`parse_events`] yields it.
    Command(Arc<ShellCommand>),
    /// A background task started or reported back. Only [`parse_events`]
    /// yields it.
    Task(TaskEvent),
    /// A plan or progress record for the PLAN tracker. Only [`parse_events`]
    /// yields it.
    Plan(Arc<PlanRecord>),
}

impl SessionEvent {
    pub fn at_ms(&self) -> Option<i64> {
        self.stamp().and_then(|stamp| stamp.at_ms)
    }

    /// Where and when the record was written; titles carry none.
    pub fn stamp(&self) -> Option<&Stamp> {
        match self {
            Self::Prompt(prompt) => Some(&prompt.stamp),
            Self::Edit(edit) => Some(&edit.stamp),
            Self::Title(_) => None,
            Self::Activity(activity) => Some(&activity.stamp),
            Self::Signal { stamp, .. } => Some(stamp),
            Self::Command(command) => Some(&command.stamp),
            Self::Task(TaskEvent::Started(start)) => Some(&start.stamp),
            Self::Task(TaskEvent::Finished(finish)) => Some(&finish.stamp),
            Self::Plan(record) => Some(&record.stamp),
        }
    }
}

/// A Bash, PowerShell or Monitor call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommand {
    pub tool_use_id: Arc<str>,
    pub tool: Arc<str>,
    /// Credentials scrubbed, at most [`COMMAND_BYTES`].
    pub command: Arc<str>,
    /// The agent's own one-line description, scrubbed and capped.
    pub description: Option<Arc<str>>,
    /// Started with `run_in_background`.
    pub background: bool,
    /// [`command_fingerprint`] of the command as the agent wrote it, so the
    /// TASKS tab can find its process without keeping the raw text.
    pub fingerprint: u64,
    pub stamp: Stamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEvent {
    Started(Arc<TaskStart>),
    Finished(Arc<TaskFinish>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKind {
    /// A `run_in_background` shell command.
    Shell,
    /// A subagent launched to run on its own.
    Agent,
}

/// A background task Claude Code started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStart {
    pub task_id: Arc<str>,
    pub tool_use_id: Option<Arc<str>>,
    pub kind: TaskKind,
    /// Where the task writes its output. It sits in a temp folder whose name
    /// cannot be derived, so it is read from the transcript.
    pub output_path: Option<String>,
    /// An agent's description; a shell task's comes with its command.
    pub description: Option<Arc<str>>,
    pub stamp: Stamp,
}

/// How a task notification says the task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskOutcome {
    Completed,
    Failed,
    Killed,
    Stopped,
    Other,
}

impl TaskOutcome {
    fn parse(value: &str) -> Self {
        match value.trim() {
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "killed" => Self::Killed,
            "stopped" => Self::Stopped,
            _ => Self::Other,
        }
    }
}

/// What a `<usage>` block reports for an agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskUsage {
    pub total_tokens: Option<u64>,
    pub tool_uses: Option<u64>,
    pub duration_ms: Option<u64>,
}

/// A `<task-notification>`. Agents notify each time they stop, so the same
/// task can report more than once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFinish {
    pub task_id: Arc<str>,
    pub tool_use_id: Option<Arc<str>>,
    pub output_path: Option<String>,
    pub outcome: TaskOutcome,
    /// The one-line summary, scrubbed and capped. The agent's result text is
    /// never read.
    pub summary: Arc<str>,
    /// The `exit code N` in a shell task's summary.
    pub exit_code: Option<i32>,
    pub usage: Option<TaskUsage>,
    pub stamp: Stamp,
}

/// Why the model stopped writing a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    PauseTurn,
    Refusal,
    Other,
}

impl StopReason {
    fn parse(value: &str) -> Self {
        match value {
            "end_turn" => Self::EndTurn,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "stop_sequence" => Self::StopSequence,
            "pause_turn" => Self::PauseTurn,
            "refusal" => Self::Refusal,
            _ => Self::Other,
        }
    }
}

/// What failed when the API was retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReason {
    Network,
    RateLimit,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalKind {
    /// A tool call finished without an error.
    ToolDone { tool_use_id: Arc<str> },
    /// The user stopped the response.
    Interrupted,
    /// An API call failed; this is retry `attempt` of `max`.
    ApiRetry {
        attempt: u32,
        max: u32,
        reason: RetryReason,
    },
    /// The conversation was compacted, with this many tokens of context just
    /// before; `auto` when Claude Code did it on its own.
    CompactBoundary { pre_tokens: u64, auto: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivityKind {
    Thinking,
    /// Writing a reply.
    Responding,
    /// Plans, todo lists and questions to the user.
    Planning,
    /// Reading and searching files.
    Reading,
    /// Searching or fetching the web.
    Researching,
    Editing,
    /// Running shell commands.
    Running,
    /// Handing work to a subagent or another session.
    Delegating,
    /// Any other tool, such as an MCP server.
    Tool,
    /// A tool call failed.
    Error,
    /// The conversation was compacted into a summary.
    Compacted,
}

/// The kind of activity a tool call is.
pub fn tool_kind(name: &str) -> ActivityKind {
    match name {
        "Read" | "Grep" | "Glob" | "LS" | "NotebookRead" => ActivityKind::Reading,
        "WebSearch" | "WebFetch" => ActivityKind::Researching,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ActivityKind::Editing,
        "Bash" | "PowerShell" | "BashOutput" | "KillShell" | "Monitor" => ActivityKind::Running,
        "Agent" | "Task" | "SendMessage" => ActivityKind::Delegating,
        "TodoWrite" | "EnterPlanMode" | "ExitPlanMode" | "AskUserQuestion" => {
            ActivityKind::Planning
        }
        name if name.ends_with("__update_plan") => ActivityKind::Planning,
        name if name.contains("start_session") => ActivityKind::Delegating,
        _ => ActivityKind::Tool,
    }
}

/// Tokens reported with an assistant turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Everything the model read: input plus cache reads and writes.
    pub context: u64,
    pub output: u64,
    pub thinking: u64,
    /// The three parts of `context`.
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentActivity {
    pub kind: ActivityKind,
    pub tool: Option<String>,
    pub usage: Option<TokenUsage>,
    pub model: Option<String>,
    /// The API message it came from. One response spans several records
    /// that repeat its usage.
    pub message_id: Option<String>,
    pub stamp: Stamp,
    pub detail: ActivityDetail,
}

/// The rest of what an assistant record says, for the Brain's HUD.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityDetail {
    /// The start of a thinking block: at most [`THOUGHT_CHARS`], one line
    /// per line of text with its spaces folded, anything that looks like a
    /// credential scrubbed. The user chose to see this; the HUD can mask or
    /// hide it.
    pub thought: Option<Arc<str>>,
    pub stop_reason: Option<StopReason>,
    /// The tool call's id, which its result names.
    pub tool_use_id: Option<Arc<str>>,
}

#[derive(Deserialize)]
struct RawAssistantRecord {
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
    message: RawAssistantMessage,
}

#[derive(Deserialize)]
struct RawAssistantMessage {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    content: Vec<RawBlock>,
    #[serde(default)]
    usage: Option<RawUsage>,
    #[serde(default)]
    stop_reason: Option<String>,
}

/// One content block; its text is skipped, and of a tool's input only a
/// shell command's few fields are read.
#[derive(Deserialize)]
struct RawBlock {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    name: Option<String>,
    /// A tool call's id.
    #[serde(default)]
    id: Option<String>,
    /// A thinking block's text, read only as far as the snippet needs.
    #[serde(default)]
    thinking: Option<CappedText>,
    #[serde(default)]
    input: LenientInput,
}

/// The fields of a shell call's input. Other tools' inputs have other
/// fields, which are skipped; an input or field of an unexpected type reads
/// as absent rather than failing the record.
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawToolInput {
    command: LenientText,
    description: LenientText,
    run_in_background: LenientBool,
    // What the PLAN tracker reads: plan tools' fields and a few tools' targets.
    file_path: LenientText,
    pattern: LenientText,
    url: LenientText,
    query: LenientText,
    title: LenientText,
    recap: LenientText,
    ask: LenientText,
    scope: LenientText,
    #[serde(rename = "planFilePath")]
    plan_file_path: LenientText,
    advance: LenientBool,
    blocked: LenientBool,
    items: Option<Value>,
    todos: Option<Value>,
    done: Option<Value>,
    start: Option<Value>,
}

impl RawToolInput {
    fn plan_fields(&self) -> ToolFields<'_> {
        ToolFields {
            command: self.command.0.as_deref(),
            description: self.description.0.as_deref(),
            file_path: self.file_path.0.as_deref(),
            pattern: self.pattern.0.as_deref(),
            url: self.url.0.as_deref(),
            query: self.query.0.as_deref(),
            title: self.title.0.as_deref(),
            recap: self.recap.0.as_deref(),
            ask: self.ask.0.as_deref(),
            scope: self.scope.0.as_deref(),
            plan_file_path: self.plan_file_path.0.as_deref(),
            advance: self.advance.0,
            blocked: self.blocked.0,
            items: self.items.as_ref(),
            todos: self.todos.as_ref(),
            done: self.done.as_ref(),
            start: self.start.as_ref(),
        }
    }
}

/// A tool input that is not an object reads as an empty one.
#[derive(Default)]
struct LenientInput(RawToolInput);

impl<'de> Deserialize<'de> for LenientInput {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Lenient;
        impl<'de> serde::de::Visitor<'de> for Lenient {
            type Value = LenientInput;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any value")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<LenientInput, A::Error> {
                RawToolInput::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(LenientInput)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<LenientInput, A::Error> {
                skip_seq(seq).map(|()| LenientInput::default())
            }
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<LenientInput, E> {
                Ok(LenientInput::default())
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<LenientInput, E> {
                Ok(LenientInput::default())
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<LenientInput, E> {
                Ok(LenientInput::default())
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<LenientInput, E> {
                Ok(LenientInput::default())
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<LenientInput, E> {
                Ok(LenientInput::default())
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<LenientInput, E> {
                Ok(LenientInput::default())
            }
        }
        deserializer.deserialize_any(Lenient)
    }
}

/// A string read up to [`COMMAND_CAPTURE`] characters with the
/// [`command_fingerprint`] of all of it, or nothing when the value is not a
/// string.
#[derive(Default)]
struct LenientText(Option<String>, u64);

/// A boolean, or `false` when the value is anything else.
#[derive(Default)]
struct LenientBool(bool);

/// Skips any value; used by the lenient readers for unexpected types.
fn skip_map<'de, A: serde::de::MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map
        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
        .is_some()
    {}
    Ok(())
}

fn skip_seq<'de, A: serde::de::SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
    Ok(())
}

impl<'de> Deserialize<'de> for LenientText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Lenient;
        impl<'de> serde::de::Visitor<'de> for Lenient {
            type Value = LenientText;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any value")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<LenientText, E> {
                Ok(LenientText(
                    Some(value.chars().take(COMMAND_CAPTURE).collect()),
                    command_fingerprint(value),
                ))
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<LenientText, E> {
                Ok(LenientText::default())
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<LenientText, E> {
                Ok(LenientText::default())
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<LenientText, E> {
                Ok(LenientText::default())
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<LenientText, E> {
                Ok(LenientText::default())
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<LenientText, E> {
                Ok(LenientText::default())
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<LenientText, A::Error> {
                skip_map(map).map(|()| LenientText::default())
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<LenientText, A::Error> {
                skip_seq(seq).map(|()| LenientText::default())
            }
        }
        deserializer.deserialize_any(Lenient)
    }
}

impl<'de> Deserialize<'de> for LenientBool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Lenient;
        impl<'de> serde::de::Visitor<'de> for Lenient {
            type Value = LenientBool;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any value")
            }
            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<LenientBool, E> {
                Ok(LenientBool(value))
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<LenientBool, E> {
                Ok(LenientBool(value == "true"))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<LenientBool, E> {
                Ok(LenientBool(false))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<LenientBool, E> {
                Ok(LenientBool(false))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<LenientBool, E> {
                Ok(LenientBool(false))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<LenientBool, E> {
                Ok(LenientBool(false))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<LenientBool, A::Error> {
                skip_map(map).map(|()| LenientBool(false))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<LenientBool, A::Error> {
                skip_seq(seq).map(|()| LenientBool(false))
            }
        }
        deserializer.deserialize_any(Lenient)
    }
}

/// A stable 64-bit FNV-1a hash of a command, surrounding whitespace
/// ignored. It identifies a running command without storing its text.
pub fn command_fingerprint(raw: &str) -> u64 {
    raw.trim()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

/// A command for display: scrubbed, then cut to [`COMMAND_BYTES`] at a
/// character boundary.
pub fn command_text(raw: &str) -> String {
    let scrubbed = scrub_credentials(raw.trim());
    if scrubbed.len() <= COMMAND_BYTES {
        return scrubbed;
    }
    let mut end = COMMAND_BYTES - '…'.len_utf8();
    while !scrubbed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &scrubbed[..end])
}

/// A one-line label: whitespace folded, scrubbed, at most
/// [`TASK_TEXT_CHARS`].
pub fn task_text(raw: &str) -> String {
    let folded = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let scrubbed = scrub_credentials(&folded);
    let mut chars = scrubbed.chars();
    let mut text = chars.by_ref().take(TASK_TEXT_CHARS).collect::<String>();
    if chars.next().is_some() {
        text.push('…');
    }
    text
}

/// A string read only up to [`THOUGHT_CAPTURE`] characters.
struct CappedText(String);

impl<'de> Deserialize<'de> for CappedText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Capped;
        impl serde::de::Visitor<'_> for Capped {
            type Value = CappedText;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a string")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<CappedText, E> {
                Ok(CappedText(value.chars().take(THOUGHT_CAPTURE).collect()))
            }
        }
        deserializer.deserialize_str(Capped)
    }
}

/// The start of a thought for the HUD: its line breaks kept (blank lines
/// dropped), spaces inside a line folded, credentials scrubbed, at most
/// [`THOUGHT_CHARS`]. `None` when it is empty.
pub fn thought_snippet(raw: &str) -> Option<Arc<str>> {
    let folded = raw
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if folded.is_empty() {
        return None;
    }
    let scrubbed = scrub_credentials(&folded);
    let mut snippet: String = scrubbed.chars().take(THOUGHT_CHARS).collect();
    if scrubbed.chars().count() > THOUGHT_CHARS || raw.chars().count() >= THOUGHT_CAPTURE {
        snippet = snippet.trim_end().to_owned();
        snippet.push('…');
    }
    Some(Arc::from(snippet))
}

/// Replace anything that looks like a credential: provider keys, tokens,
/// JWTs, long random strings and `password=` style values.
pub fn scrub_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        if token.is_empty() {
            return;
        }
        out.push_str(&scrub_token(token));
        token.clear();
    };
    for character in text.chars() {
        if character.is_ascii_alphanumeric()
            || matches!(character, '-' | '_' | '.' | '+' | '/' | '=')
        {
            token.push(character);
        } else {
            flush(&mut token, &mut out);
            out.push(character);
        }
    }
    flush(&mut token, &mut out);
    out
}

fn scrub_token(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    for key in [
        "password=",
        "passwd=",
        "secret=",
        "token=",
        "api_key=",
        "apikey=",
    ] {
        if let Some(value) = lower.strip_prefix(key) {
            if !value.is_empty() {
                return format!("{}{SCRUBBED}", &token[..key.len()]);
            }
        }
    }
    let prefixed = [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "glpat-",
        "akia",
        "aiza",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
        && token.len() >= 16;
    let jwt = token.starts_with("eyJ")
        && token.split('.').count() == 3
        && token.split('.').all(|part| part.len() >= 8);
    // Long runs of letters and digits with no dots are keys, not words or
    // paths.
    let random = token.len() >= 32
        && !token.contains('.')
        && token.chars().any(|character| character.is_ascii_digit())
        && token
            .chars()
            .any(|character| character.is_ascii_alphabetic());
    if prefixed || jwt || random {
        SCRUBBED.to_owned()
    } else {
        token.to_owned()
    }
}

#[derive(Deserialize)]
struct RawUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    output_tokens_details: Option<RawOutputDetails>,
}

#[derive(Deserialize)]
struct RawOutputDetails {
    #[serde(default)]
    thinking_tokens: u64,
}

fn parse_activity(
    line: &str,
    subagent: bool,
    extras: Option<&mut Vec<SessionEvent>>,
) -> Option<SessionEvent> {
    let record = serde_json::from_str::<RawAssistantRecord>(line.trim()).ok()?;
    let stamp = Stamp {
        at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
        cwd: record.cwd.clone(),
        branch: record
            .git_branch
            .clone()
            .filter(|branch| !branch.is_empty()),
        subagent: subagent || record.is_sidechain,
    };
    if let Some(extras) = extras {
        extras.extend(shell_commands(&record.message.content, &stamp));
        extras.extend(plan_events(&record.message.content, &stamp));
    }
    let blocks = &record.message.content;
    let tool_block = blocks.iter().find(|block| block.kind == "tool_use");
    let tool = tool_block.and_then(|block| block.name.clone());
    let detail = ActivityDetail {
        thought: blocks
            .iter()
            .filter(|block| block.kind == "thinking")
            .find_map(|block| block.thinking.as_ref())
            .and_then(|text| thought_snippet(&text.0)),
        stop_reason: record.message.stop_reason.as_deref().map(StopReason::parse),
        tool_use_id: tool_block
            .and_then(|block| block.id.as_deref())
            .map(Arc::from),
    };
    let kind = match &tool {
        Some(name) => tool_kind(name),
        None if blocks.iter().any(|block| block.kind == "thinking") => ActivityKind::Thinking,
        None if blocks.iter().any(|block| block.kind == "text") => ActivityKind::Responding,
        None => return None,
    };
    let usage = record.message.usage.map(|usage| TokenUsage {
        context: usage.input_tokens
            + usage.cache_creation_input_tokens
            + usage.cache_read_input_tokens,
        output: usage.output_tokens,
        thinking: usage
            .output_tokens_details
            .map_or(0, |details| details.thinking_tokens),
        input: usage.input_tokens,
        cache_write: usage.cache_creation_input_tokens,
        cache_read: usage.cache_read_input_tokens,
    });
    Some(SessionEvent::Activity(AgentActivity {
        kind,
        tool,
        usage,
        model: record.message.model,
        message_id: record.message.id,
        stamp,
        detail,
    }))
}

/// The shell calls among an assistant record's blocks.
fn shell_commands(blocks: &[RawBlock], stamp: &Stamp) -> Vec<SessionEvent> {
    blocks
        .iter()
        .filter(|block| block.kind == "tool_use")
        .filter_map(|block| {
            let tool = block.name.as_deref()?;
            if !COMMAND_TOOLS.contains(&tool) {
                return None;
            }
            let command = block.input.0.command.0.as_deref()?;
            Some(SessionEvent::Command(Arc::new(ShellCommand {
                tool_use_id: Arc::from(block.id.as_deref()?),
                tool: Arc::from(tool),
                command: Arc::from(command_text(command)),
                description: block
                    .input
                    .0
                    .description
                    .0
                    .as_deref()
                    .map(task_text)
                    .filter(|text| !text.is_empty())
                    .map(Arc::from),
                background: block.input.0.run_in_background.0,
                fingerprint: block.input.0.command.1,
                stamp: stamp.clone(),
            })))
        })
        .collect()
}

/// The plan records among an assistant record's tool calls.
fn plan_events(blocks: &[RawBlock], stamp: &Stamp) -> Vec<SessionEvent> {
    blocks
        .iter()
        .filter(|block| block.kind == "tool_use")
        .flat_map(|block| {
            let Some(name) = block.name.as_deref() else {
                return Vec::new();
            };
            plan_records::tool_records(name, block.id.as_deref(), &block.input.0.plan_fields())
        })
        .map(|kind| {
            SessionEvent::Plan(Arc::new(PlanRecord {
                kind,
                stamp: stamp.clone(),
                seq: 0,
            }))
        })
        .collect()
}

/// A tool result: only which call it answers and whether it failed. The
/// tool's output is skipped.
#[derive(Deserialize)]
struct RawToolResultRecord {
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
    message: RawToolResultMessage,
}

#[derive(Deserialize)]
struct RawToolResultMessage {
    #[serde(default)]
    content: Vec<RawToolResultBlock>,
}

#[derive(Deserialize)]
struct RawToolResultBlock {
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default)]
    is_error: bool,
}

fn parse_tool_done(line: &str, subagent: bool) -> Option<SessionEvent> {
    let record = serde_json::from_str::<RawToolResultRecord>(line.trim()).ok()?;
    let block = record
        .message
        .content
        .iter()
        .find(|block| block.tool_use_id.is_some() && !block.is_error)?;
    Some(SessionEvent::Signal {
        kind: SignalKind::ToolDone {
            tool_use_id: Arc::from(block.tool_use_id.as_deref()?),
        },
        stamp: Stamp {
            at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
            cwd: record.cwd,
            branch: record.git_branch.filter(|branch| !branch.is_empty()),
            subagent: subagent || record.is_sidechain,
        },
    })
}

/// An `api_error` or `compact_boundary` system record; the error's message
/// and the compaction's summary are skipped.
#[derive(Deserialize)]
struct RawSystemRecord {
    #[serde(default)]
    subtype: String,
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
    #[serde(rename = "retryAttempt", default)]
    retry_attempt: u32,
    #[serde(rename = "maxRetries", default)]
    max_retries: u32,
    #[serde(default)]
    error: Option<RawApiError>,
    #[serde(rename = "compactMetadata", default)]
    compact_metadata: Option<RawCompactMetadata>,
}

#[derive(Deserialize)]
struct RawApiError {
    #[serde(rename = "isNetworkDown", default)]
    is_network_down: bool,
    #[serde(rename = "rateLimits", default)]
    rate_limits: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    connection: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct RawCompactMetadata {
    #[serde(default)]
    trigger: String,
    #[serde(rename = "preTokens", default)]
    pre_tokens: u64,
}

fn parse_system(line: &str, subagent: bool) -> Option<SessionEvent> {
    let record = serde_json::from_str::<RawSystemRecord>(line.trim()).ok()?;
    let kind = match record.subtype.as_str() {
        "api_error" => SignalKind::ApiRetry {
            attempt: record.retry_attempt,
            max: record.max_retries,
            reason: match &record.error {
                Some(error) if error.rate_limits.is_some() => RetryReason::RateLimit,
                Some(error) if error.is_network_down || error.connection.is_some() => {
                    RetryReason::Network
                }
                _ => RetryReason::Other,
            },
        },
        "compact_boundary" => {
            let metadata = record.compact_metadata?;
            SignalKind::CompactBoundary {
                pre_tokens: metadata.pre_tokens,
                auto: metadata.trigger == "auto",
            }
        }
        _ => return None,
    };
    Some(SessionEvent::Signal {
        kind,
        stamp: Stamp {
            at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
            cwd: record.cwd,
            branch: record.git_branch.filter(|branch| !branch.is_empty()),
            subagent: subagent || record.is_sidechain,
        },
    })
}

/// The tool result of a background launch. Only these fields are read; an
/// agent's prompt is skipped.
#[derive(Deserialize)]
struct RawLaunchRecord {
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
    message: RawLaunchMessage,
    #[serde(rename = "toolUseResult")]
    tool_use_result: RawLaunchResult,
}

#[derive(Deserialize)]
struct RawLaunchMessage {
    #[serde(default)]
    content: Vec<RawLaunchBlock>,
}

#[derive(Deserialize)]
struct RawLaunchBlock {
    #[serde(default)]
    tool_use_id: Option<String>,
    /// The result text, which names a shell task's output file.
    #[serde(default)]
    content: Option<Value>,
}

#[derive(Deserialize)]
struct RawLaunchResult {
    #[serde(rename = "backgroundTaskId", default)]
    background_task_id: Option<String>,
    #[serde(rename = "isAsync", default)]
    is_async: bool,
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "agentId", default)]
    agent_id: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "outputFile", default)]
    output_file: Option<String>,
}

/// What a shell tool result says before its output path.
const OUTPUT_PATH_LEAD: &str = "Output is being written to: ";

/// A background shell task or async agent starting.
fn parse_launch(line: &str, subagent: bool) -> Option<SessionEvent> {
    let record = serde_json::from_str::<RawLaunchRecord>(line.trim()).ok()?;
    let block = record
        .message
        .content
        .iter()
        .find(|block| block.tool_use_id.is_some());
    let result = record.tool_use_result;
    let stamp = Stamp {
        at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
        cwd: record.cwd,
        branch: record.git_branch.filter(|branch| !branch.is_empty()),
        subagent: subagent || record.is_sidechain,
    };
    let tool_use_id = block
        .and_then(|block| block.tool_use_id.as_deref())
        .map(Arc::from);
    let start = if let Some(task_id) = result.background_task_id.filter(|id| valid_task_id(id)) {
        TaskStart {
            task_id: Arc::from(task_id),
            tool_use_id,
            kind: TaskKind::Shell,
            output_path: block
                .and_then(|block| block.content.as_ref())
                .and_then(output_path_in),
            description: None,
            stamp,
        }
    } else if result.is_async || result.status.as_deref() == Some("async_launched") {
        TaskStart {
            task_id: Arc::from(result.agent_id.filter(|id| valid_task_id(id))?),
            tool_use_id,
            kind: TaskKind::Agent,
            output_path: result.output_file,
            description: result
                .description
                .as_deref()
                .map(task_text)
                .filter(|text| !text.is_empty())
                .map(Arc::from),
            stamp,
        }
    } else {
        return None;
    };
    Some(SessionEvent::Task(TaskEvent::Started(Arc::new(start))))
}

/// Task ids name files, so only plain ids are accepted.
fn valid_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// The output path a shell tool result names: "Output is being written to:
/// C:\…\tasks\<id>.output."
fn output_path_in(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(text) => text.as_str(),
        Value::Array(blocks) => blocks
            .iter()
            .find_map(|block| block.get("text").and_then(Value::as_str))?,
        _ => return None,
    };
    let after = &text[text.find(OUTPUT_PATH_LEAD)? + OUTPUT_PATH_LEAD.len()..];
    let end = after.find(".output")? + ".output".len();
    let path = after[..end].trim();
    (!path.is_empty() && !path.contains('\n')).then(|| path.to_owned())
}

/// A queue operation or queued-command attachment carrying a notification.
#[derive(Deserialize)]
struct RawQueuedRecord {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    attachment: Option<RawQueuedAttachment>,
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
}

#[derive(Deserialize)]
struct RawQueuedAttachment {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "commandMode", default)]
    command_mode: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
}

fn parse_queued_notification(line: &str, subagent: bool) -> Option<SessionEvent> {
    let record = serde_json::from_str::<RawQueuedRecord>(line.trim()).ok()?;
    let text = match record.kind.as_str() {
        "queue-operation" if record.operation.as_deref() == Some("enqueue") => record.content?,
        "attachment" => {
            let attachment = record.attachment?;
            if attachment.kind != "queued_command"
                || attachment.command_mode.as_deref() != Some("task-notification")
            {
                return None;
            }
            attachment.prompt?
        }
        _ => return None,
    };
    let stamp = Stamp {
        at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
        cwd: record.cwd,
        branch: record.git_branch.filter(|branch| !branch.is_empty()),
        subagent: subagent || record.is_sidechain,
    };
    let finish = parse_notification(notification_text(&text)?, &stamp)?;
    Some(SessionEvent::Task(TaskEvent::Finished(Arc::new(finish))))
}

/// The notification when `text` is one, reminders around it ignored.
fn notification_text(text: &str) -> Option<&str> {
    let mut rest = text.trim_start();
    while let Some(after) = rest.strip_prefix("<system-reminder>") {
        let end = after.find("</system-reminder>")?;
        rest = after[end + "</system-reminder>".len()..].trim_start();
    }
    rest.starts_with(TASK_NOTIFICATION_MARKER).then_some(rest)
}

/// The text of the first `<tag>…</tag>` in `text`.
fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;
    Some(text[start..start + end].trim())
}

/// Read a `<task-notification>`'s fields. Its `<result>` is the agent's own
/// text, which can quote anything, so tags are looked for only before it
/// (and `<usage>` only after it).
pub fn parse_notification(text: &str, stamp: &Stamp) -> Option<TaskFinish> {
    let body_end = text.find("</task-notification>").unwrap_or(text.len());
    let body = &text[..body_end];
    let (head, tail) = match body.find("<result>") {
        Some(start) => {
            let after = &body[start..];
            let tail = after
                .find("</result>")
                .map_or("", |end| &after[end + "</result>".len()..]);
            (&body[..start], tail)
        }
        None => (body, ""),
    };
    let task_id = tag(head, "task-id").filter(|id| valid_task_id(id))?;
    let summary = tag(head, "summary").unwrap_or_default();
    let usage = tag(tail, "usage")
        .or_else(|| tag(head, "usage"))
        .map(parse_usage);
    Some(TaskFinish {
        task_id: Arc::from(task_id),
        tool_use_id: tag(head, "tool-use-id")
            .filter(|id| !id.is_empty())
            .map(Arc::from),
        output_path: tag(head, "output-file")
            .filter(|path| !path.is_empty() && !path.contains('\n'))
            .map(str::to_owned),
        outcome: tag(head, "status").map_or(TaskOutcome::Other, TaskOutcome::parse),
        summary: Arc::from(task_text(summary)),
        exit_code: exit_code_in(summary),
        usage,
        stamp: stamp.clone(),
    })
}

/// The N of "exit code N" in a summary.
pub fn exit_code_in(summary: &str) -> Option<i32> {
    let after = &summary[summary.find("exit code ")? + "exit code ".len()..];
    let digits = after
        .char_indices()
        .take_while(|(index, character)| {
            character.is_ascii_digit() || (*index == 0 && *character == '-')
        })
        .count();
    after[..digits].parse().ok()
}

/// `total_tokens: 1234` style lines.
fn parse_usage(text: &str) -> TaskUsage {
    let number = |name: &str| tag(text, name).and_then(|value| value.parse::<u64>().ok());
    // Current Claude Code: `<subagent_tokens>N</subagent_tokens><tool_uses>N…`.
    let mut usage = TaskUsage {
        total_tokens: number("subagent_tokens").or_else(|| number("total_tokens")),
        tool_uses: number("tool_uses"),
        duration_ms: number("duration_ms"),
    };
    if usage != TaskUsage::default() {
        return usage;
    }
    // Older: `total_tokens: N` lines.
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':').or_else(|| line.split_once('=')) else {
            continue;
        };
        let value = value.trim().parse::<u64>().ok();
        match key.trim() {
            "total_tokens" => usage.total_tokens = value,
            "tool_uses" => usage.tool_uses = value,
            "duration_ms" => usage.duration_ms = value,
            _ => {}
        }
    }
    usage
}

#[derive(Deserialize)]
struct RawRecord {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "isMeta", default)]
    is_meta: bool,
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(rename = "isCompactSummary", default)]
    is_compact_summary: bool,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
    #[serde(default)]
    message: Option<RawMessage>,
    #[serde(rename = "toolUseResult", default)]
    tool_use_result: Option<Value>,
    #[serde(rename = "customTitle", default)]
    custom_title: Option<String>,
}

#[derive(Deserialize)]
struct RawMessage {
    #[serde(default)]
    content: Option<Value>,
}

#[derive(Deserialize)]
struct RawPatchResult {
    #[serde(rename = "filePath")]
    file_path: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(rename = "structuredPatch", default)]
    structured_patch: Vec<RawHunk>,
}

#[derive(Deserialize)]
struct RawHunk {
    #[serde(rename = "oldStart", default)]
    old_start: u32,
    #[serde(rename = "newStart", default)]
    new_start: u32,
    #[serde(default)]
    lines: Vec<String>,
}

/// Parse one transcript line. `subagent` marks lines read from a
/// `subagents/agent-*.jsonl` file. Returns `None` for every record the window
/// does not render, including malformed or partial lines.
pub fn parse_line(line: &str, subagent: bool) -> Option<SessionEvent> {
    parse_record(line, subagent, None)
}

/// Every event one transcript line yields, in order: the one
/// [`parse_line`] returns, then the shell commands it ran and the background
/// tasks it started or heard back about.
pub fn parse_events(line: &str, subagent: bool, out: &mut Vec<SessionEvent>) {
    let mut extras = Vec::new();
    if let Some(event) = parse_record(line, subagent, Some(&mut extras)) {
        out.push(event);
    }
    out.append(&mut extras);
}

/// Whether the line is an `api-request-shape` or `api-request-blob` record.
fn is_api_request(line: &str) -> bool {
    let start = line.trim_start();
    let mut end = start.len().min(API_REQUEST_PREFIX_BYTES);
    while !start.is_char_boundary(end) {
        end -= 1;
    }
    start[..end].contains(API_REQUEST_MARKER)
}

fn parse_record(
    line: &str,
    subagent: bool,
    mut extras: Option<&mut Vec<SessionEvent>>,
) -> Option<SessionEvent> {
    if is_api_request(line) {
        return None;
    }
    if line.contains(ASSISTANT_MARKER) {
        return parse_activity(line, subagent, extras);
    }
    if line.contains(SYSTEM_MARKER)
        && (line.contains(API_ERROR_MARKER) || line.contains(COMPACT_BOUNDARY_MARKER))
    {
        return parse_system(line, subagent);
    }
    if line.contains(TASK_NOTIFICATION_MARKER)
        && (line.contains(QUEUE_OPERATION_MARKER) || line.contains(QUEUED_COMMAND_MARKER))
    {
        if let Some(extras) = extras {
            extras.extend(parse_queued_notification(line, subagent));
        }
        return None;
    }
    let is_edit = line.contains(EDIT_MARKER);
    let is_user = line.contains(USER_MARKER);
    let is_result = line.contains(TOOL_RESULT_MARKER);
    let is_error = !is_edit && is_user && line.contains(TOOL_ERROR_MARKER);
    if !is_edit && is_user && is_result && !is_error {
        if let Some(extras) = extras.as_deref_mut() {
            if line.contains(BACKGROUND_TASK_MARKER) || line.contains(ASYNC_AGENT_MARKER) {
                extras.extend(parse_launch(line, subagent));
            }
            if plan_records::STEP_REPORT_MARKERS
                .iter()
                .any(|marker| line.contains(marker))
            {
                extras.extend(
                    plan_records::step_report(line, subagent)
                        .map(|record| SessionEvent::Plan(Arc::new(record))),
                );
            }
        }
        return parse_tool_done(line, subagent);
    }
    if let Some(extras) = extras.as_deref_mut() {
        let record = if line.contains(plan_records::ATTACHMENT_MARKER)
            && line.contains(plan_records::PLAN_FILE_MARKER)
        {
            plan_records::plan_attachment(line, subagent)
        } else if line.contains(plan_records::PR_LINK_MARKER) && !is_user {
            plan_records::pr_link(line, subagent)
        } else {
            None
        };
        if let Some(record) = record {
            extras.push(SessionEvent::Plan(Arc::new(record)));
            return None;
        }
        // An Edit or Write result is a file edit, and also the end of its
        // tool call (the PLAN tracker would otherwise show it running).
        if is_edit && is_user && is_result {
            extras.extend(parse_tool_done(line, subagent));
        }
    }
    let is_interrupt = !is_edit && is_user && !is_result && line.contains(INTERRUPT_MARKER);
    let is_compacted = !is_edit && is_user && line.contains(COMPACT_MARKER);
    let is_prompt = !is_edit && is_user && !is_result;
    let is_title = !is_edit && !is_prompt && line.contains(TITLE_MARKER);
    if !(is_edit || is_error || is_compacted || is_prompt || is_title) {
        return None;
    }
    let record = serde_json::from_str::<RawRecord>(line.trim()).ok()?;
    if is_title {
        return (record.kind == "custom-title")
            .then_some(record.custom_title)
            .flatten()
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty())
            .map(SessionEvent::Title);
    }
    let stamp = Stamp {
        at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
        cwd: record.cwd.clone(),
        branch: record
            .git_branch
            .clone()
            .filter(|branch| !branch.is_empty()),
        subagent: subagent || record.is_sidechain,
    };
    if is_edit {
        let result = serde_json::from_value::<RawPatchResult>(record.tool_use_result?).ok()?;
        return Some(SessionEvent::Edit(Arc::new(file_edit(result, stamp))));
    }
    if is_interrupt && !record.is_meta {
        return Some(SessionEvent::Signal {
            kind: SignalKind::Interrupted,
            stamp,
        });
    }
    if is_error || (is_compacted && record.is_compact_summary) {
        let kind = if is_error {
            ActivityKind::Error
        } else {
            ActivityKind::Compacted
        };
        // The failed call's id, so the Brain can name the tool.
        let tool_use_id = is_error
            .then(|| {
                record
                    .message
                    .as_ref()?
                    .content
                    .as_ref()?
                    .as_array()
                    .cloned()
            })
            .flatten()
            .and_then(|blocks| {
                blocks.iter().find_map(|block| {
                    (block.get("is_error")? == &Value::Bool(true))
                        .then(|| block.get("tool_use_id")?.as_str().map(Arc::from))
                        .flatten()
                })
            });
        return Some(SessionEvent::Activity(AgentActivity {
            kind,
            tool: None,
            usage: None,
            model: None,
            message_id: None,
            stamp,
            detail: ActivityDetail {
                tool_use_id,
                ..ActivityDetail::default()
            },
        }));
    }
    if record.kind != "user" || record.is_compact_summary {
        return None;
    }
    let raw = prompt_text(record.message?.content.as_ref()?)?;
    // A notification delivered as a user turn is never a prompt.
    if let Some(finish) = notification_text(&raw).and_then(|text| parse_notification(text, &stamp))
    {
        if let Some(extras) = extras {
            extras.push(SessionEvent::Task(TaskEvent::Finished(Arc::new(finish))));
        }
        return None;
    }
    if record.is_meta || stamp.subagent {
        return None;
    }
    let text = sanitize_prompt(&raw)?;
    Some(SessionEvent::Prompt(Prompt { text, stamp }))
}

fn file_edit(result: RawPatchResult, stamp: Stamp) -> FileEdit {
    let kind = match result.kind.as_deref() {
        Some("create") => EditKind::Create,
        Some("update") => EditKind::Update,
        _ => EditKind::Edit,
    };
    let mut hunks = result
        .structured_patch
        .into_iter()
        .map(|raw| Hunk {
            old_start: raw.old_start,
            new_start: raw.new_start,
            lines: raw
                .lines
                .iter()
                .filter_map(|line| diff_line(line))
                .collect(),
        })
        .filter(|hunk| !hunk.lines.is_empty())
        .collect::<Vec<_>>();
    if hunks.is_empty() && kind == EditKind::Create {
        let content = result
            .content
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or_default();
        let lines = split_lines(content)
            .map(|text| DiffLine {
                kind: LineKind::Added,
                text: text.to_owned(),
            })
            .collect::<Vec<_>>();
        if !lines.is_empty() {
            hunks.push(Hunk {
                old_start: 0,
                new_start: 1,
                lines,
            });
        }
    }
    let redacted = is_sensitive_path(&result.file_path);
    if redacted {
        for line in hunks.iter_mut().flat_map(|hunk| hunk.lines.iter_mut()) {
            line.text = REDACTED_LINE.to_owned();
        }
    }
    FileEdit {
        path: result.file_path,
        kind,
        hunks,
        stamp,
        redacted,
        source: None,
    }
}

fn diff_line(line: &str) -> Option<DiffLine> {
    let mut chars = line.chars();
    let kind = match chars.next()? {
        ' ' => LineKind::Context,
        '-' => LineKind::Removed,
        '+' => LineKind::Added,
        // "\ No newline at end of file" and anything unexpected.
        _ => return None,
    };
    Some(DiffLine {
        kind,
        text: chars.as_str().trim_end_matches('\r').to_owned(),
    })
}

fn split_lines(content: &str) -> impl Iterator<Item = &str> {
    let body = content.strip_suffix('\n').unwrap_or(content);
    body.split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .take(if content.is_empty() { 0 } else { usize::MAX })
}

fn prompt_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_result") => return None,
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            parts.push(text);
                        }
                    }
                    _ => {}
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

/// Reduce a prompt to a single caption line: harness blocks removed, pasted
/// material and image references collapsed, whitespace folded, length capped.
pub fn sanitize_prompt(raw: &str) -> Option<String> {
    // Harness turns can come wrapped in reminders, so check what follows them.
    let text = strip_between(raw, "<system-reminder>", "</system-reminder>", " ");
    let trimmed = text.trim_start();
    if SKIPPED_PROMPT_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
    {
        return None;
    }
    let text = strip_between(&text, "<pasted_content", "</pasted_content>", " [pasted] ");
    let text = strip_between(&text, "[Image: source:", "]", " [image] ");
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.is_empty() || folded.chars().all(|ch| !ch.is_alphanumeric()) {
        return None;
    }
    let mut chars = folded.chars();
    let mut caption = chars.by_ref().take(MAX_PROMPT_CHARS).collect::<String>();
    if chars.next().is_some() {
        caption.push('…');
    }
    Some(caption)
}

fn strip_between(text: &str, open: &str, close: &str, replacement: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        output.push_str(&rest[..start]);
        output.push_str(replacement);
        let after_open = &rest[start + open.len()..];
        match after_open.find(close) {
            Some(end) => rest = &after_open[end + close.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    output.push_str(rest);
    output
}

/// Files whose contents must never reach a recording.
pub fn is_sensitive_path(path: &str) -> bool {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    if name.starts_with(".env") || name.starts_with("id_rsa") || name.starts_with("id_ed25519") {
        return true;
    }
    if [".pem", ".key", ".p12", ".pfx"]
        .iter()
        .any(|extension| name.ends_with(extension))
        || matches!(name.as_str(), ".npmrc" | ".netrc" | ".pgpass")
    {
        return true;
    }
    let (stem, extension) = name.split_once('.').unwrap_or((name.as_str(), ""));
    matches!(stem, "credentials" | "secrets" | "secret")
        && matches!(extension, "" | "json" | "yaml" | "yml" | "toml")
}

fn normalized(path: &str) -> String {
    path.replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// Whether `path` lies inside the session working directory `cwd`.
pub fn is_inside(path: &str, cwd: &str) -> bool {
    let path = normalized(path);
    let cwd = normalized(cwd);
    !cwd.is_empty()
        && path.len() > cwd.len()
        && path.starts_with(&cwd)
        && path[cwd.len()..].starts_with('/')
}

/// A short, forward-slash path for headers and the file list: relative to the
/// session directory when inside it, otherwise the last three components.
pub fn display_path(path: &str, cwd: Option<&str>) -> String {
    let forward = path.replace('\\', "/");
    if let Some(cwd) = cwd.filter(|cwd| is_inside(path, cwd)) {
        let skip = cwd.replace('\\', "/").trim_end_matches('/').len() + 1;
        return forward[skip..].to_owned();
    }
    let parts = forward
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() <= 3 {
        forward
    } else {
        format!("…/{}", parts[parts.len() - 3..].join("/"))
    }
}

/// Milliseconds since the Unix epoch for an RFC 3339 timestamp such as
/// `2026-10-13T15:05:04.067Z`.
pub fn parse_timestamp_ms(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |start: usize, end: usize| -> Option<i64> {
        let digits = value.get(start..end)?;
        digits
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| digits.parse().ok())
            .flatten()
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &value[19..];
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let mut scaled = fraction[..digits.min(3)].parse::<i64>().ok()?;
        for _ in digits.min(3)..3 {
            scaled *= 10;
        }
        millis = scaled;
        rest = &fraction[digits..];
    }
    let offset_minutes = match rest {
        "Z" | "z" => 0,
        offset if offset.len() == 6 && (offset.starts_with('+') || offset.starts_with('-')) => {
            let hours = offset.get(1..3)?.parse::<i64>().ok()?;
            let minutes = offset.get(4..6)?.parse::<i64>().ok()?;
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            sign * (hours * 60 + minutes)
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1_000 + millis)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDIT_LINE: &str = r#"{"parentUuid":"a","isSidechain":false,"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"The file has been updated."}]},"uuid":"b","timestamp":"2026-10-13T15:05:04.067Z","toolUseResult":{"filePath":"C:\\repo\\src\\main.rs","oldString":"a","newString":"b","originalFile":"fn main() {}\n","structuredPatch":[{"oldStart":78,"oldLines":3,"newStart":78,"newLines":3,"lines":["   keep();","-  old();","+  new();\r","\\ No newline at end of file"]}],"userModified":false,"replaceAll":false},"cwd":"C:\\repo","sessionId":"s","gitBranch":"main"}"#;

    const CREATE_LINE: &str = r##"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_2","type":"tool_result","content":"File created successfully"}]},"timestamp":"2026-10-13T15:06:00.000Z","toolUseResult":{"type":"create","filePath":"C:\\repo\\notes.md","content":"# Title\r\n\nbody\n","structuredPatch":[],"originalFile":null},"cwd":"C:\\repo"}"##;

    const UPDATE_LINE: &str = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_3","type":"tool_result","content":"ok"}]},"timestamp":"2026-10-13T15:07:00Z","toolUseResult":{"type":"update","filePath":"C:\\repo\\a.txt","content":"two\n","structuredPatch":[{"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-one","+two"]}],"originalFile":"one\n"},"cwd":"C:\\repo"}"#;

    const PROMPT_LINE: &str = r#"{"parentUuid":null,"isSidechain":false,"type":"user","message":{"role":"user","content":"make the arcade cabinet glow\n\n  please"},"uuid":"c","timestamp":"2026-10-13T15:00:00.500Z","cwd":"C:\\repo","gitBranch":"feat/glow","entrypoint":"claude-desktop"}"#;

    const IMAGE_PROMPT_LINE: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/webp","data":"UklGR"}},{"type":"text","text":"<system-reminder>\nignore me\n</system-reminder>fix the header"}]},"timestamp":"2026-10-13T15:00:01Z","cwd":"C:\\repo"}"#;

    const META_LINE: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Image: source: C:\\x.webp]"}]},"isMeta":true,"timestamp":"2026-10-13T15:00:02Z"}"#;

    const TOOL_RESULT_LINE: &str = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_4","type":"tool_result","content":"listing"}]},"timestamp":"2026-10-13T15:00:03Z"}"#;

    const TITLE_LINE: &str =
        r#"{"type":"custom-title","customTitle":"Arcade glow pass","sessionId":"s"}"#;

    const ASSISTANT_LINE: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"I edited \"structuredPatch\" handling"}]}}"#;

    fn edit(line: &str) -> Arc<FileEdit> {
        match parse_line(line, false) {
            Some(SessionEvent::Edit(edit)) => edit,
            other => panic!("expected an edit, got {other:?}"),
        }
    }

    #[test]
    fn edit_results_become_hunks_without_no_newline_markers() {
        let edit = edit(EDIT_LINE);
        assert_eq!(edit.path, "C:\\repo\\src\\main.rs");
        assert_eq!(edit.kind, EditKind::Edit);
        assert_eq!(edit.hunks.len(), 1);
        assert_eq!(edit.hunks[0].old_start, 78);
        assert_eq!(
            edit.hunks[0].lines,
            vec![
                DiffLine {
                    kind: LineKind::Context,
                    text: "  keep();".into()
                },
                DiffLine {
                    kind: LineKind::Removed,
                    text: "  old();".into()
                },
                DiffLine {
                    kind: LineKind::Added,
                    text: "  new();".into()
                },
            ]
        );
        assert_eq!((edit.added(), edit.removed()), (1, 1));
        assert_eq!(edit.stamp.branch.as_deref(), Some("main"));
        assert_eq!(edit.stamp.at_ms, Some(1_791_903_904_067));
        assert!(!edit.stamp.subagent);
    }

    #[test]
    fn created_files_become_one_added_hunk() {
        let edit = edit(CREATE_LINE);
        assert_eq!(edit.kind, EditKind::Create);
        let lines = edit.hunks[0]
            .lines
            .iter()
            .map(|line| (line.kind, line.text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            lines,
            vec![
                (LineKind::Added, "# Title"),
                (LineKind::Added, ""),
                (LineKind::Added, "body"),
            ]
        );
    }

    #[test]
    fn overwrites_keep_their_patch() {
        let edit = edit(UPDATE_LINE);
        assert_eq!(edit.kind, EditKind::Update);
        assert_eq!((edit.added(), edit.removed()), (1, 1));
    }

    #[test]
    fn typed_prompts_are_folded_into_captions() {
        let Some(SessionEvent::Prompt(prompt)) = parse_line(PROMPT_LINE, false) else {
            panic!("expected a prompt");
        };
        assert_eq!(prompt.text, "make the arcade cabinet glow please");
        assert_eq!(prompt.stamp.branch.as_deref(), Some("feat/glow"));
        assert_eq!(prompt.stamp.cwd.as_deref(), Some("C:\\repo"));
    }

    #[test]
    fn image_prompts_keep_only_the_typed_text() {
        let Some(SessionEvent::Prompt(prompt)) = parse_line(IMAGE_PROMPT_LINE, false) else {
            panic!("expected a prompt");
        };
        assert_eq!(prompt.text, "fix the header");
    }

    #[test]
    fn an_edit_result_also_ends_its_tool_call() {
        let mut events = Vec::new();
        parse_events(EDIT_LINE, false, &mut events);
        assert!(matches!(events.first(), Some(SessionEvent::Edit(_))));
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionEvent::Signal { kind: SignalKind::ToolDone { tool_use_id }, .. }
                    if &**tool_use_id == "toolu_1"
            )),
            "{events:?}"
        );
        // A plain parse (the Live Diff) still sees just the edit.
        assert!(matches!(
            parse_line(EDIT_LINE, false),
            Some(SessionEvent::Edit(_))
        ));
    }

    #[test]
    fn meta_tool_result_and_broken_lines_are_ignored() {
        assert_eq!(parse_line(META_LINE, false), None);
        assert!(matches!(
            parse_line(TOOL_RESULT_LINE, false),
            Some(SessionEvent::Signal { kind: SignalKind::ToolDone { tool_use_id }, .. })
                if &*tool_use_id == "toolu_4"
        ));
        assert!(matches!(
            parse_line(ASSISTANT_LINE, false),
            Some(SessionEvent::Activity(activity)) if activity.kind == ActivityKind::Responding
        ));
        assert_eq!(parse_line(&EDIT_LINE[..EDIT_LINE.len() / 2], false), None);
        assert_eq!(parse_line("", false), None);
        assert_eq!(parse_line("not json \"structuredPatch\"", false), None);
    }

    #[test]
    fn subagent_lines_keep_edits_but_drop_prompts() {
        assert!(matches!(
            parse_line(EDIT_LINE, true),
            Some(SessionEvent::Edit(edit)) if edit.stamp.subagent
        ));
        assert_eq!(parse_line(PROMPT_LINE, true), None);
    }

    fn activity(line: &str) -> AgentActivity {
        match parse_line(line, false) {
            Some(SessionEvent::Activity(activity)) => activity,
            other => panic!("expected an activity, got {other:?}"),
        }
    }

    #[test]
    fn assistant_turns_become_activities_with_usage() {
        let thinking = activity(
            r#"{"type":"assistant","isSidechain":false,"timestamp":"2026-11-01T10:00:00Z","cwd":"C:\\repo","message":{"model":"claude-opus-5-5","content":[{"type":"thinking","thinking":"","signature":"abc"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":1187,"cache_read_input_tokens":467181,"output_tokens":323,"output_tokens_details":{"thinking_tokens":75}}}}"#,
        );
        assert_eq!(thinking.kind, ActivityKind::Thinking);
        assert_eq!(thinking.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            thinking.usage,
            Some(TokenUsage {
                context: 468_370,
                output: 323,
                thinking: 75,
                input: 2,
                cache_write: 1_187,
                cache_read: 467_181,
            })
        );
        let read = activity(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading"},{"type":"tool_use","id":"t","name":"Read","input":{"file_path":"C:\\a.rs","content":"a \"type\":\"user\" lookalike"}}]}}"#,
        );
        assert_eq!(
            (read.kind, read.tool.as_deref()),
            (ActivityKind::Reading, Some("Read"))
        );
        assert_eq!(read.usage, None);
        let sidechain = parse_line(
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"tool_use","name":"Bash","input":{}}]}}"#,
            false,
        );
        assert!(matches!(
            sidechain,
            Some(SessionEvent::Activity(activity))
                if activity.kind == ActivityKind::Running && activity.stamp.subagent
        ));
    }

    #[test]
    fn failed_tools_and_compaction_are_activities() {
        let error = activity(
            r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"t","type":"tool_result","content":"boom","is_error":true}]},"timestamp":"2026-11-01T10:00:01Z"}"#,
        );
        assert_eq!(error.kind, ActivityKind::Error);
        assert_eq!(error.detail.tool_use_id.as_deref(), Some("t"));
        let compacted = activity(
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued from a previous conversation"}}"#,
        );
        assert_eq!(compacted.kind, ActivityKind::Compacted);
    }

    #[test]
    fn thinking_is_capped_folded_and_scrubbed() {
        let long = format!(
            "  Checking   the\n\nkey sk-ant-api03-abcdefghijklmnop and {} then more",
            "word ".repeat(500)
        );
        let line = serde_json::json!({
            "type": "assistant",
            "message": {
                "id": "msg_1",
                "stop_reason": "max_tokens",
                "content": [{"type": "thinking", "thinking": long, "signature": "s"}],
            },
        })
        .to_string();
        let thought = activity(&line).detail.thought.expect("a thought");
        // The blank line between the two lines is dropped; the break stays.
        assert!(
            thought.starts_with("Checking the\nkey •••• and word word"),
            "{thought}"
        );
        assert!(thought.ends_with('…'));
        assert!(thought.chars().count() <= THOUGHT_CHARS + 1);
        assert!(!thought.contains("sk-ant"));
        assert_eq!(
            activity(&line).detail.stop_reason,
            Some(StopReason::MaxTokens)
        );
        // Empty thinking blocks have no snippet.
        let empty = activity(
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"  \n ","signature":"s"}]}}"#,
        );
        assert_eq!(empty.kind, ActivityKind::Thinking);
        assert_eq!(empty.detail.thought, None);
        // Short ones keep their words and gain no ellipsis.
        assert_eq!(
            thought_snippet("plan the\tfix").as_deref(),
            Some("plan the fix")
        );
        // Lists and paragraphs keep their lines.
        assert_eq!(
            thought_snippet("**Fixing it**\r\n\r\n- read  the file\n- edit it\n\n").as_deref(),
            Some("**Fixing it**\n- read the file\n- edit it")
        );
    }

    #[test]
    fn credentials_are_scrubbed_but_words_and_paths_kept() {
        let text = "use ghp_abcdefghijklmnopqrstuvwxyz0123 with password=hunter2 on src/live_diff/window.rs \
            and eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U \
            or Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MGFiY2RlZg== but keep commit 46c2220df";
        let scrubbed = scrub_credentials(text);
        assert!(!scrubbed.contains("ghp_"), "{scrubbed}");
        assert!(!scrubbed.contains("hunter2"), "{scrubbed}");
        assert!(scrubbed.contains("password=••••"), "{scrubbed}");
        assert!(!scrubbed.contains("eyJhbGci"), "{scrubbed}");
        assert!(!scrubbed.contains("Zm9vYmFy"), "{scrubbed}");
        assert!(scrubbed.contains("src/live_diff/window.rs"), "{scrubbed}");
        assert!(scrubbed.contains("46c2220df"), "{scrubbed}");
    }

    #[test]
    fn tool_calls_carry_their_ids_and_results_close_them() {
        let call = activity(
            r#"{"type":"assistant","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"toolu_9","name":"Bash","input":{"command":"ls"}}]}}"#,
        );
        assert_eq!(call.detail.tool_use_id.as_deref(), Some("toolu_9"));
        assert_eq!(call.detail.stop_reason, Some(StopReason::ToolUse));
        let done = parse_line(
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":[{"tool_use_id":"toolu_9","type":"tool_result","content":[{"type":"text","text":"a \"type\":\"assistant\" lookalike"}]}]},"toolUseResult":{"stdout":"x"},"timestamp":"2026-11-01T10:00:02Z"}"#,
            false,
        );
        let Some(SessionEvent::Signal { kind, stamp }) = done else {
            panic!("expected a signal, got {done:?}");
        };
        assert_eq!(
            kind,
            SignalKind::ToolDone {
                tool_use_id: "toolu_9".into()
            }
        );
        assert!(stamp.subagent);
        assert_eq!(stamp.at_ms, Some(1_793_527_202_000));
    }

    #[test]
    fn interrupts_retries_and_compaction_are_signals() {
        let interrupted = parse_line(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},"timestamp":"2026-11-01T10:00:03Z"}"#,
            false,
        );
        assert!(matches!(
            interrupted,
            Some(SessionEvent::Signal {
                kind: SignalKind::Interrupted,
                ..
            })
        ));
        let retry = parse_line(
            r#"{"type":"system","subtype":"api_error","level":"error","error":{"message":"x","connection":{"code":"ECONNRESET"},"isNetworkDown":false,"rateLimits":null},"retryInMs":516,"retryAttempt":2,"maxRetries":10,"timestamp":"2026-11-01T10:00:04Z"}"#,
            false,
        );
        assert!(matches!(
            retry,
            Some(SessionEvent::Signal {
                kind: SignalKind::ApiRetry {
                    attempt: 2,
                    max: 10,
                    reason: RetryReason::Network
                },
                ..
            })
        ));
        let limited = parse_line(
            r#"{"type":"system","subtype":"api_error","error":{"rateLimits":{"remaining":0}},"retryAttempt":1,"maxRetries":10}"#,
            false,
        );
        assert!(matches!(
            limited,
            Some(SessionEvent::Signal {
                kind: SignalKind::ApiRetry {
                    reason: RetryReason::RateLimit,
                    ..
                },
                ..
            })
        ));
        let boundary = parse_line(
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted","compactMetadata":{"trigger":"auto","preTokens":968616,"postTokens":41000},"timestamp":"2026-11-01T10:00:05Z"}"#,
            false,
        );
        assert!(matches!(
            boundary,
            Some(SessionEvent::Signal {
                kind: SignalKind::CompactBoundary {
                    pre_tokens: 968_616,
                    auto: true
                },
                ..
            })
        ));
        // Other system records stay ignored.
        assert_eq!(
            parse_line(r#"{"type":"system","subtype":"api_error_other"}"#, false),
            None
        );
    }

    #[test]
    fn tools_map_to_activity_kinds() {
        assert_eq!(tool_kind("Grep"), ActivityKind::Reading);
        assert_eq!(tool_kind("WebFetch"), ActivityKind::Researching);
        assert_eq!(tool_kind("Write"), ActivityKind::Editing);
        assert_eq!(tool_kind("PowerShell"), ActivityKind::Running);
        assert_eq!(tool_kind("Agent"), ActivityKind::Delegating);
        assert_eq!(
            tool_kind("mcp__ccd_turn__update_plan"),
            ActivityKind::Planning
        );
        assert_eq!(
            tool_kind("mcp__ccd_session__start_session"),
            ActivityKind::Delegating
        );
        assert_eq!(
            tool_kind("mcp__Claude_Browser__navigate"),
            ActivityKind::Tool
        );
    }

    #[test]
    fn titles_are_read() {
        assert_eq!(
            parse_line(TITLE_LINE, false),
            Some(SessionEvent::Title("Arcade glow pass".into()))
        );
    }

    #[test]
    fn harness_prompts_are_skipped_and_pastes_collapsed() {
        assert_eq!(sanitize_prompt("<command-name>/clear</command-name>"), None);
        assert_eq!(
            sanitize_prompt("<ci-monitor-event>3 checks failed</ci-monitor-event>"),
            None
        );
        assert_eq!(
            sanitize_prompt("<side-sessions-event>done</side-sessions-event>"),
            None
        );
        assert_eq!(
            sanitize_prompt(
                "<system-reminder>note</system-reminder>\n<side-sessions-event>done</side-sessions-event>"
            ),
            None,
            "wrapped harness turns are skipped too"
        );
        assert_eq!(sanitize_prompt("[Request interrupted by user]"), None);
        assert_eq!(
            sanitize_prompt("<system-reminder>x</system-reminder>   "),
            None
        );
        assert_eq!(
            sanitize_prompt("see <pasted_content id=\"1\">secret log</pasted_content> now"),
            Some("see [pasted] now".into())
        );
        assert_eq!(
            sanitize_prompt("<system-reminder>never closed"),
            None,
            "an unterminated block drops the rest"
        );
        let long = "word ".repeat(100);
        let caption = sanitize_prompt(&long).unwrap();
        assert_eq!(caption.chars().count(), MAX_PROMPT_CHARS + 1);
        assert!(caption.ends_with('…'));
    }

    #[test]
    fn sensitive_files_are_redacted() {
        for path in [
            "C:\\repo\\.env",
            "/repo/.env.local",
            "/repo/certs/server.pem",
            "/home/me/.ssh/id_ed25519",
            "/repo/config/credentials.json",
            "/repo/secrets.yaml",
            "/home/me/.npmrc",
        ] {
            assert!(is_sensitive_path(path), "{path}");
        }
        for path in [
            "/repo/src/codex/credentials.rs",
            "/repo/src/secret_sauce.ts",
            "/repo/README.md",
            "/repo/keyboard.ts",
        ] {
            assert!(!is_sensitive_path(path), "{path}");
        }
        let line = EDIT_LINE.replace("src\\\\main.rs", ".env");
        let edit = edit(&line);
        assert!(edit.redacted);
        assert!(edit.hunks[0]
            .lines
            .iter()
            .all(|line| line.text == REDACTED_LINE));
        assert_eq!((edit.added(), edit.removed()), (1, 1));
    }

    #[test]
    fn paths_are_shown_relative_to_the_session() {
        assert!(is_inside("C:\\Repo\\src\\a.rs", "c:/repo"));
        assert!(!is_inside("C:\\repository\\a.rs", "C:\\repo"));
        assert!(!is_inside("C:\\repo", "C:\\repo"));
        assert_eq!(
            display_path("C:\\repo\\src\\a.rs", Some("C:\\repo\\")),
            "src/a.rs"
        );
        assert_eq!(
            display_path("C:\\Users\\me\\.claude\\plans\\plan.md", Some("C:\\repo")),
            "…/.claude/plans/plan.md"
        );
        assert_eq!(display_path("/a/b.rs", None), "/a/b.rs");
    }

    const TASK_FIXTURE: &str = include_str!("../tests/fixtures/claude-background-tasks.jsonl");

    fn fixture_events() -> Vec<SessionEvent> {
        let mut events = Vec::new();
        for line in TASK_FIXTURE.lines() {
            parse_events(line, false, &mut events);
        }
        events
    }

    #[test]
    fn shell_commands_are_scrubbed_and_capped() {
        let events = fixture_events();
        let commands = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Command(command) => Some(command.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(commands.len(), 1, "the Agent call is not a shell command");
        let command = &commands[0];
        assert_eq!(&*command.tool_use_id, "toolu_shell1");
        assert_eq!(&*command.tool, "PowerShell");
        assert!(command.background);
        assert_eq!(
            command.fingerprint,
            command_fingerprint(
                r"Set-Location C:\repo\desktop; $env:EXAMPLE_KEY='fake0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8'; cargo build --release --locked"
            )
        );
        assert_ne!(
            command_fingerprint("ping -n 1 x"),
            command_fingerprint("ping -n 2 x")
        );
        assert_eq!(command_fingerprint(" ls \n"), command_fingerprint("ls"));
        assert!(!command.command.contains("fake0a1b"), "{}", command.command);
        assert!(command.command.contains("cargo build --release --locked"));
        assert_eq!(
            command.description.as_deref(),
            Some("Build the desktop exe in the background")
        );
        assert_eq!(command.stamp.cwd.as_deref(), Some(r"C:\repo"));

        let long = format!("echo {}", "x ".repeat(3_000));
        let text = command_text(&long);
        assert!(text.len() <= COMMAND_BYTES);
        assert!(text.ends_with('…'));
        // The assistant record still yields its activity first, then its
        // command, then what the PLAN tracker shows for the call.
        let line = TASK_FIXTURE.lines().next().unwrap();
        let mut one = Vec::new();
        parse_events(line, false, &mut one);
        assert!(
            matches!(&one[..], [SessionEvent::Activity(activity), SessionEvent::Command(_), SessionEvent::Plan(detail)]
            if activity.kind == ActivityKind::Running
                && matches!(detail.kind, plan_records::PlanRecordKind::ToolDetail { .. }))
        );
        assert!(matches!(
            parse_line(line, false),
            Some(SessionEvent::Activity(_))
        ));
    }

    #[test]
    fn background_launches_become_task_starts() {
        let starts = fixture_events()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Task(TaskEvent::Started(start)) => Some(start),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(starts.len(), 2);
        assert_eq!(&*starts[0].task_id, "bshell001");
        assert_eq!(starts[0].kind, TaskKind::Shell);
        assert_eq!(starts[0].tool_use_id.as_deref(), Some("toolu_shell1"));
        assert_eq!(
            starts[0].output_path.as_deref(),
            Some(r"C:\Users\me\AppData\Local\Temp\claude\hash\sess\tasks\bshell001.output")
        );
        assert_eq!(&*starts[1].task_id, "a0123456789abcdef");
        assert_eq!(starts[1].kind, TaskKind::Agent);
        assert_eq!(starts[1].description.as_deref(), Some("Explore the canvas"));
        assert!(starts[1]
            .output_path
            .as_deref()
            .is_some_and(|path| path.ends_with("a0123456789abcdef.output")));
    }

    #[test]
    fn notifications_are_read_from_queue_operations_attachments_and_turns() {
        let finishes = fixture_events()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Task(TaskEvent::Finished(finish)) => Some(finish),
                _ => None,
            })
            .collect::<Vec<_>>();
        let ids = finishes
            .iter()
            .map(|finish| &*finish.task_id)
            .collect::<Vec<_>>();
        // The api-request blob, the quoted tool output, the agent's result
        // text, the removal and the rendered reminder are never read.
        assert_eq!(
            ids,
            [
                "bshell001",
                "a0123456789abcdef",
                "a0123456789abcdef",
                "a0123456789abcdef",
                "bping0001"
            ]
        );
        let shell = &finishes[0];
        assert_eq!(shell.outcome, TaskOutcome::Failed);
        assert_eq!(shell.exit_code, Some(101));
        assert_eq!(shell.tool_use_id.as_deref(), Some("toolu_shell1"));
        assert!(shell.output_path.is_some());
        assert_eq!(
            shell.stamp.at_ms,
            parse_timestamp_ms("2026-11-17T11:52:16.633Z")
        );

        let agent = &finishes[1];
        assert_eq!(agent.outcome, TaskOutcome::Completed);
        assert_eq!(&*agent.summary, "Agent \"Explore the canvas\" finished");
        assert_eq!(
            agent.usage,
            Some(TaskUsage {
                total_tokens: Some(48_210),
                tool_uses: Some(37),
                duration_ms: Some(221_000),
            })
        );
        // The absorbed copy and the repeat say the same thing.
        assert_eq!(finishes[2].outcome, TaskOutcome::Completed);
        assert_eq!(finishes[2].summary, agent.summary);
        assert_eq!(finishes[3].summary, agent.summary);
        assert_eq!(finishes[4].outcome, TaskOutcome::Killed);
        // Notifications never become prompts.
        assert!(!fixture_events()
            .iter()
            .any(|event| matches!(event, SessionEvent::Prompt(_))));
    }

    #[test]
    fn exit_codes_and_api_requests() {
        assert_eq!(exit_code_in("completed (exit code 0)"), Some(0));
        assert_eq!(exit_code_in("failed with exit code 101"), Some(101));
        assert_eq!(
            exit_code_in("failed with exit code -1073741510"),
            Some(-1_073_741_510)
        );
        assert_eq!(exit_code_in("was stopped"), None);
        assert_eq!(
            parse_usage("total_tokens: 12\ntool_uses: 3\nduration_ms: 40"),
            TaskUsage {
                total_tokens: Some(12),
                tool_uses: Some(3),
                duration_ms: Some(40),
            },
            "the older line form"
        );
        assert!(is_api_request(r#"{"type":"api-request-shape","x":1}"#));
        assert!(!is_api_request(
            r#"{"type":"user","message":"{\"type\":\"api-request"}"#
        ));
        assert_eq!(
            parse_line(TASK_FIXTURE.lines().nth(4).unwrap(), false),
            None
        );
        assert!(!valid_task_id(r"..\evil"));
        assert!(valid_task_id("b8211zizv"));
    }

    #[test]
    fn timestamps_parse_with_fractions_and_offsets() {
        assert_eq!(parse_timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp_ms("1970-01-01T00:00:01.5Z"), Some(1_500));
        assert_eq!(
            parse_timestamp_ms("2000-03-01T00:00:00.000Z"),
            Some(951_868_800_000)
        );
        assert_eq!(
            parse_timestamp_ms("2026-10-13T23:05:04.067+08:00"),
            parse_timestamp_ms("2026-10-13T15:05:04.067Z")
        );
        assert_eq!(parse_timestamp_ms("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_timestamp_ms("yesterday"), None);
    }
}
