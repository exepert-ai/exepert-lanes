//! What every lane is doing right now, kept up to date from
//! [`LaneReport`]s: the model behind `exepert-lanes top`, with no terminal
//! code, so other front ends (and tests) can use it.

use crate::{
    claude_code::plan as plan_feed,
    lanes::{LaneKey, LaneMeta, LaneReport},
    plan::{AgentKind, PlanTracker, SessionInfo, Status},
    plan_records::PlanRecordKind,
    transcript::{ActivityKind, SessionEvent, SignalKind, TaskEvent, TaskOutcome},
};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

/// The most feed lines a lane keeps.
pub const FEED_LEN: usize = 200;

/// What a feed line is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedKind {
    Prompt,
    Edit,
    Command,
    Plan,
    Task,
    Signal,
    Error,
}

/// One line of a lane's feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedItem {
    pub at_ms: Option<i64>,
    pub kind: FeedKind,
    pub text: String,
}

/// One followed session.
pub struct LaneView {
    pub key: LaneKey,
    pub meta: LaneMeta,
    /// The newest activity and when it happened.
    pub activity: Option<ActivityKind>,
    pub activity_ms: Option<i64>,
    /// The tool of the newest activity, when it was a tool call.
    pub tool: Option<String>,
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub edits: u64,
    pub lines_added: u64,
    pub lines_removed: u64,
    pub commands: u64,
    pub last_event_ms: Option<i64>,
    pub feed: VecDeque<FeedItem>,
    tracker: PlanTracker,
    /// Token use per reply id, as last reported.
    replies: HashMap<String, (u64, u64)>,
}

impl LaneView {
    fn new(key: LaneKey, meta: LaneMeta) -> Self {
        let mut tracker = PlanTracker::new(key.agent());
        let id = match &key {
            LaneKey::Claude(path) | LaneKey::Codex(path) => {
                Arc::from(path.to_string_lossy().as_ref())
            }
            LaneKey::Ilmu(id) => id.clone(),
        };
        tracker.reset(SessionInfo {
            id: Some(id),
            title: meta.title.clone(),
            project: meta.project.clone(),
            branch: meta.branch.clone(),
            cwd: meta.folder.clone(),
            first_prompt: None,
            started_ms: meta.began_ms,
        });
        Self {
            key,
            meta,
            activity: None,
            activity_ms: None,
            tool: None,
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            edits: 0,
            lines_added: 0,
            lines_removed: 0,
            commands: 0,
            last_event_ms: None,
            feed: VecDeque::new(),
            tracker,
            replies: HashMap::new(),
        }
    }

    pub fn agent(&self) -> AgentKind {
        self.key.agent()
    }

    /// The title, or the session's first prompt, or the project.
    pub fn label(&self) -> String {
        self.meta
            .title
            .as_deref()
            .or(self.tracker.session.title.as_deref())
            .or(self.tracker.session.first_prompt.as_deref())
            .or(self.meta.project.as_deref())
            .unwrap_or("(untitled)")
            .to_owned()
    }

    /// The branch the session works on now.
    pub fn branch(&self) -> Option<&str> {
        self.tracker
            .session
            .branch
            .as_deref()
            .or(self.meta.branch.as_deref())
    }

    /// Working, waiting on you, paused, done or idle, at `now_ms`.
    pub fn status(&self, now_ms: i64) -> Status {
        self.tracker.status(now_ms)
    }

    /// The step in progress: its number (from 1), the number of steps, and
    /// its text. `None` without a plan or between steps.
    pub fn step(&self) -> Option<(usize, usize, Arc<str>)> {
        let run = self.tracker.current_run()?;
        let index = run.current()?;
        Some((index + 1, run.steps.len(), run.steps[index].text.clone()))
    }

    /// Steps done and steps in all, for the current plan.
    pub fn progress(&self) -> Option<(usize, usize)> {
        let run = self.tracker.current_run()?;
        (!run.steps.is_empty()).then(|| (run.completed(), run.steps.len()))
    }

    fn absorb(&mut self, event: &SessionEvent) {
        plan_feed::observe(&mut self.tracker, event);
        if let Some(at) = event.at_ms() {
            self.last_event_ms = Some(self.last_event_ms.map_or(at, |last| last.max(at)));
        }
        let at_ms = event.at_ms();
        let line = match event {
            SessionEvent::Title(title) => {
                self.meta.title = Some(Arc::from(title.as_str()));
                None
            }
            SessionEvent::Prompt(prompt) => Some((FeedKind::Prompt, first_line(&prompt.text, 140))),
            SessionEvent::Edit(edit) => {
                self.edits += 1;
                self.lines_added += edit.added() as u64;
                self.lines_removed += edit.removed() as u64;
                Some((
                    FeedKind::Edit,
                    format!(
                        "{}  +{} -{}",
                        short_path(&edit.path),
                        edit.added(),
                        edit.removed()
                    ),
                ))
            }
            SessionEvent::Command(command) => {
                self.commands += 1;
                Some((FeedKind::Command, first_line(&command.command, 140)))
            }
            SessionEvent::Activity(activity) => {
                if !activity.stamp.subagent {
                    self.activity = Some(activity.kind);
                    self.activity_ms = activity.stamp.at_ms.or(self.activity_ms);
                    self.tool = activity.tool.clone();
                }
                if let Some(model) = activity.model.as_deref().filter(|model| !model.is_empty()) {
                    self.model = Some(model.to_owned());
                }
                if let Some(usage) = &activity.usage {
                    let now = (
                        usage.input + usage.cache_read + usage.cache_write,
                        usage.output,
                    );
                    let before = match activity.message_id.as_deref() {
                        Some(id) => self.replies.insert(id.to_owned(), now).unwrap_or((0, 0)),
                        None => (0, 0),
                    };
                    self.input_tokens = (self.input_tokens + now.0).saturating_sub(before.0);
                    self.output_tokens = (self.output_tokens + now.1).saturating_sub(before.1);
                }
                (activity.kind == ActivityKind::Error).then(|| {
                    (
                        FeedKind::Error,
                        format!(
                            "{} failed",
                            activity.tool.as_deref().unwrap_or("a tool call")
                        ),
                    )
                })
            }
            SessionEvent::Plan(record) => match &record.kind {
                PlanRecordKind::Replace { items, .. } | PlanRecordKind::Snapshot { items } => {
                    Some((FeedKind::Plan, self.plan_line(items.len())))
                }
                PlanRecordKind::Advance { .. } | PlanRecordKind::Mark { .. } => {
                    Some((FeedKind::Plan, self.plan_line(0)))
                }
                PlanRecordKind::ExitPlan { .. } => {
                    Some((FeedKind::Plan, "plan sent for approval".to_owned()))
                }
                PlanRecordKind::Chapter { title } => {
                    Some((FeedKind::Plan, format!("chapter: {title}")))
                }
                PlanRecordKind::PullRequest { number, .. } => {
                    Some((FeedKind::Plan, format!("opened pull request #{number}")))
                }
                PlanRecordKind::Document { .. }
                | PlanRecordKind::WrapUp { .. }
                | PlanRecordKind::ToolDetail { .. }
                | PlanRecordKind::StepReport { .. } => None,
            },
            SessionEvent::Task(TaskEvent::Started(start)) => Some((
                FeedKind::Task,
                format!(
                    "background task started: {}",
                    start.description.as_deref().unwrap_or(&*start.task_id)
                ),
            )),
            SessionEvent::Task(TaskEvent::Finished(finish)) => Some((
                FeedKind::Task,
                format!(
                    "background task {}: {}",
                    match finish.outcome {
                        TaskOutcome::Completed => "done",
                        TaskOutcome::Failed => "failed",
                        TaskOutcome::Killed => "killed",
                        TaskOutcome::Stopped => "stopped",
                        TaskOutcome::Other => "ended",
                    },
                    first_line(&finish.summary, 120)
                ),
            )),
            SessionEvent::Signal { kind, .. } => match kind {
                SignalKind::ToolDone { .. } => None,
                SignalKind::Interrupted => Some((FeedKind::Signal, "interrupted".to_owned())),
                SignalKind::ApiRetry { attempt, max, .. } => {
                    Some((FeedKind::Signal, format!("API retry {attempt}/{max}")))
                }
                SignalKind::CompactBoundary { .. } => {
                    Some((FeedKind::Signal, "context compacted".to_owned()))
                }
            },
        };
        if let Some((kind, text)) = line {
            if self.feed.len() == FEED_LEN {
                self.feed.pop_front();
            }
            self.feed.push_back(FeedItem { at_ms, kind, text });
        }
    }

    fn plan_line(&self, new_steps: usize) -> String {
        match self.step() {
            Some((number, total, text)) => format!("step {number}/{total}: {text}"),
            None if new_steps > 0 => format!("plan: {new_steps} steps"),
            None => match self.progress() {
                Some((done, total)) if done == total => format!("plan done ({total} steps)"),
                Some((done, total)) => format!("plan: {done}/{total} done"),
                None => "plan updated".to_owned(),
            },
        }
    }
}

/// Every followed lane, in the order they were found.
#[derive(Default)]
pub struct Dashboard {
    lanes: Vec<LaneView>,
}

impl Dashboard {
    /// Take in one report from [`crate::lanes::LanesWorker`].
    pub fn apply(&mut self, report: LaneReport) {
        match report {
            LaneReport::Born { key, meta, events } => {
                self.lanes.retain(|lane| lane.key != key);
                let mut lane = LaneView::new(key, meta);
                for event in &events {
                    lane.absorb(event);
                }
                self.lanes.push(lane);
            }
            LaneReport::Events { key, events } => {
                if let Some(lane) = self.lanes.iter_mut().find(|lane| lane.key == key) {
                    for event in &events {
                        lane.absorb(event);
                    }
                }
            }
            LaneReport::Gone { key } => self.lanes.retain(|lane| lane.key != key),
        }
    }

    pub fn lanes(&self) -> &[LaneView] {
        &self.lanes
    }

    pub fn is_empty(&self) -> bool {
        self.lanes.is_empty()
    }

    /// Input and output tokens over every lane.
    pub fn tokens(&self) -> (u64, u64) {
        self.lanes.iter().fold((0, 0), |(input, output), lane| {
            (input + lane.input_tokens, output + lane.output_tokens)
        })
    }
}

/// The first line of `text`, spaces folded, at most `limit` characters.
pub fn first_line(text: &str, limit: usize) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let folded = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= limit {
        folded
    } else {
        let mut clipped = folded
            .chars()
            .take(limit.saturating_sub(1))
            .collect::<String>();
        clipped.push('…');
        clipped
    }
}

/// The last three parts of a path.
pub fn short_path(path: &str) -> String {
    let parts = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let keep = parts.len().saturating_sub(3);
    parts[keep..].join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::parse_events;
    use std::path::PathBuf;

    const PLAN_FIXTURE: &str = include_str!("../tests/fixtures/claude-plan-tracker.jsonl");
    const TASK_FIXTURE: &str = include_str!("../tests/fixtures/claude-background-tasks.jsonl");

    fn events(fixture: &str) -> Vec<SessionEvent> {
        let mut out = Vec::new();
        for line in fixture.lines() {
            parse_events(line, false, &mut out);
        }
        out
    }

    #[test]
    fn a_lane_follows_its_plan_and_counts_its_work() {
        let key = LaneKey::Claude(PathBuf::from("/home/me/.claude/projects/p/s.jsonl"));
        let all = events(PLAN_FIXTURE);
        let (first, rest) = all.split_at(all.len() / 2);
        let mut dashboard = Dashboard::default();
        dashboard.apply(LaneReport::Born {
            key: key.clone(),
            meta: LaneMeta::default(),
            events: first.to_vec(),
        });
        dashboard.apply(LaneReport::Events {
            key: key.clone(),
            events: rest.to_vec(),
        });
        let lane = &dashboard.lanes()[0];
        assert!(lane.progress().is_some(), "the fixture's plan is tracked");
        assert!(lane.feed.iter().any(|item| item.kind == FeedKind::Plan));
        assert!(lane.feed.iter().any(|item| item.kind == FeedKind::Prompt));
        assert!(lane.output_tokens > 0 || lane.input_tokens > 0);
        assert_eq!(lane.branch(), Some("feat/desktop-plan-tracker"));
        dashboard.apply(LaneReport::Gone { key });
        assert!(dashboard.is_empty());
    }

    #[test]
    fn commands_and_tasks_reach_the_feed_scrubbed() {
        let key = LaneKey::Codex(PathBuf::from("/x/rollout.jsonl"));
        let mut dashboard = Dashboard::default();
        dashboard.apply(LaneReport::Born {
            key,
            meta: LaneMeta::default(),
            events: events(TASK_FIXTURE),
        });
        let lane = &dashboard.lanes()[0];
        assert!(lane.commands > 0);
        assert!(lane.feed.iter().any(|item| item.kind == FeedKind::Task));
        for item in &lane.feed {
            assert!(
                !item
                    .text
                    .contains("fake0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8"),
                "{item:?}"
            );
        }
    }

    #[test]
    fn a_reply_reported_twice_counts_once() {
        use crate::transcript::{ActivityDetail, AgentActivity, Stamp, TokenUsage};
        let reply = |output| {
            SessionEvent::Activity(AgentActivity {
                kind: ActivityKind::Responding,
                tool: None,
                usage: Some(TokenUsage {
                    input: 10,
                    output,
                    ..TokenUsage::default()
                }),
                model: Some("m".to_owned()),
                message_id: Some("msg_1".to_owned()),
                stamp: Stamp::default(),
                detail: ActivityDetail::default(),
            })
        };
        let mut dashboard = Dashboard::default();
        dashboard.apply(LaneReport::Born {
            key: LaneKey::Ilmu(Arc::from("sess_1")),
            meta: LaneMeta::default(),
            events: vec![reply(5), reply(30)],
        });
        assert_eq!(dashboard.tokens(), (10, 30));
    }

    #[test]
    fn lines_are_folded_and_paths_shortened() {
        assert_eq!(first_line("\n  fix   the\tbug \nmore", 40), "fix the bug");
        assert_eq!(first_line("abcdefgh", 5), "abcd…");
        assert_eq!(
            short_path(r"C:\work\app\src\ui\theme.rs"),
            "src/ui/theme.rs"
        );
        assert_eq!(short_path("main.rs"), "main.rs");
    }
}
