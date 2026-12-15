//! Usage totals over the sessions on this machine: tokens, active time,
//! prompts, edits and commands, grouped by day (UTC), project, model or
//! agent.
//!
//! [`collect`] reads every session written inside the window, on a few
//! threads, and counts only the events stamped inside it. [`tally`] does the
//! counting for one session's events, so tools with their own sessions can
//! use it too.

use crate::{
    json,
    lanes::{self, Discovery, LaneKey},
    transcript::{SessionEvent, TokenUsage},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// A pause longer than this between two events is not active time.
pub const IDLE_GAP_MS: i64 = 5 * 60 * 1000;

/// What the totals are grouped by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    /// The UTC day of each event.
    Day,
    /// The project (folder) a session works in.
    Project,
    /// The model of each reply. Prompts, edits and commands count for the
    /// model the session used last before them.
    Model,
    /// `claude-code`, `codex` or `ilmucode`.
    Agent,
}

impl GroupBy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "day" => Some(Self::Day),
            "project" => Some(Self::Project),
            "model" => Some(Self::Model),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Project => "project",
            Self::Model => "model",
            Self::Agent => "agent",
        }
    }
}

/// What one group used and did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    /// Sessions with at least one event in this group.
    pub sessions: u64,
    pub prompts: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Time between events, leaving out pauses over [`IDLE_GAP_MS`].
    pub active_ms: u64,
    pub edits: u64,
    pub lines_added: u64,
    pub lines_removed: u64,
    pub commands: u64,
}

impl Totals {
    pub fn add(&mut self, other: &Totals) {
        self.sessions += other.sessions;
        self.prompts += other.prompts;
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.active_ms += other.active_ms;
        self.edits += other.edits;
        self.lines_added += other.lines_added;
        self.lines_removed += other.lines_removed;
        self.commands += other.commands;
    }

    fn add_usage(&mut self, usage: &TokenUsage) {
        self.input_tokens += usage.input;
        self.output_tokens += usage.output;
        self.cache_read_tokens += usage.cache_read;
        self.cache_write_tokens += usage.cache_write;
    }
}

/// One session, as [`tally`] counts it.
#[derive(Debug, Clone, Copy)]
pub struct SessionInput<'a> {
    /// `claude-code`, `codex` or `ilmucode`.
    pub agent: &'a str,
    pub project: &'a str,
    /// The session's events, oldest first.
    pub events: &'a [SessionEvent],
}

/// Count one session's events stamped at or after `since_ms` into `into`,
/// keyed by `by`. Returns whether the session had any event in the window.
///
/// Claude Code writes a reply's token use again on every part of the reply,
/// so a reply with an id counts once, with its last report.
pub fn tally(
    into: &mut BTreeMap<String, Totals>,
    session: SessionInput<'_>,
    by: GroupBy,
    since_ms: i64,
) -> bool {
    let mut model: Option<&str> = None;
    let mut last_at: Option<i64> = None;
    let mut touched = BTreeSet::new();
    let mut replies: HashMap<&str, (String, TokenUsage)> = HashMap::new();
    for event in session.events {
        if let SessionEvent::Activity(activity) = event {
            if let Some(name) = activity.model.as_deref().filter(|name| !name.is_empty()) {
                model = Some(name);
            }
        }
        let Some(at) = event.at_ms() else {
            continue;
        };
        if at < since_ms {
            last_at = Some(at);
            continue;
        }
        let key = match by {
            GroupBy::Day => utc_day(at),
            GroupBy::Project => session.project.to_owned(),
            GroupBy::Model => model.unwrap_or("unknown").to_owned(),
            GroupBy::Agent => session.agent.to_owned(),
        };
        let totals = into.entry(key.clone()).or_default();
        if let Some(last) = last_at.filter(|last| *last >= since_ms) {
            let gap = at - last;
            if (0..=IDLE_GAP_MS).contains(&gap) {
                totals.active_ms += gap as u64;
            }
        }
        last_at = Some(at);
        match event {
            SessionEvent::Prompt(_) => totals.prompts += 1,
            SessionEvent::Edit(edit) => {
                totals.edits += 1;
                totals.lines_added += edit.added() as u64;
                totals.lines_removed += edit.removed() as u64;
            }
            SessionEvent::Command(_) => totals.commands += 1,
            SessionEvent::Activity(activity) => {
                if let Some(usage) = &activity.usage {
                    match activity.message_id.as_deref() {
                        Some(id) => {
                            replies.insert(id, (key.clone(), *usage));
                        }
                        None => totals.add_usage(usage),
                    }
                }
            }
            _ => {}
        }
        touched.insert(key);
    }
    for (key, usage) in replies.into_values() {
        into.entry(key).or_default().add_usage(&usage);
    }
    let active = !touched.is_empty();
    for key in touched {
        into.entry(key).or_default().sessions += 1;
    }
    active
}

/// What [`collect`] found.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// The totals of each group, sorted by key.
    pub groups: BTreeMap<String, Totals>,
    /// Sessions with at least one event in the window. A session can be in
    /// several groups (several days or models), so this is not the sum of
    /// the groups' `sessions`.
    pub sessions: u64,
}

impl Report {
    /// Every group added together, with `sessions` counting each session
    /// once.
    pub fn total(&self) -> Totals {
        let mut total = grand_total(&self.groups);
        total.sessions = self.sessions;
        total
    }
}

/// Totals over every session written in the last `within`, grouped by
/// `by`.
pub fn collect(within: Duration, by: GroupBy) -> Report {
    let now_ms = now_ms();
    let since_ms = now_ms - i64::try_from(within.as_millis()).unwrap_or(i64::MAX);
    let found = lanes::discover(&mut Discovery::default(), within);
    let workers = thread::available_parallelism()
        .map_or(4, |count| count.get())
        .clamp(1, 8);
    let chunk = found.len().div_ceil(workers).max(1);
    let mut report = Report::default();
    thread::scope(|scope| {
        let handles = found
            .chunks(chunk)
            .map(|sessions| {
                scope.spawn(move || {
                    let mut local = BTreeMap::new();
                    let mut active = 0;
                    for (key, modified) in sessions {
                        if read_one(&mut local, key, *modified, by, since_ms) {
                            active += 1;
                        }
                    }
                    (local, active)
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            if let Ok((local, active)) = handle.join() {
                merge(&mut report.groups, local);
                report.sessions += active;
            }
        }
    });
    report
}

fn read_one(
    into: &mut BTreeMap<String, Totals>,
    key: &LaneKey,
    modified: SystemTime,
    by: GroupBy,
    since_ms: i64,
) -> bool {
    let Some((mut tail, meta, mut events)) = lanes::open(key, modified) else {
        return false;
    };
    events.extend(tail.read());
    let project = meta.project.as_deref().unwrap_or("-");
    tally(
        into,
        SessionInput {
            agent: json::agent_name(key),
            project,
            events: &events,
        },
        by,
        since_ms,
    )
}

/// Add every group of `from` into `into`.
pub fn merge(into: &mut BTreeMap<String, Totals>, from: BTreeMap<String, Totals>) {
    for (key, totals) in from {
        into.entry(key).or_default().add(&totals);
    }
}

/// All groups added together. `sessions` is a sum over groups, so a session
/// in two groups counts twice: [`Report::total`] counts each once.
pub fn grand_total(groups: &BTreeMap<String, Totals>) -> Totals {
    let mut total = Totals::default();
    for totals in groups.values() {
        total.add(totals);
    }
    total
}

/// `YYYY-MM-DD` of a time in ms since 1970, in UTC.
pub fn utc_day(at_ms: i64) -> String {
    let days = at_ms.div_euclid(86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{
        ActivityDetail, ActivityKind, AgentActivity, EditKind, FileEdit, Hunk, LineKind, Prompt,
        Stamp,
    };
    use crate::transcript::{DiffLine, ShellCommand};
    use std::sync::Arc;

    fn stamp(at_ms: i64) -> Stamp {
        Stamp {
            at_ms: Some(at_ms),
            ..Stamp::default()
        }
    }

    fn reply(at_ms: i64, id: Option<&str>, model: &str, output: u64) -> SessionEvent {
        SessionEvent::Activity(AgentActivity {
            kind: ActivityKind::Responding,
            tool: None,
            usage: Some(TokenUsage {
                input: 10,
                output,
                cache_read: 100,
                ..TokenUsage::default()
            }),
            model: Some(model.to_owned()),
            message_id: id.map(str::to_owned),
            stamp: stamp(at_ms),
            detail: ActivityDetail::default(),
        })
    }

    fn edit(at_ms: i64) -> SessionEvent {
        let line = |kind, text: &str| DiffLine {
            kind,
            text: text.to_owned(),
        };
        SessionEvent::Edit(Arc::new(FileEdit {
            path: "/work/app/src/main.rs".to_owned(),
            kind: EditKind::Edit,
            hunks: vec![Hunk {
                old_start: 1,
                new_start: 1,
                lines: vec![
                    line(LineKind::Context, "fn main() {"),
                    line(LineKind::Removed, "    old();"),
                    line(LineKind::Added, "    new();"),
                    line(LineKind::Added, "    more();"),
                ],
            }],
            stamp: stamp(at_ms),
            redacted: false,
            source: None,
        }))
    }

    fn command(at_ms: i64) -> SessionEvent {
        SessionEvent::Command(Arc::new(ShellCommand {
            tool_use_id: Arc::from("t1"),
            tool: Arc::from("Bash"),
            command: Arc::from("cargo test"),
            description: None,
            background: false,
            fingerprint: 1,
            stamp: stamp(at_ms),
        }))
    }

    fn prompt(at_ms: i64) -> SessionEvent {
        SessionEvent::Prompt(Prompt {
            text: "Add a test".to_owned(),
            stamp: stamp(at_ms),
        })
    }

    const DAY: i64 = 86_400_000;
    const T0: i64 = 1_795_150_800_000; // 2026-11-20T05:00:00Z

    #[test]
    fn days_are_utc_calendar_dates() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(T0), "2026-11-20");
        assert_eq!(utc_day(T0 + DAY * 41), "2026-12-31");
        assert_eq!(utc_day(T0 + DAY * 42), "2027-01-01");
        assert_eq!(utc_day(951_782_400_000), "2000-02-29");
        assert_eq!(utc_day(-1), "1969-12-31");
    }

    #[test]
    fn a_reply_counts_once_with_its_last_report_and_pauses_are_not_active() {
        let events = vec![
            prompt(T0),
            reply(T0 + 1_000, Some("msg_1"), "model-a", 5),
            reply(T0 + 2_000, Some("msg_1"), "model-a", 40),
            edit(T0 + 3_000),
            command(T0 + 4_000),
            // A long pause: not active time.
            reply(T0 + 4_000 + IDLE_GAP_MS + 1, None, "model-a", 7),
        ];
        let mut groups = BTreeMap::new();
        tally(
            &mut groups,
            SessionInput {
                agent: "claude-code",
                project: "app",
                events: &events,
            },
            GroupBy::Project,
            0,
        );
        let app = groups["app"];
        assert_eq!(app.sessions, 1);
        assert_eq!(app.prompts, 1);
        assert_eq!(app.output_tokens, 40 + 7);
        assert_eq!(app.input_tokens, 20);
        assert_eq!(app.cache_read_tokens, 200);
        assert_eq!(app.edits, 1);
        assert_eq!((app.lines_added, app.lines_removed), (2, 1));
        assert_eq!(app.commands, 1);
        assert_eq!(app.active_ms, 4_000);
    }

    #[test]
    fn the_window_and_the_grouping_decide_where_events_count() {
        let events = vec![
            prompt(T0 - DAY),
            reply(T0 - DAY + 1_000, Some("old"), "model-a", 99),
            prompt(T0),
            reply(T0 + 1_000, Some("m1"), "model-a", 3),
            edit(T0 + 2_000),
            reply(T0 + DAY, Some("m2"), "model-b", 4),
            command(T0 + DAY + 1_000),
        ];
        let input = SessionInput {
            agent: "codex",
            project: "app",
            events: &events,
        };
        let mut by_day = BTreeMap::new();
        tally(&mut by_day, input, GroupBy::Day, T0);
        assert_eq!(
            by_day.keys().cloned().collect::<Vec<_>>(),
            ["2026-11-20", "2026-11-21"]
        );
        assert_eq!(
            by_day["2026-11-20"].output_tokens, 3,
            "the day before is outside"
        );
        assert_eq!(by_day["2026-11-21"].commands, 1);

        let mut by_model = BTreeMap::new();
        tally(&mut by_model, input, GroupBy::Model, T0);
        // The prompt comes after model-a's last reply, so it counts for model-a.
        assert_eq!(by_model["model-a"].prompts, 1);
        assert_eq!(by_model["model-a"].edits, 1);
        assert_eq!(by_model["model-b"].commands, 1);
        assert_eq!(grand_total(&by_model).output_tokens, 7);

        let mut by_agent = BTreeMap::new();
        assert!(tally(&mut by_agent, input, GroupBy::Agent, T0));
        assert_eq!(by_agent["codex"].sessions, 1);
        // Nothing in the window: the session is not counted.
        assert!(!tally(
            &mut BTreeMap::new(),
            input,
            GroupBy::Agent,
            T0 + 2 * DAY
        ));
        let report = Report {
            groups: by_day,
            sessions: 1,
        };
        assert_eq!(report.total().sessions, 1, "two days, one session");
    }
}
