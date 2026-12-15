//! Lanes: every agent session running now, followed at once.
//!
//! A worker ([`LanesWorker`]) finds the sessions written in the last minute
//! (Claude Code transcripts, Codex rollouts, ILMUcode sessions) and tails
//! each, turning every one into the same [`SessionEvent`]s. A lane retires
//! after a few quiet minutes. Everything here only reads.
//!
//! There is no most: three hundred sessions get three hundred lanes. What
//! is bounded is the work. A pass opens new sessions only for so long and
//! leaves the rest to the next ([`OPEN_BUDGET`]); among many, a session
//! that wrote nothing is read less and less often, and at once again when
//! it writes (`passes_skipped`); and the more lanes there are, the less
//! of its history each keeps ([`backfill_for`]).
//!
//! To follow sessions yourself without the worker, call [`discover`] and
//! [`open`], then [`Tail::read`] on a timer.

use crate::{
    claude_code::{sessions as claude_sessions, tailer::TrackedSession},
    codex::{self, CodexPlace, RolloutTail},
    ilmucode::{self as ilmu, IlmuTail},
    plan::AgentKind,
    transcript::SessionEvent,
};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A session written this recently gets a lane.
pub const LIVE_FOR: Duration = Duration::from_secs(60);
/// A lane quiet this long retires.
pub const RETIRE_AFTER: Duration = Duration::from_secs(5 * 60);
/// The most events a new lane's history keeps (plan changes always stay).
pub const BACKFILL_EVENTS: usize = 2_000;
/// The most events the histories of all the lanes keep together where
/// there are many, each its share, and the least a lane keeps.
pub const BACKFILL_TOTAL: usize = 16_000;
pub const BACKFILL_LEAST: usize = 200;
const DISCOVER_INTERVAL: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(400);
/// How long one pass opens the sessions it found, the first always: to
/// open one is to read its whole history. The rest wait for the next
/// pass, which then comes at once.
pub const OPEN_BUDGET: Duration = Duration::from_millis(120);
/// Up to so many sessions are each read at every pass, as the first few
/// always were.
const READ_CLOSELY: usize = 16;
/// The longest a quiet session among many waits: two to this many passes.
const QUIET_STEPS: u32 = 3;
/// The most ILMUcode sessions asked for at once.
const ILMU_MOST: usize = 64;

/// Which session a lane follows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LaneKey {
    /// A Claude Code transcript (`~/.claude/projects/<project>/<session>.jsonl`).
    Claude(PathBuf),
    /// A Codex rollout (`~/.codex/sessions/.../rollout-*.jsonl`).
    Codex(PathBuf),
    /// An ILMUcode session id (`sess_...`) in its SQLite database.
    Ilmu(Arc<str>),
}

impl LaneKey {
    pub fn agent(&self) -> AgentKind {
        match self {
            Self::Claude(_) => AgentKind::Claude,
            Self::Codex(_) => AgentKind::Codex,
            Self::Ilmu(_) => AgentKind::Ilmu,
        }
    }

    /// A path that names the session: its file, or for ILMUcode a key
    /// made by [`ilmu::session_path`] (not a real file).
    pub fn plan_path(&self) -> Option<PathBuf> {
        match self {
            Self::Claude(path) | Self::Codex(path) => Some(path.clone()),
            Self::Ilmu(id) => ilmu::ilmu_home().map(|home| ilmu::session_path(&home, id)),
        }
    }
}

/// A lane's labels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaneMeta {
    pub title: Option<Arc<str>>,
    pub project: Option<Arc<str>>,
    pub branch: Option<Arc<str>>,
    /// The folder the session works in, as its file says it.
    pub folder: Option<Arc<str>>,
    /// When its first record was written (ms since 1970).
    pub began_ms: Option<i64>,
}

/// When the first of `events` that says when was written: a session's
/// start, where they are its whole history.
pub fn began(events: &[SessionEvent]) -> Option<i64> {
    events
        .iter()
        .find_map(|event| event.stamp().and_then(|stamp| stamp.at_ms))
}

/// How many events of its history a lane keeps where `lanes` are live.
pub fn backfill_for(lanes: usize) -> usize {
    (BACKFILL_TOTAL / lanes.max(1)).clamp(BACKFILL_LEAST, BACKFILL_EVENTS)
}

/// How many passes a session is not read in after `quiet` readings in a
/// row found nothing, where `lanes` are followed: none among a few, and
/// among many one, three, then seven.
fn passes_skipped(quiet: u32, lanes: usize) -> u32 {
    if lanes <= READ_CLOSELY {
        0
    } else {
        (1 << quiet.min(QUIET_STEPS)) - 1
    }
}

/// Keep a long history's last `keep` events, plus every plan change and
/// title before them.
pub fn trim_backfill(events: Vec<SessionEvent>, keep: usize) -> Vec<SessionEvent> {
    let Some(keep_from) = events.len().checked_sub(keep) else {
        return events;
    };
    events
        .into_iter()
        .enumerate()
        .filter(|(index, event)| {
            *index >= keep_from
                || matches!(event, SessionEvent::Title(_))
                || matches!(event, SessionEvent::Plan(record) if record.is_structural())
        })
        .map(|(_, event)| event)
        .collect()
}

// ---------------------------------------------------------------------------
// The worker

pub enum LaneCommand {
    /// Read only while someone is looking. The worker starts inactive.
    Active(bool),
    /// A Claude Code transcript the caller follows some other way, which
    /// needs no lane of its own.
    Exclude(Option<PathBuf>),
    Shutdown,
}

#[derive(Clone)]
pub enum LaneReport {
    /// A new lane, with its labels and history.
    Born {
        key: LaneKey,
        meta: LaneMeta,
        events: Vec<SessionEvent>,
    },
    Events {
        key: LaneKey,
        events: Vec<SessionEvent>,
    },
    /// Quiet for [`RETIRE_AFTER`], or now excluded.
    Gone { key: LaneKey },
}

/// A background thread that follows every live session. Send it
/// [`LaneCommand::Active`]`(true)` to start, then drain [`Self::try_iter`]
/// (or [`Self::recv_timeout`]) for [`LaneReport`]s.
pub struct LanesWorker {
    commands: Sender<LaneCommand>,
    reports: Receiver<LaneReport>,
}

impl LanesWorker {
    pub fn spawn() -> std::io::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (report_tx, reports) = mpsc::channel();
        thread::Builder::new()
            .name("exepert-lanes".to_owned())
            .spawn(move || run(command_rx, report_tx))?;
        Ok(Self { commands, reports })
    }

    pub fn send(&self, command: LaneCommand) {
        let _ = self.commands.send(command);
    }

    pub fn try_iter(&self) -> impl Iterator<Item = LaneReport> + '_ {
        self.reports.try_iter()
    }

    /// The next report, waiting at most `timeout`. `None` on a timeout or
    /// once the worker has stopped.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<LaneReport> {
        self.reports.recv_timeout(timeout).ok()
    }
}

impl Drop for LanesWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(LaneCommand::Shutdown);
    }
}

/// An open session: read it again for what it wrote since.
pub enum Tail {
    Claude(Box<TrackedSession>),
    Codex(Box<RolloutTail>, CodexPlace),
    Ilmu(Box<IlmuTail>),
}

impl Tail {
    /// The events written since the last read (the whole history on the
    /// first read after [`open`] took it).
    pub fn read(&mut self) -> Vec<SessionEvent> {
        match self {
            Self::Claude(session) => session.read_new(),
            Self::Codex(tail, place) => tail
                .read_new()
                .iter()
                .flat_map(|record| codex::brain_events(record, place))
                .collect(),
            Self::Ilmu(tail) => tail.read_new(),
        }
    }
}

struct Tailed {
    key: LaneKey,
    tail: Tail,
    last_growth: Instant,
    /// How many readings in a row found nothing, and how many passes it
    /// is not read in now.
    quiet: u32,
    skip: u32,
}

/// Where the ILMUcode database is open between passes.
#[derive(Default)]
pub struct Discovery {
    ilmu_connection: Option<rusqlite::Connection>,
}

/// The sessions written within `within`, newest first.
pub fn discover(state: &mut Discovery, within: Duration) -> Vec<(LaneKey, SystemTime)> {
    let ilmu_connection = &mut state.ilmu_connection;
    let now = SystemTime::now();
    let fresh = |modified: SystemTime| {
        now.duration_since(modified)
            .map_or(true, |age| age <= within)
    };
    let mut live = Vec::new();
    if let Some(root) = claude_sessions::projects_root() {
        live.extend(
            claude_sessions::session_files(&root)
                .into_iter()
                .filter(|(_, modified)| fresh(*modified))
                .map(|(path, modified)| (LaneKey::Claude(path), modified)),
        );
    }
    if let Some(home) = codex::codex_home() {
        live.extend(
            codex::recent_rollouts(&home.join("sessions"), within)
                .into_iter()
                .map(|(path, modified)| (LaneKey::Codex(path), modified)),
        );
    }
    if let Some(home) = ilmu::ilmu_home() {
        if ilmu_connection.is_none() && ilmu::database(&home).is_file() {
            *ilmu_connection = ilmu::open(&home).ok();
        }
        if let Some(connection) = ilmu_connection.as_ref() {
            let since = now
                .checked_sub(within)
                .and_then(|since| since.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(0));
            match ilmu::sessions_since(connection, since, ILMU_MOST) {
                Ok(sessions) => live.extend(
                    sessions
                        .into_iter()
                        .filter(|session| !session.subagent && !session.archived)
                        .map(|session| {
                            let modified = session.modified();
                            (LaneKey::Ilmu(session.id), modified)
                        }),
                ),
                Err(_) => *ilmu_connection = None,
            }
        }
    }
    live.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    live
}

/// A session's labels without reading its whole history: for a Claude
/// Code transcript only its first and last records are read.
pub fn peek(key: &LaneKey, modified: SystemTime) -> Option<LaneMeta> {
    match key {
        LaneKey::Claude(path) => {
            let summary = claude_sessions::summarize(path, modified);
            Some(LaneMeta {
                title: summary.title.as_deref().map(Arc::from),
                project: Some(Arc::from(summary.project_label.as_str())),
                branch: claude_sessions::tail_branch(path).as_deref().map(Arc::from),
                folder: summary.cwd.as_deref().map(Arc::from),
                began_ms: None,
            })
        }
        LaneKey::Codex(_) | LaneKey::Ilmu(_) => open(key, modified).map(|(_, meta, _)| meta),
    }
}

/// Start following a session: its labels and its history so far.
pub fn open(key: &LaneKey, modified: SystemTime) -> Option<(Tail, LaneMeta, Vec<SessionEvent>)> {
    let project = |cwd: &str| {
        Path::new(cwd)
            .file_name()
            .map(|name| Arc::from(name.to_string_lossy().as_ref()))
    };
    match key {
        LaneKey::Claude(path) => {
            let summary = claude_sessions::summarize(path, modified);
            let mut session = TrackedSession::new(path.clone());
            let events = session.read_new();
            let branch = events
                .iter()
                .rev()
                .find_map(|event| event.stamp().and_then(|stamp| stamp.branch.clone()));
            let meta = LaneMeta {
                title: summary.title.as_deref().map(Arc::from),
                project: Some(Arc::from(summary.project_label.as_str())),
                branch: branch.as_deref().map(Arc::from),
                folder: summary.cwd.as_deref().map(Arc::from),
                began_ms: began(&events),
            };
            Some((Tail::Claude(Box::new(session)), meta, events))
        }
        LaneKey::Codex(path) => {
            let mut tail = RolloutTail::new(path.clone());
            let mut place = CodexPlace::default();
            let events = tail
                .read_new()
                .iter()
                .flat_map(|record| codex::brain_events(record, &mut place))
                .collect::<Vec<_>>();
            let title = place
                .id
                .as_deref()
                .zip(codex::codex_home())
                .and_then(|(id, home)| codex::thread_title(&home, id));
            let meta = LaneMeta {
                title,
                project: place.cwd.as_deref().and_then(project),
                branch: place.branch.as_deref().map(Arc::from),
                folder: place.cwd.as_deref().map(Arc::from),
                began_ms: began(&events),
            };
            Some((Tail::Codex(Box::new(tail), place), meta, events))
        }
        LaneKey::Ilmu(id) => {
            let home = ilmu::ilmu_home()?;
            let mut tail = IlmuTail::new(home, id);
            let info = tail.info()?;
            let events = tail.read_new();
            let meta = LaneMeta {
                title: info.title,
                project: info.project,
                branch: info.branch,
                ..LaneMeta::default()
            };
            Some((Tail::Ilmu(Box::new(tail)), meta, events))
        }
    }
}

fn run(commands: Receiver<LaneCommand>, reports: Sender<LaneReport>) {
    let mut active = false;
    let mut exclude: Option<PathBuf> = None;
    let mut tails: Vec<Tailed> = Vec::new();
    let mut last_discover: Option<Instant> = None;
    let mut discovery = Discovery::default();
    loop {
        loop {
            match commands.try_recv() {
                Ok(LaneCommand::Active(on)) => active = on,
                Ok(LaneCommand::Exclude(path)) => {
                    exclude = path;
                    last_discover = None;
                }
                Ok(LaneCommand::Shutdown) | Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => break,
            }
        }
        if active {
            if last_discover.is_none_or(|last| last.elapsed() >= DISCOVER_INTERVAL) {
                last_discover = Some(Instant::now());
                let excluded = |key: &LaneKey| matches!(key, LaneKey::Claude(path) if Some(path) == exclude.as_ref());
                let mut gone = Vec::new();
                tails.retain(|tailed| {
                    let keep =
                        tailed.last_growth.elapsed() < RETIRE_AFTER && !excluded(&tailed.key);
                    if !keep {
                        gone.push(tailed.key.clone());
                    }
                    keep
                });
                for key in gone {
                    if reports.send(LaneReport::Gone { key }).is_err() {
                        return;
                    }
                }
                let known = tails
                    .iter()
                    .map(|tailed| tailed.key.clone())
                    .collect::<HashSet<_>>();
                let began = Instant::now();
                let mut opened = false;
                for (key, modified) in discover(&mut discovery, LIVE_FOR) {
                    if excluded(&key) || known.contains(&key) {
                        continue;
                    }
                    if opened && began.elapsed() >= OPEN_BUDGET {
                        // The rest at the next pass, and not in two seconds.
                        last_discover = None;
                        break;
                    }
                    opened = true;
                    let Some((tail, meta, events)) = open(&key, modified) else {
                        continue;
                    };
                    let born = LaneReport::Born {
                        key: key.clone(),
                        meta,
                        events: trim_backfill(events, backfill_for(tails.len() + 1)),
                    };
                    if reports.send(born).is_err() {
                        return;
                    }
                    tails.push(Tailed {
                        key,
                        tail,
                        last_growth: Instant::now(),
                        quiet: 0,
                        skip: 0,
                    });
                }
            }
            let lanes = tails.len();
            for tailed in &mut tails {
                if tailed.skip > 0 {
                    tailed.skip -= 1;
                    continue;
                }
                let events = tailed.tail.read();
                if events.is_empty() {
                    tailed.quiet = tailed.quiet.saturating_add(1);
                    tailed.skip = passes_skipped(tailed.quiet, lanes);
                    continue;
                }
                tailed.quiet = 0;
                tailed.last_growth = Instant::now();
                let report = LaneReport::Events {
                    key: tailed.key.clone(),
                    events,
                };
                if reports.send(report).is_err() {
                    return;
                }
            }
        } else if !tails.is_empty() {
            // Inactive: let go of every session; they come back on reopening.
            for tailed in tails.drain(..) {
                if reports.send(LaneReport::Gone { key: tailed.key }).is_err() {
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
mod tests {
    use super::*;
    use crate::transcript::{ActivityDetail, ActivityKind, AgentActivity, Prompt, Stamp};

    fn activity(kind: ActivityKind, at_ms: i64) -> SessionEvent {
        SessionEvent::Activity(AgentActivity {
            kind,
            tool: Some("Read".to_owned()),
            usage: None,
            model: None,
            message_id: None,
            stamp: Stamp {
                at_ms: Some(at_ms),
                ..Stamp::default()
            },
            detail: ActivityDetail::default(),
        })
    }

    #[test]
    fn long_histories_keep_their_plan_and_their_end() {
        let mut events = (0..BACKFILL_EVENTS as i64 + 500)
            .map(|at| activity(ActivityKind::Reading, at))
            .collect::<Vec<_>>();
        events.insert(
            3,
            SessionEvent::Prompt(Prompt {
                text: "old".to_owned(),
                stamp: Stamp::default(),
            }),
        );
        events.insert(4, SessionEvent::Title("Named".to_owned()));
        let trimmed = trim_backfill(events.clone(), BACKFILL_EVENTS);
        assert_eq!(trimmed.len(), BACKFILL_EVENTS + 1);
        assert!(matches!(&trimmed[0], SessionEvent::Title(title) if title == "Named"));
        assert!(
            trim_backfill(vec![activity(ActivityKind::Reading, 1)], BACKFILL_EVENTS).len() == 1
        );
        // Among many lanes a history is shorter, and still has its name.
        let trimmed = trim_backfill(events, backfill_for(300));
        assert_eq!(trimmed.len(), BACKFILL_LEAST + 1);
        assert!(matches!(&trimmed[0], SessionEvent::Title(title) if title == "Named"));
    }

    #[test]
    fn the_more_lanes_there_are_the_less_history_each_keeps() {
        // A few keep what a lane always kept.
        assert_eq!(backfill_for(0), BACKFILL_EVENTS);
        assert_eq!(backfill_for(1), BACKFILL_EVENTS);
        assert_eq!(backfill_for(8), BACKFILL_EVENTS);
        // Many share one whole, and none keeps less than the least.
        assert_eq!(backfill_for(16), BACKFILL_TOTAL / 16);
        assert_eq!(backfill_for(40), BACKFILL_TOTAL / 40);
        assert_eq!(backfill_for(300), BACKFILL_LEAST);
        assert!(backfill_for(300) * 300 <= BACKFILL_LEAST * 300);
    }

    #[test]
    fn among_many_a_session_that_wrote_nothing_is_read_less_often() {
        // A few are each read at every pass, however quiet.
        for quiet in 0..6 {
            assert_eq!(passes_skipped(quiet, 1), 0);
            assert_eq!(passes_skipped(quiet, READ_CLOSELY), 0);
        }
        // Among many: at the next pass after it wrote, then after one,
        // three and seven passes, and never later than that.
        let many = READ_CLOSELY + 1;
        assert_eq!(passes_skipped(0, many), 0);
        assert_eq!(passes_skipped(1, many), 1);
        assert_eq!(passes_skipped(2, many), 3);
        assert_eq!(passes_skipped(3, many), 7);
        assert_eq!(passes_skipped(40, 300), 7);
        // The longest wait is under what makes a session live.
        assert!(POLL_INTERVAL * 8 < LIVE_FOR);
    }
}
