//! ILMUcode sessions for the PLAN tracker: read from ILMUcode's own session
//! database, `~/.ilmucode/cli/db/db.sqlite` (or `$EXEPERT_ILMU_HOME`).
//!
//! ILMUcode stores a session as rows: `session` (its folder, title and
//! parent, so subagents such as Explore are child sessions), `message` and
//! `part` (one JSON blob each, with `time_updated`). A part is a reasoning
//! block, a reply, a tool call (`callID`, `tool`, `state{status,input,time}`)
//! or a step's end. Its tool names are Claude Code's (`Bash`, `Read`,
//! `TodoWrite`, `Agent`, `mcp__*`), so its rows become the same
//! [`SessionEvent`]s a Claude transcript gives, and the Claude path of the
//! tracker (and the Brain) takes them unchanged.
//!
//! The database is opened read-only and queried in short statements, so
//! ILMUcode's own checkpoints are never held back. Only the fields used are
//! extracted, each capped in SQL, and every text is scrubbed: tool output,
//! reply text and the full model requests ILMUcode logs elsewhere are never
//! read. Its credential, certificate and settings files are never opened.
//! Nothing is written.

use crate::{
    plan::SessionInfo,
    plan_records::{self, note_text, PlanRecord, ToolFields, NOTE_CHARS},
    transcript::{
        command_fingerprint, command_text, sanitize_prompt, task_text, thought_snippet, tool_kind,
        ActivityDetail, ActivityKind, AgentActivity, Prompt, SessionEvent, ShellCommand,
        SignalKind, Stamp, StopReason, TokenUsage,
    },
};
use rusqlite::{types::ValueRef, Connection, OpenFlags, Row};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Points at an ILMUcode data folder instead of `~/.ilmucode` (for tests).
pub const ILMU_HOME_ENV: &str = "EXEPERT_ILMU_HOME";
/// How often the followed session is read.
const POLL_INTERVAL: Duration = Duration::from_millis(400);
/// How often the newest session is looked up.
const DISCOVER_INTERVAL: Duration = Duration::from_secs(2);
/// How often a session's subagents are listed.
const CHILDREN_INTERVAL: Duration = Duration::from_secs(2);
/// A newer session takes over once it was written this recently and the
/// followed one has been quiet this long.
const SWITCH_QUIET: Duration = Duration::from_secs(10);
/// ILMUcode writes about once a second; a busy database is retried this long.
const BUSY_TIMEOUT: Duration = Duration::from_millis(200);
/// The most part ids remembered per session (each is a few bytes).
const MAX_SEEN_PARTS: usize = 50_000;
/// The folder, beside the database, that session keys are named under. It
/// does not exist and nothing reads it as a folder: a key only names a
/// session for the tree and the peek.
const SESSION_KEYS: &str = "sessions";
/// Child sessions ILMUcode runs as subagents.
const SUBAGENT_TASK: &str = "subagent_child";
const COMMAND_TOOLS: [&str; 3] = ["Bash", "PowerShell", "Monitor"];

pub fn ilmu_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os(ILMU_HOME_ENV).filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home));
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| PathBuf::from(home).join(".ilmucode"))
}

/// The session database inside an ILMUcode data folder.
pub fn database(home: &Path) -> PathBuf {
    home.join("cli").join("db").join("db.sqlite")
}

/// The key a session goes by in the tree and the peek.
pub fn session_path(home: &Path, id: &str) -> PathBuf {
    home.join("cli").join("db").join(SESSION_KEYS).join(id)
}

/// The session id in a key made by [`session_path`].
pub fn session_id(path: &Path) -> Option<&str> {
    let id = path.file_name()?.to_str()?;
    let keys = path.parent()?;
    let db = keys.parent()?;
    (keys.file_name()? == SESSION_KEYS && db.file_name()? == "db" && id.starts_with("sess_"))
        .then_some(id)
}

/// The folder ILMUcode saves a project's plans in.
pub fn plans_folder(directory: &str) -> PathBuf {
    Path::new(directory).join(".ilmu").join("plans")
}

/// The plan a plan-mode session saved: `<project>/.ilmu/plans/plan-<id>.md`.
pub fn plan_path(directory: &str, id: &str) -> PathBuf {
    plans_folder(directory).join(format!("plan-{id}.md"))
}

/// Open the database as a plain read-only connection, which also reads the
/// write-ahead log, where the newest rows sit.
pub fn open(home: &Path) -> rusqlite::Result<Connection> {
    let path = database(home);
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "query_only", true)?;
    Ok(connection)
}

/// One `session` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IlmuSession {
    pub id: Arc<str>,
    pub parent: Option<Arc<str>>,
    pub directory: Option<Arc<str>>,
    pub title: Option<Arc<str>>,
    /// A subagent's own session.
    pub subagent: bool,
    pub archived: bool,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl IlmuSession {
    pub fn modified(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(u64::try_from(self.updated_ms).unwrap_or(0))
    }
}

const SESSION_COLUMNS: &str =
    "id, parent_id, directory, substr(title, 1, 400), task_type, time_created, time_updated, time_archived";

fn session_from(row: &Row<'_>) -> rusqlite::Result<IlmuSession> {
    let id: String = row.get(0)?;
    let title = text(row, 3).map(|title| note_text(&title, NOTE_CHARS));
    Ok(IlmuSession {
        id: Arc::from(id.as_str()),
        parent: text(row, 1).map(|parent| Arc::from(parent.as_str())),
        directory: text(row, 2).map(|directory| Arc::from(directory.as_str())),
        title: title.filter(|title| !title.is_empty()).map(Arc::from),
        subagent: text(row, 4).as_deref() == Some(SUBAGENT_TASK),
        archived: int(row, 7).is_some(),
        created_ms: int(row, 5).unwrap_or(0),
        updated_ms: int(row, 6).unwrap_or(0),
    })
}

/// Sessions written since `since_ms`, newest first.
pub fn sessions_since(
    connection: &Connection,
    since_ms: i64,
    limit: usize,
) -> rusqlite::Result<Vec<IlmuSession>> {
    let sql = format!(
        "SELECT {SESSION_COLUMNS} FROM session WHERE time_updated >= ?1 \
         ORDER BY time_updated DESC LIMIT ?2"
    );
    let mut statement = connection.prepare(&sql)?;
    let sessions = statement
        .query_map(
            rusqlite::params![since_ms, i64::try_from(limit).unwrap_or(i64::MAX)],
            session_from,
        )?
        .collect::<rusqlite::Result<Vec<_>>>();
    sessions
}

fn first_session(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Option<IlmuSession>> {
    let mut statement = connection.prepare(sql)?;
    let first = statement
        .query_map(params, session_from)?
        .next()
        .transpose();
    first
}

fn session_row(connection: &Connection, id: &str) -> rusqlite::Result<Option<IlmuSession>> {
    let sql = format!("SELECT {SESSION_COLUMNS} FROM session WHERE id = ?1");
    first_session(connection, &sql, [id])
}

/// The newest session the user started (not a subagent, not archived).
fn newest_session(connection: &Connection) -> rusqlite::Result<Option<IlmuSession>> {
    let sql = format!(
        "SELECT {SESSION_COLUMNS} FROM session WHERE parent_id IS NULL \
         AND time_archived IS NULL ORDER BY time_updated DESC LIMIT 1"
    );
    first_session(connection, &sql, [])
}

/// The branch the newest prompt of a session was sent on.
pub fn session_branch(connection: &Connection, id: &str) -> Option<Arc<str>> {
    connection
        .query_row(
            "SELECT substr(json_extract(data, '$.contextSnapshot.envInfo.gitBranch'), 1, 200) \
             FROM message WHERE session_id = ?1 AND data LIKE '%\"gitBranch\"%' \
             ORDER BY time_created DESC LIMIT 1",
            [id],
            |row| Ok(text(row, 0)),
        )
        .ok()
        .flatten()
        .map(|branch| note_text(&branch, 120))
        .filter(|branch| !branch.is_empty())
        .map(Arc::from)
}

/// The tracker's labels for a session.
pub fn session_info(session: &IlmuSession, branch: Option<Arc<str>>) -> SessionInfo {
    let project = session.directory.as_deref().and_then(|directory| {
        Path::new(directory)
            .file_name()
            .map(|name| Arc::from(name.to_string_lossy().as_ref()))
    });
    SessionInfo {
        id: Some(session.id.clone()),
        title: session.title.clone(),
        project,
        branch,
        cwd: session.directory.clone(),
        first_prompt: None,
        started_ms: Some(session.created_ms),
    }
}

fn text(row: &Row<'_>, index: usize) -> Option<String> {
    match row.get_ref(index).ok()? {
        ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}

fn int(row: &Row<'_>, index: usize) -> Option<i64> {
    match row.get_ref(index).ok()? {
        ValueRef::Integer(value) => Some(value),
        ValueRef::Real(value) if value.is_finite() => Some(value as i64),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// One session's rows as events

/// What a message says that its parts need.
#[derive(Debug, Clone, Default)]
struct MessageMeta {
    user_prompt: bool,
    assistant: bool,
    created_ms: i64,
    model: Option<String>,
    usage: Option<TokenUsage>,
}

/// One `part` row, with only the fields the tracker uses.
#[derive(Debug, Clone, Default)]
struct PartRow {
    id: String,
    message_id: String,
    session_id: String,
    created_ms: i64,
    updated_ms: i64,
    kind: Option<String>,
    tool: Option<String>,
    call_id: Option<String>,
    status: Option<String>,
    tool_start: Option<i64>,
    tool_end: Option<i64>,
    start: Option<i64>,
    text: Option<String>,
    command: Option<String>,
    description: Option<String>,
    file_path: Option<String>,
    pattern: Option<String>,
    url: Option<String>,
    query: Option<String>,
    todos: Option<String>,
    reason: Option<String>,
    background: bool,
    /// A step-finish part's tokens: the step's whole usage.
    step_usage: Option<TokenUsage>,
}

const PART_COLUMNS: &str = "id, message_id, session_id, time_created, time_updated, \
    json_extract(data, '$.type'), \
    substr(json_extract(data, '$.tool'), 1, 200), \
    substr(json_extract(data, '$.callID'), 1, 200), \
    json_extract(data, '$.state.status'), \
    json_extract(data, '$.state.time.start'), \
    json_extract(data, '$.state.time.end'), \
    json_extract(data, '$.time.start'), \
    substr(json_extract(data, '$.text'), 1, 4000), \
    substr(json_extract(data, '$.state.input.command'), 1, 4096), \
    substr(json_extract(data, '$.state.input.description'), 1, 1000), \
    substr(json_extract(data, '$.state.input.file_path'), 1, 1000), \
    substr(json_extract(data, '$.state.input.pattern'), 1, 1000), \
    substr(json_extract(data, '$.state.input.url'), 1, 2000), \
    substr(json_extract(data, '$.state.input.query'), 1, 1000), \
    CASE WHEN length(json_extract(data, '$.state.input.todos')) <= 65536 \
        THEN json_extract(data, '$.state.input.todos') END, \
    json_extract(data, '$.reason'), \
    json_extract(data, '$.state.input.run_in_background'),     json_extract(data, '$.tokens.input'),     json_extract(data, '$.tokens.output'),     json_extract(data, '$.tokens.reasoning'),     json_extract(data, '$.tokens.cache.read'),     json_extract(data, '$.tokens.cache.write')";

fn part_from(row: &Row<'_>) -> rusqlite::Result<PartRow> {
    Ok(PartRow {
        id: row.get(0)?,
        message_id: row.get(1)?,
        session_id: row.get(2)?,
        created_ms: int(row, 3).unwrap_or(0),
        updated_ms: int(row, 4).unwrap_or(0),
        kind: text(row, 5),
        tool: text(row, 6),
        call_id: text(row, 7),
        status: text(row, 8),
        tool_start: int(row, 9),
        tool_end: int(row, 10),
        start: int(row, 11),
        text: text(row, 12),
        command: text(row, 13),
        description: text(row, 14),
        file_path: text(row, 15),
        pattern: text(row, 16),
        url: text(row, 17),
        query: text(row, 18),
        todos: text(row, 19),
        reason: text(row, 20),
        background: int(row, 21).is_some_and(|value| value != 0),
        step_usage: usage_from(row, 22),
    })
}

const MESSAGE_COLUMNS: &str = "id, time_created, time_updated, \
    json_extract(data, '$.role'), \
    json_extract(data, '$.semantics.kind'), \
    substr(coalesce(json_extract(data, '$.modelID'), json_extract(data, '$.model.modelID')), 1, 120), \
    json_extract(data, '$.tokens.input'), \
    json_extract(data, '$.tokens.output'), \
    json_extract(data, '$.tokens.reasoning'), \
    json_extract(data, '$.tokens.cache.read'), \
    json_extract(data, '$.tokens.cache.write'), \
    substr(json_extract(data, '$.contextSnapshot.envInfo.gitBranch'), 1, 200)";

struct MessageRow {
    id: String,
    updated_ms: i64,
    meta: MessageMeta,
    branch: Option<String>,
}

/// Tokens from five columns (input, output, reasoning, cache read, cache
/// write) starting at `first`; none when all are missing or zero, as they
/// are while a message is still being written.
fn usage_from(row: &Row<'_>, first: usize) -> Option<TokenUsage> {
    let tokens =
        [0, 1, 2, 3, 4].map(|offset| int(row, first + offset).and_then(|n| u64::try_from(n).ok()));
    let [input, output, reasoning, read, write] = tokens.map(Option::unwrap_or_default);
    let usage = TokenUsage {
        context: input + read + write,
        output,
        thinking: reasoning,
        input,
        cache_write: write,
        cache_read: read,
    };
    (usage.context > 0 || usage.output > 0).then_some(usage)
}

fn message_from(row: &Row<'_>) -> rusqlite::Result<MessageRow> {
    let role = text(row, 3);
    let kind = text(row, 4);
    let usage = usage_from(row, 6);
    Ok(MessageRow {
        id: row.get(0)?,
        updated_ms: int(row, 2).unwrap_or(0),
        meta: MessageMeta {
            user_prompt: role.as_deref() == Some("user") && kind.as_deref() == Some("user_prompt"),
            assistant: role.as_deref() == Some("assistant"),
            created_ms: int(row, 1).unwrap_or(0),
            model: text(row, 5).filter(|model| !model.is_empty()),
            usage,
        },
        branch: text(row, 11).filter(|branch| !branch.trim().is_empty()),
    })
}

/// How far a part has been reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Started,
    Ended,
}

/// One ILMUcode session read from its first row, then only what changes:
/// the followed session, a peeked one, or a Brain lane.
pub struct IlmuTail {
    home: PathBuf,
    id: Arc<str>,
    connection: Option<Connection>,
    /// The session and its subagents' sessions.
    family: Vec<String>,
    children_checked: Option<Instant>,
    message_cursor: i64,
    part_cursor: i64,
    messages: HashMap<String, MessageMeta>,
    parts: HashMap<String, Seen>,
    session: Option<IlmuSession>,
    branch: Option<String>,
    /// A finished step's tokens whose message had none when its parts were
    /// read (a live step): they ride on the next event, under that step's
    /// message, so they count once.
    pending_usage: Option<(String, TokenUsage)>,
    /// Messages whose tokens have been sent.
    usage_sent: HashSet<String>,
    /// When a read last found something new.
    pub(crate) last_growth: Instant,
}

impl IlmuTail {
    pub fn new(home: PathBuf, id: &str) -> Self {
        Self {
            home,
            id: Arc::from(id),
            connection: None,
            family: vec![id.to_owned()],
            children_checked: None,
            message_cursor: 0,
            part_cursor: 0,
            messages: HashMap::new(),
            parts: HashMap::new(),
            session: None,
            branch: None,
            pending_usage: None,
            usage_sent: HashSet::new(),
            last_growth: Instant::now(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn connection(&mut self) -> Option<&Connection> {
        if self.connection.is_none() {
            self.connection = open(&self.home).ok();
        }
        self.connection.as_ref()
    }

    /// The session's labels, read now.
    pub fn info(&mut self) -> Option<SessionInfo> {
        let id = self.id.clone();
        let connection = self.connection()?;
        let session = session_row(connection, &id).ok()??;
        let branch = session_branch(connection, &id);
        self.branch = branch.as_deref().map(str::to_owned);
        self.session = Some(session.clone());
        Some(session_info(&session, branch))
    }

    /// The events of every row added or changed since the last read.
    pub fn read_new(&mut self) -> Vec<SessionEvent> {
        let id = self.id.clone();
        let refresh_children = self
            .children_checked
            .is_none_or(|checked| checked.elapsed() >= CHILDREN_INTERVAL);
        let family = self.family.clone();
        let (message_cursor, part_cursor) = (self.message_cursor, self.part_cursor);
        let Some(connection) = self.connection() else {
            return Vec::new();
        };
        let read = (|| -> rusqlite::Result<_> {
            let session = session_row(connection, &id)?;
            let children = if refresh_children {
                let mut statement =
                    connection.prepare("SELECT id FROM session WHERE parent_id = ?1")?;
                let rows = statement.query_map([&*id], |row| row.get::<_, String>(0))?;
                Some(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            } else {
                None
            };
            let family = match &children {
                Some(children) => std::iter::once(id.to_string())
                    .chain(children.iter().cloned())
                    .collect(),
                None => family,
            };
            let marks = vec!["?"; family.len()].join(", ");
            let at = family.len() + 1;
            let mut statement = connection.prepare(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM message WHERE session_id IN ({marks}) \
                 AND time_updated >= ?{at} ORDER BY time_updated, id"
            ))?;
            let params = family
                .iter()
                .map(|id| rusqlite::types::Value::Text(id.clone()))
                .chain([rusqlite::types::Value::Integer(message_cursor)]);
            let messages = statement
                .query_map(rusqlite::params_from_iter(params), message_from)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut statement = connection.prepare(&format!(
                "SELECT {PART_COLUMNS} FROM part WHERE session_id IN ({marks}) \
                 AND time_updated >= ?{at} ORDER BY time_created, sequence, id"
            ))?;
            let params = family
                .iter()
                .map(|id| rusqlite::types::Value::Text(id.clone()))
                .chain([rusqlite::types::Value::Integer(part_cursor)]);
            let parts = statement
                .query_map(rusqlite::params_from_iter(params), part_from)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((session, family, messages, parts))
        })();
        let (session, family, messages, parts) = match read {
            Ok(read) => read,
            Err(_) => {
                // Reopen next time: the file may have been replaced.
                self.connection = None;
                return Vec::new();
            }
        };
        if refresh_children {
            self.children_checked = Some(Instant::now());
        }
        self.family = family;
        let mut events = Vec::new();
        if let Some(session) = session {
            let renamed = session.title.is_some()
                && self.session.as_ref().map(|old| &old.title) != Some(&session.title);
            if renamed {
                if let Some(title) = &session.title {
                    events.push(SessionEvent::Title(title.to_string()));
                }
            }
            self.session = Some(session);
        }
        for message in messages {
            self.message_cursor = self.message_cursor.max(message.updated_ms);
            if message.meta.user_prompt {
                if let Some(branch) = message.branch {
                    self.branch = Some(note_text(&branch, 120));
                }
            }
            self.messages.insert(message.id, message.meta);
        }
        for part in parts {
            self.part_cursor = self.part_cursor.max(part.updated_ms);
            self.translate(&part, &mut events);
        }
        if self.parts.len() > MAX_SEEN_PARTS {
            // Very long sessions: forget finished parts; a changed one would
            // only repeat its start.
            self.parts.retain(|_, seen| *seen == Seen::Started);
        }
        if !events.is_empty() {
            self.last_growth = Instant::now();
        }
        events
    }

    fn stamp(&self, at_ms: i64, subagent: bool) -> Stamp {
        Stamp {
            at_ms: Some(at_ms),
            cwd: self
                .session
                .as_ref()
                .and_then(|session| session.directory.as_deref())
                .map(str::to_owned),
            branch: self.branch.clone(),
            subagent,
        }
    }

    fn translate(&mut self, part: &PartRow, out: &mut Vec<SessionEvent>) {
        let first = out.len();
        self.translate_part(part, out);
        if part.session_id != *self.id {
            return;
        }
        // Tokens already known travel with the first event of their message;
        // a live step's arrive with its end and ride on the next event.
        for event in &mut out[first..] {
            let SessionEvent::Activity(activity) = event else {
                continue;
            };
            if let Some(id) = activity.message_id.clone() {
                if activity.usage.is_some() {
                    if self
                        .pending_usage
                        .as_ref()
                        .is_some_and(|(pending, _)| *pending == id)
                    {
                        self.pending_usage = None;
                    }
                    self.usage_sent.insert(id);
                    continue;
                }
            }
            if let Some((id, usage)) = self.pending_usage.take() {
                activity.usage = Some(usage);
                activity.message_id = Some(id.clone());
                self.usage_sent.insert(id);
            }
        }
        if self.usage_sent.len() > MAX_SEEN_PARTS {
            self.usage_sent.clear();
        }
    }

    fn translate_part(&mut self, part: &PartRow, out: &mut Vec<SessionEvent>) {
        let subagent = part.session_id != *self.id;
        let seen = self.parts.get(&part.id).copied();
        let meta = self
            .messages
            .get(&part.message_id)
            .cloned()
            .unwrap_or_default();
        let activity = |kind, stamp: Stamp, tool: Option<String>, detail| {
            SessionEvent::Activity(AgentActivity {
                kind,
                tool,
                usage: meta.usage,
                model: meta.model.clone(),
                message_id: Some(part.message_id.clone()),
                stamp,
                detail,
            })
        };
        match part.kind.as_deref() {
            Some("text") if seen.is_none() => {
                if meta.user_prompt {
                    if let Some(text) = part.text.as_deref().and_then(sanitize_prompt) {
                        out.push(SessionEvent::Prompt(Prompt {
                            text,
                            stamp: self.stamp(meta.created_ms.max(part.created_ms), subagent),
                        }));
                    }
                } else if meta.assistant {
                    let at = part.start.unwrap_or(part.created_ms);
                    out.push(activity(
                        ActivityKind::Responding,
                        self.stamp(at, subagent),
                        None,
                        ActivityDetail::default(),
                    ));
                }
                self.parts.insert(part.id.clone(), Seen::Ended);
            }
            Some("reasoning") if seen.is_none() => {
                let at = part.start.unwrap_or(part.created_ms);
                let detail = ActivityDetail {
                    thought: part.text.as_deref().and_then(thought_snippet),
                    ..ActivityDetail::default()
                };
                out.push(activity(
                    ActivityKind::Thinking,
                    self.stamp(at, subagent),
                    None,
                    detail,
                ));
                self.parts.insert(part.id.clone(), Seen::Ended);
            }
            Some("step-finish") if seen.is_none() => {
                if let Some(usage) = part.step_usage.filter(|_| !subagent) {
                    if !self.usage_sent.contains(&part.message_id) {
                        self.pending_usage = Some((part.message_id.clone(), usage));
                    }
                }
                if part.reason.as_deref() == Some("stop") && meta.assistant {
                    let detail = ActivityDetail {
                        stop_reason: Some(StopReason::EndTurn),
                        ..ActivityDetail::default()
                    };
                    out.push(activity(
                        ActivityKind::Responding,
                        self.stamp(part.updated_ms, subagent),
                        None,
                        detail,
                    ));
                }
                self.parts.insert(part.id.clone(), Seen::Ended);
            }
            Some("tool") if seen != Some(Seen::Ended) => {
                let (Some(tool), Some(call)) = (part.tool.as_deref(), part.call_id.as_deref())
                else {
                    return;
                };
                let call: Arc<str> = Arc::from(call);
                let started = part.tool_start.unwrap_or(part.created_ms);
                if seen.is_none() {
                    let detail = ActivityDetail {
                        tool_use_id: Some(call.clone()),
                        ..ActivityDetail::default()
                    };
                    out.push(activity(
                        tool_kind(tool),
                        self.stamp(started, subagent),
                        Some(tool.to_owned()),
                        detail,
                    ));
                    self.tool_records(part, tool, &call, started, subagent, out);
                    self.parts.insert(part.id.clone(), Seen::Started);
                }
                let ended = part.tool_end.unwrap_or(part.updated_ms);
                match part.status.as_deref() {
                    Some("completed") => {
                        out.push(SessionEvent::Signal {
                            kind: SignalKind::ToolDone { tool_use_id: call },
                            stamp: self.stamp(ended, subagent),
                        });
                        self.parts.insert(part.id.clone(), Seen::Ended);
                    }
                    Some("error") | Some("cancelled") => {
                        let detail = ActivityDetail {
                            tool_use_id: Some(call),
                            ..ActivityDetail::default()
                        };
                        out.push(activity(
                            ActivityKind::Error,
                            self.stamp(ended, subagent),
                            Some(tool.to_owned()),
                            detail,
                        ));
                        self.parts.insert(part.id.clone(), Seen::Ended);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// A tool call's plan records (its detail, a TodoWrite list, a plan sent
    /// for approval) and, for a shell call, its command.
    fn tool_records(
        &self,
        part: &PartRow,
        tool: &str,
        call: &Arc<str>,
        at: i64,
        subagent: bool,
        out: &mut Vec<SessionEvent>,
    ) {
        let todos = part
            .todos
            .as_deref()
            .and_then(|todos| serde_json::from_str::<serde_json::Value>(todos).ok());
        // A plan-mode session saves its plan beside the project; the tracker
        // reads it only while it is shown.
        let plan_file = (tool == "ExitPlanMode")
            .then(|| {
                let directory = self.session.as_ref()?.directory.as_deref()?;
                let path = plan_path(directory, &self.id);
                path.is_file().then(|| path.to_string_lossy().into_owned())
            })
            .flatten();
        let fields = ToolFields {
            command: part.command.as_deref(),
            description: part.description.as_deref(),
            file_path: part.file_path.as_deref(),
            pattern: part.pattern.as_deref(),
            url: part.url.as_deref(),
            query: part.query.as_deref(),
            todos: todos.as_ref(),
            plan_file_path: plan_file.as_deref(),
            ..ToolFields::default()
        };
        let seq = u64::try_from(part.created_ms).unwrap_or(0);
        for kind in plan_records::tool_records(tool, Some(call), &fields) {
            out.push(SessionEvent::Plan(Arc::new(PlanRecord {
                kind,
                stamp: self.stamp(at, subagent),
                seq,
            })));
        }
        if COMMAND_TOOLS.contains(&tool) {
            if let Some(command) = part.command.as_deref() {
                out.push(SessionEvent::Command(Arc::new(ShellCommand {
                    tool_use_id: call.clone(),
                    tool: Arc::from(tool),
                    command: Arc::from(command_text(command)),
                    description: part
                        .description
                        .as_deref()
                        .map(task_text)
                        .filter(|text| !text.is_empty())
                        .map(Arc::from),
                    background: part.background,
                    fingerprint: command_fingerprint(command),
                    stamp: self.stamp(at, subagent),
                })));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The reader: the newest session, followed on its own thread

pub enum IlmuCommand {
    /// Read only while someone watches.
    Active(bool),
    /// Follow this session and stay on it (`Some`), or go back to the newest
    /// one (`None`).
    Follow(Option<String>),
    Shutdown,
}

pub enum IlmuReport {
    /// A new session is followed, by its key and labels.
    Following {
        path: PathBuf,
        info: SessionInfo,
    },
    Events(Vec<SessionEvent>),
}

pub struct IlmuReader {
    commands: Sender<IlmuCommand>,
    reports: Receiver<IlmuReport>,
}

impl IlmuReader {
    pub fn spawn(home: PathBuf) -> std::io::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (report_tx, reports) = mpsc::channel();
        thread::Builder::new()
            .name("exepert-plan-ilmu".to_owned())
            .spawn(move || run(home, command_rx, report_tx))?;
        Ok(Self { commands, reports })
    }

    pub fn send(&self, command: IlmuCommand) {
        let _ = self.commands.send(command);
    }

    pub fn try_iter(&self) -> impl Iterator<Item = IlmuReport> + '_ {
        self.reports.try_iter()
    }
}

impl Drop for IlmuReader {
    fn drop(&mut self) {
        let _ = self.commands.send(IlmuCommand::Shutdown);
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

fn run(home: PathBuf, commands: Receiver<IlmuCommand>, reports: Sender<IlmuReport>) {
    let mut active = false;
    let mut followed: Option<IlmuTail> = None;
    let mut last_discover: Option<Instant> = None;
    let mut pinned: Option<String> = None;
    let mut connection: Option<Connection> = None;
    loop {
        loop {
            match commands.try_recv() {
                Ok(IlmuCommand::Active(on)) => active = on,
                Ok(IlmuCommand::Follow(id)) => {
                    pinned = id;
                    last_discover = None;
                    if pinned.is_none() {
                        followed = None;
                    }
                }
                Ok(IlmuCommand::Shutdown) | Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => break,
            }
        }
        if active {
            if last_discover.is_none_or(|last| last.elapsed() >= DISCOVER_INTERVAL) {
                last_discover = Some(Instant::now());
                if connection.is_none() && database(&home).is_file() {
                    connection = open(&home).ok();
                }
                let candidate = connection.as_ref().and_then(|connection| {
                    let found = match &pinned {
                        Some(id) => session_row(connection, id),
                        None => newest_session(connection),
                    };
                    found.ok().flatten()
                });
                if candidate.is_none() {
                    // Missing or replaced: open again next time.
                    connection = None;
                }
                if let Some(session) = candidate {
                    let switch = match &followed {
                        None => true,
                        Some(current) if current.id() == &*session.id => false,
                        Some(_) if pinned.is_some() => true,
                        Some(current) => {
                            let fresh = now_ms() - session.updated_ms
                                <= i64::try_from(SWITCH_QUIET.as_millis()).unwrap_or(i64::MAX);
                            fresh && current.last_growth.elapsed() >= SWITCH_QUIET
                        }
                    };
                    if switch {
                        let mut tail = IlmuTail::new(home.clone(), &session.id);
                        let info = tail.info().unwrap_or_else(|| session_info(&session, None));
                        if reports
                            .send(IlmuReport::Following {
                                path: session_path(&home, &session.id),
                                info,
                            })
                            .is_err()
                        {
                            return;
                        }
                        followed = Some(tail);
                    }
                }
            }
            if let Some(tail) = followed.as_mut() {
                let events = tail.read_new();
                if !events.is_empty() && reports.send(IlmuReport::Events(events)).is_err() {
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        claude_code::{plan as claude, sessions::tests::scratch_dir},
        plan::{AgentKind, PlanTracker},
        plan_records::ItemStatus,
    };

    /// A small ILMUcode database with ILMUcode's own schema (the columns
    /// read here) and fake rows: a prompt, a thought, a TodoWrite list, a
    /// Bash call, a failed Read, an Explore subagent and the turn's end.
    /// The folder the fixture's sessions work in, as the platform writes it.
    const FIXTURE_DIR: &str = if cfg!(windows) {
        r"C:\work\lecture-notes"
    } else {
        "/work/lecture-notes"
    };

    pub(crate) fn fixture_home(name: &str) -> PathBuf {
        let home = scratch_dir(name);
        let db = database(&home);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let connection = Connection::open(&db).unwrap();
        connection
            .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        connection
            .execute_batch(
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
            )
            .unwrap();
        let sessions = [
            (
                "sess_main",
                None,
                "interactive",
                "Collect lecture links",
                1_000,
                9_000,
            ),
            (
                "sess_child",
                Some("sess_main"),
                SUBAGENT_TASK,
                "Map pages",
                3_000,
                4_000,
            ),
            ("sess_old", None, "interactive", "Older work", 100, 200),
        ];
        for (id, parent, task, title, created, updated) in sessions {
            connection
                .execute(
                    "INSERT INTO session (id, project_id, parent_id, slug, directory, title, version,
                       time_created, time_updated, task_type)
                     VALUES (?1, 'proj', ?2, 's', ?7, ?3, '0.16', ?4, ?5, ?6)",
                    rusqlite::params![id, parent, title, created, updated, task, FIXTURE_DIR],
                )
                .unwrap();
        }
        let messages = [
            (
                "msg_u",
                "sess_main",
                1_000,
                r#"{"role":"user","semantics":{"kind":"user_prompt"},"model":{"modelID":"ilmu-glm-5.3-flash","variant":"high"},"contextSnapshot":{"envInfo":{"gitBranch":"feat/links"}}}"#,
            ),
            (
                "msg_a",
                "sess_main",
                1_100,
                r#"{"role":"assistant","modelID":"ilmu-glm-5.3-flash","tokens":{"input":900,"output":40,"reasoning":10,"cache":{"read":100,"write":0}},"finish":"stop"}"#,
            ),
            (
                "msg_c",
                "sess_child",
                3_000,
                r#"{"role":"assistant","modelID":"ilmu-glm-5.3-flash","agent":"ilmu-Explore"}"#,
            ),
        ];
        for (id, session, at, data) in messages {
            connection
                .execute(
                    "INSERT INTO message (id, session_id, time_created, time_updated, data)
                     VALUES (?1, ?2, ?3, ?3, ?4)",
                    rusqlite::params![id, session, at, data],
                )
                .unwrap();
        }
        let parts = [
            (
                "p1",
                "msg_u",
                "sess_main",
                1_000,
                0,
                r#"{"type":"text","text":"Collect the lecture links for modules 2-8"}"#,
            ),
            (
                "p2",
                "msg_a",
                "sess_main",
                1_200,
                0,
                r#"{"type":"reasoning","text":"Start with the course outline.","time":{"start":1200,"end":1500}}"#,
            ),
            (
                "p3",
                "msg_a",
                "sess_main",
                1_600,
                1,
                r#"{"type":"tool","callID":"call_todo","tool":"TodoWrite","state":{"status":"completed","input":{"todos":[{"content":"Open module 2","status":"completed"},{"content":"Collect links","status":"in_progress"},{"content":"Save the list","status":"pending"}]},"time":{"start":1600,"end":1610}}}"#,
            ),
            (
                "p4",
                "msg_a",
                "sess_main",
                2_000,
                2,
                r#"{"type":"tool","callID":"call_bash","tool":"Bash","state":{"status":"completed","input":{"command":"ls modules","description":"List the modules"},"output":"never read","time":{"start":2000,"end":2400}}}"#,
            ),
            (
                "p5",
                "msg_a",
                "sess_main",
                2_500,
                3,
                r#"{"type":"tool","callID":"call_read","tool":"Read","state":{"status":"error","input":{"file_path":"C:\\work\\a\\b\\c\\notes.md"},"time":{"start":2500,"end":2600}}}"#,
            ),
            (
                "p6",
                "msg_c",
                "sess_child",
                3_100,
                0,
                r#"{"type":"tool","callID":"call_child","tool":"Read","state":{"status":"completed","input":{"file_path":"x.md"},"time":{"start":3100,"end":3200}}}"#,
            ),
            (
                "p7",
                "msg_a",
                "sess_main",
                5_000,
                4,
                r#"{"type":"text","text":"Here are the links.","time":{"start":5000,"end":5100}}"#,
            ),
            (
                "p8",
                "msg_a",
                "sess_main",
                5_200,
                5,
                r#"{"type":"step-finish","reason":"stop","tokens":{"total":1}}"#,
            ),
        ];
        for (id, message, session, at, sequence, data) in parts {
            connection
                .execute(
                    "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data, sequence)
                     VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)",
                    rusqlite::params![id, message, session, at, data, sequence],
                )
                .unwrap();
        }
        home
    }

    fn tracker_for(events: &[SessionEvent], info: SessionInfo) -> PlanTracker {
        let mut tracker = PlanTracker::new(AgentKind::Ilmu);
        tracker.reset(info);
        for event in events {
            claude::observe(&mut tracker, event);
        }
        tracker
    }

    #[test]
    fn session_keys_name_sessions_and_nothing_else() {
        let home = PathBuf::from(r"C:\Users\me\.ilmucode");
        let key = session_path(&home, "sess_abc");
        assert_eq!(session_id(&key), Some("sess_abc"));
        assert_eq!(session_id(&database(&home)), None);
        assert_eq!(session_id(Path::new(r"C:\x\sessions\sess_abc")), None);
        #[cfg(windows)]
        assert_eq!(
            plan_path(r"C:\work\repo", "sess_abc"),
            PathBuf::from(r"C:\work\repo\.ilmu\plans\plan-sess_abc.md")
        );
        #[cfg(not(windows))]
        assert_eq!(
            plan_path("/work/repo", "sess_abc"),
            PathBuf::from("/work/repo/.ilmu/plans/plan-sess_abc.md")
        );
    }

    #[test]
    fn a_session_replays_its_checklist_tools_subagent_and_turn() {
        let home = fixture_home("ilmu-replay");
        let mut tail = IlmuTail::new(home.clone(), "sess_main");
        let info = tail.info().expect("the session row");
        assert_eq!(info.title.as_deref(), Some("Collect lecture links"));
        assert_eq!(info.branch.as_deref(), Some("feat/links"));
        assert_eq!(info.project.as_deref(), Some("lecture-notes"));
        let events = tail.read_new();
        let tracker = tracker_for(&events, info);
        let run = tracker.current_run().expect("the TodoWrite list");
        let statuses = run.steps.iter().map(|step| step.status).collect::<Vec<_>>();
        assert_eq!(
            statuses,
            [
                ItemStatus::Completed,
                ItemStatus::InProgress,
                ItemStatus::Pending
            ]
        );
        let bash = tracker
            .tools()
            .iter()
            .find(|tool| &*tool.name == "Bash")
            .expect("the Bash call");
        assert_eq!(bash.detail.as_deref(), Some("List the modules"));
        assert_eq!((bash.started_ms, bash.ended_ms), (2_000, Some(2_400)));
        let read = tracker
            .tools()
            .iter()
            .find(|tool| &*tool.id == "call_read")
            .expect("the failed Read");
        assert!(read.failed);
        let child = tracker
            .tools()
            .iter()
            .find(|tool| &*tool.id == "call_child")
            .expect("the subagent's call");
        assert!(child.subagent);
        assert_eq!(
            tracker.session.first_prompt.as_deref(),
            Some("Collect the lecture links for modules 2-8")
        );
        // Tool output never crosses; the shell command does, scrubbed.
        assert!(events
            .iter()
            .all(|event| !format!("{event:?}").contains("never read")));
        assert!(events.iter().any(|event| matches!(
            event,
            SessionEvent::Command(command) if &*command.command == "ls modules"
        )));
        let thought = events.iter().find_map(|event| match event {
            SessionEvent::Activity(activity) if activity.kind == ActivityKind::Thinking => {
                activity.detail.thought.clone()
            }
            _ => None,
        });
        assert_eq!(thought.as_deref(), Some("Start with the course outline."));
        let ended = events.iter().any(|event| {
            matches!(
                event,
                SessionEvent::Activity(activity)
                    if activity.detail.stop_reason == Some(StopReason::EndTurn)
            )
        });
        assert!(ended, "the step's end closes the turn");
        // Nothing new, nothing repeated.
        assert!(tail.read_new().is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_running_tool_ends_when_its_row_changes() {
        let home = fixture_home("ilmu-running");
        let mut tail = IlmuTail::new(home.clone(), "sess_main");
        tail.info();
        tail.read_new();
        let writer = Connection::open(database(&home)).unwrap();
        writer
            .execute(
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data, sequence)
                 VALUES ('p9', 'msg_a', 'sess_main', 9000, 9000,
                   '{\"type\":\"tool\",\"callID\":\"call_new\",\"tool\":\"Grep\",\"state\":{\"status\":\"running\",\"input\":{\"pattern\":\"lecture\"},\"time\":{\"start\":9000}}}', 6)",
                [],
            )
            .unwrap();
        let started = tail.read_new();
        assert!(started.iter().any(|event| matches!(
            event,
            SessionEvent::Activity(activity) if activity.tool.as_deref() == Some("Grep")
        )));
        assert!(!started
            .iter()
            .any(|event| matches!(event, SessionEvent::Signal { .. })));
        writer
            .execute(
                "UPDATE part SET time_updated = 9500, data = json_set(json_set(data,
                   '$.state.status', 'completed'), '$.state.time.end', 9500) WHERE id = 'p9'",
                [],
            )
            .unwrap();
        let ended = tail.read_new();
        assert_eq!(ended.len(), 1, "only the end: {ended:?}");
        assert!(matches!(
            &ended[0],
            SessionEvent::Signal { kind: SignalKind::ToolDone { tool_use_id }, stamp }
                if &**tool_use_id == "call_new" && stamp.at_ms == Some(9_500)
        ));
        drop(writer);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_live_steps_tokens_ride_on_the_next_event_once() {
        let home = fixture_home("ilmu-usage");
        let mut tail = IlmuTail::new(home.clone(), "sess_main");
        tail.info();
        tail.read_new();
        let writer = Connection::open(database(&home)).unwrap();
        // A step still being written: its message has no tokens yet.
        writer
            .execute_batch(
                r#"INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES
                   ('msg_live', 'sess_main', 9000, 9000, '{"role":"assistant","modelID":"ilmu-glm-5.3","tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}}');
                   INSERT INTO part (id, message_id, session_id, time_created, time_updated, data, sequence) VALUES
                   ('q1', 'msg_live', 'sess_main', 9001, 9001, '{"type":"reasoning","text":"next","time":{"start":9001,"end":9002}}', 0),
                   ('q2', 'msg_live', 'sess_main', 9100, 9100, '{"type":"step-finish","reason":"tool-calls","tokens":{"input":5000,"output":70,"reasoning":5,"cache":{"read":250000,"write":0}}}', 1);"#,
            )
            .unwrap();
        let first = tail.read_new();
        let thinking = first
            .iter()
            .find_map(|event| match event {
                SessionEvent::Activity(activity) => Some(activity),
                _ => None,
            })
            .expect("the thought");
        assert_eq!(thinking.usage, None, "no tokens while the step is written");
        writer
            .execute_batch(
                r#"INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES
                   ('msg_next', 'sess_main', 9200, 9200, '{"role":"assistant","modelID":"ilmu-glm-5.3"}');
                   INSERT INTO part (id, message_id, session_id, time_created, time_updated, data, sequence) VALUES
                   ('q3', 'msg_next', 'sess_main', 9201, 9201, '{"type":"tool","callID":"call_q","tool":"Read","state":{"status":"running","input":{"file_path":"a.md"},"time":{"start":9201}}}', 0);"#,
            )
            .unwrap();
        let next = tail.read_new();
        let carried = next
            .iter()
            .find_map(|event| match event {
                SessionEvent::Activity(activity) => Some(activity),
                _ => None,
            })
            .expect("the Read");
        assert_eq!(carried.message_id.as_deref(), Some("msg_live"));
        assert_eq!(carried.usage.map(|usage| usage.context), Some(255_000));
        assert_eq!(carried.usage.map(|usage| usage.output), Some(70));
        drop(writer);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_index_lists_sessions_newest_first_with_subagents_marked() {
        let home = fixture_home("ilmu-index");
        let connection = open(&home).unwrap();
        let sessions = sessions_since(&connection, 0, 10).unwrap();
        let ids = sessions.iter().map(|s| &*s.id).collect::<Vec<_>>();
        assert_eq!(ids, ["sess_main", "sess_child", "sess_old"]);
        assert!(sessions[1].subagent);
        assert_eq!(sessions[1].parent.as_deref(), Some("sess_main"));
        assert_eq!(
            session_branch(&connection, "sess_main").as_deref(),
            Some("feat/links")
        );
        assert_eq!(
            newest_session(&connection).unwrap().unwrap().id.as_ref(),
            "sess_main"
        );
        // Read-only: a write is refused.
        assert!(connection
            .execute("DELETE FROM session WHERE id = 'sess_old'", [])
            .is_err());
        drop(connection);
        let _ = std::fs::remove_dir_all(&home);
    }
}
