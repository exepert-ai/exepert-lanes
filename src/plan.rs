//! One agent session's plan, progress and tool calls, from whichever agent
//! wrote them.
//!
//! Plan changes are kept as deltas and replayed in file order whenever they
//! change, so a delta that arrives out of time order (a backfill is sorted by
//! timestamp) still lands in the right place. The rules follow Claude Code's
//! update_plan: `items` replaces the list, `advance` finishes the running
//! step and starts the next, `done`/`start` mark 1-based steps, and the last
//! step finishes at the wrap-up that ends the plan. A full snapshot (the
//! CLI's TodoWrite, Codex's update_plan) is diffed against the list before
//! it.
//!
//! Time is counted only while the agent works: gaps between its events are
//! capped, and nothing counts while it waits on the user (a turn ended, or a
//! question or plan approval is open).

use crate::plan_records::{ItemStatus, PlanItem};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// The longest gap between two events that counts as work while the model
/// thinks or writes.
pub const THINKING_GAP_MS: i64 = 5 * 60_000;
/// The longest gap that counts while a tool (a build, a test run) runs.
pub const TOOL_GAP_MS: i64 = 30 * 60_000;
/// Background work (subagents) this recent reads as working.
const BACKGROUND_RECENT_MS: i64 = 90_000;
/// A background task that never reported back stops counting after this.
const BACKGROUND_TASK_MS: i64 = 2 * 60 * 60_000;
/// The most tool calls a session keeps; the oldest go first.
pub const MAX_TOOLS: usize = 5_000;
/// The most checkpoints kept.
const MAX_CHECKPOINTS: usize = 200;
/// Tool calls that wait on the user.
const BLOCKING_TOOLS: [&str; 3] = ["AskUserQuestion", "ExitPlanMode", "request_user_input"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AgentKind {
    #[default]
    Claude,
    Codex,
    /// ILMUcode, YTL AI Labs' coding agent.
    Ilmu,
}

impl AgentKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE",
            Self::Codex => "CODEX",
            Self::Ilmu => "ILMU",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub detail: Option<Arc<str>>,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    pub failed: bool,
    pub subagent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanOp {
    /// A new list.
    Replace {
        items: Vec<PlanItem>,
        scope: Option<Arc<str>>,
    },
    Advance,
    Mark {
        done: Vec<u32>,
        start: Option<u32>,
    },
    /// A whole list with statuses; continues the plan when the steps match.
    Snapshot {
        items: Vec<PlanItem>,
    },
    /// The turn's wrap-up: finishes the last running step of a plan with
    /// nothing pending.
    WrapUp,
    /// What the agent's tool said: step `step` of `total` is running.
    Report {
        step: Option<u32>,
        total: u32,
    },
}

#[derive(Debug, Clone)]
struct Delta {
    seq: u64,
    /// Arrival order, for deltas that share a `seq` (several in one record).
    order: u64,
    at_ms: Option<i64>,
    op: PlanOp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub text: Arc<str>,
    pub status: ItemStatus,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRun {
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    pub scope: Option<Arc<str>>,
    pub steps: Vec<Step>,
}

impl PlanRun {
    fn from_items(items: &[PlanItem], scope: Option<Arc<str>>, at: Option<i64>) -> Self {
        Self {
            started_ms: at,
            ended_ms: None,
            scope,
            steps: items
                .iter()
                .map(|item| Step {
                    text: item.text.clone(),
                    status: item.status,
                    started_ms: (item.status == ItemStatus::InProgress)
                        .then_some(at)
                        .flatten(),
                    ended_ms: None,
                })
                .collect(),
        }
    }

    pub fn current(&self) -> Option<usize> {
        self.steps
            .iter()
            .position(|step| step.status == ItemStatus::InProgress)
    }

    pub fn completed(&self) -> usize {
        self.steps
            .iter()
            .filter(|step| step.status == ItemStatus::Completed)
            .count()
    }

    pub fn finished(&self) -> bool {
        !self.steps.is_empty()
            && self
                .steps
                .iter()
                .all(|step| step.status == ItemStatus::Completed)
    }

    fn complete(step: &mut Step, at: Option<i64>) {
        if step.status != ItemStatus::Completed {
            step.status = ItemStatus::Completed;
            step.ended_ms = at.or(step.ended_ms);
        }
    }

    fn begin(step: &mut Step, at: Option<i64>) {
        if step.status != ItemStatus::InProgress {
            step.status = ItemStatus::InProgress;
            step.started_ms = at.or(step.started_ms);
            step.ended_ms = None;
        }
    }

    fn advance(&mut self, at: Option<i64>) {
        let from = match self.current() {
            Some(index) => {
                Self::complete(&mut self.steps[index], at);
                index + 1
            }
            None => 0,
        };
        let next = self.steps[from..]
            .iter()
            .position(|step| step.status == ItemStatus::Pending)
            .map(|offset| from + offset)
            .or_else(|| {
                self.steps
                    .iter()
                    .position(|step| step.status == ItemStatus::Pending)
            });
        if let Some(next) = next {
            Self::begin(&mut self.steps[next], at);
        }
    }

    fn mark(&mut self, done: &[u32], start: Option<u32>, at: Option<i64>) {
        for number in done {
            if let Some(step) = self.steps.get_mut(*number as usize - 1) {
                Self::complete(step, at);
            }
        }
        if let Some(number) = start {
            if let Some(step) = self.steps.get_mut(number as usize - 1) {
                Self::begin(step, at);
            }
        }
    }

    /// Make step `index` the running one: those before it done, those after
    /// it waiting.
    fn force_current(&mut self, index: usize, at: Option<i64>) {
        for (position, step) in self.steps.iter_mut().enumerate() {
            match position.cmp(&index) {
                std::cmp::Ordering::Less => Self::complete(step, at),
                std::cmp::Ordering::Equal => Self::begin(step, at),
                std::cmp::Ordering::Greater => {
                    if step.status == ItemStatus::InProgress {
                        step.status = ItemStatus::Pending;
                        step.started_ms = None;
                    }
                }
            }
        }
    }

    fn same_steps(&self, items: &[PlanItem]) -> bool {
        if self.steps.is_empty() || items.is_empty() {
            return false;
        }
        let known = items
            .iter()
            .filter(|item| self.steps.iter().any(|step| step.text == item.text))
            .count();
        known * 2 >= self.steps.len().max(items.len())
    }

    /// Take a whole list's statuses, timing the steps that changed.
    fn apply_snapshot(&mut self, items: &[PlanItem], at: Option<i64>) {
        let previous = std::mem::take(&mut self.steps);
        self.steps = items
            .iter()
            .map(|item| {
                let mut step = previous
                    .iter()
                    .find(|step| step.text == item.text)
                    .cloned()
                    .unwrap_or(Step {
                        text: item.text.clone(),
                        status: ItemStatus::Pending,
                        started_ms: None,
                        ended_ms: None,
                    });
                match item.status {
                    ItemStatus::Completed => Self::complete(&mut step, at),
                    ItemStatus::InProgress => Self::begin(&mut step, at),
                    ItemStatus::Pending => {
                        step.status = ItemStatus::Pending;
                        step.started_ms = None;
                        step.ended_ms = None;
                    }
                }
                step
            })
            .collect();
    }

    /// A newer list replaces this one.
    fn close(&mut self, at: Option<i64>) {
        if self.ended_ms.is_none() {
            self.ended_ms = at;
        }
        let nothing_pending = self
            .steps
            .iter()
            .all(|step| step.status != ItemStatus::Pending);
        for step in &mut self.steps {
            if step.status == ItemStatus::InProgress {
                if nothing_pending {
                    Self::complete(step, at);
                } else if step.ended_ms.is_none() {
                    step.ended_ms = at;
                }
            }
        }
    }
}

/// Replay plan changes into the session's plans, oldest first.
fn replay(deltas: &[Delta]) -> Vec<PlanRun> {
    let mut ordered = deltas.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|delta| (delta.seq, delta.order));
    let mut runs: Vec<PlanRun> = Vec::new();
    for delta in ordered {
        let at = delta.at_ms;
        match &delta.op {
            PlanOp::Replace { items, scope } => {
                let mut run = PlanRun::from_items(items, scope.clone(), at);
                if let Some(last) = runs.last_mut() {
                    // A list that carries steps over keeps their times.
                    for step in &mut run.steps {
                        if let Some(old) = last.steps.iter().find(|old| old.text == step.text) {
                            match step.status {
                                ItemStatus::Completed => {
                                    step.started_ms = old.started_ms;
                                    step.ended_ms = old.ended_ms.or(at);
                                }
                                ItemStatus::InProgress => {
                                    step.started_ms = old.started_ms.or(at);
                                }
                                ItemStatus::Pending => {}
                            }
                        }
                    }
                    last.close(at);
                }
                runs.push(run);
            }
            PlanOp::Snapshot { items } => match runs.last_mut() {
                Some(run) if run.ended_ms.is_none() && run.same_steps(items) => {
                    run.apply_snapshot(items, at);
                }
                _ => {
                    if let Some(last) = runs.last_mut() {
                        last.close(at);
                    }
                    runs.push(PlanRun::from_items(items, None, at));
                }
            },
            PlanOp::Advance => {
                if let Some(run) = runs.last_mut() {
                    run.advance(at);
                }
            }
            PlanOp::Mark { done, start } => {
                if let Some(run) = runs.last_mut() {
                    run.mark(done, *start, at);
                }
            }
            PlanOp::WrapUp => {
                if let Some(run) = runs.last_mut() {
                    let nothing_pending = run
                        .steps
                        .iter()
                        .all(|step| step.status != ItemStatus::Pending);
                    if nothing_pending && !run.steps.is_empty() {
                        for step in &mut run.steps {
                            PlanRun::complete(step, at);
                        }
                        run.ended_ms = run.ended_ms.or(at);
                    }
                }
            }
            PlanOp::Report { step, total } => {
                if let Some(run) = runs.last_mut() {
                    if run.steps.len() == *total as usize {
                        if let Some(step) = step.filter(|step| *step >= 1) {
                            if run.current() != Some(step as usize - 1) {
                                run.force_current(step as usize - 1, at);
                            }
                        }
                    }
                }
            }
        }
    }
    runs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointKind {
    Chapter,
    PlanProposed,
    PlanApproved,
    PlanSentBack,
    WrapUp,
    PullRequest,
    Compacted,
    Interrupted,
    TurnDone,
}

impl CheckpointKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Chapter => "Chapter",
            Self::PlanProposed => "Plan proposed",
            Self::PlanApproved => "Plan approved",
            Self::PlanSentBack => "Plan sent back",
            Self::WrapUp => "Wrap-up",
            Self::PullRequest => "Pull request",
            Self::Compacted => "Context compacted",
            Self::Interrupted => "Interrupted",
            Self::TurnDone => "Turn done",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub kind: CheckpointKind,
    pub text: Option<Arc<str>>,
    pub at_ms: Option<i64>,
}

/// The plan document a session has: a file on disk, or Codex's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanDocument {
    Path(Arc<str>),
    Text { title: Arc<str>, text: Arc<str> },
}

/// What the agent is doing, as far as its records tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Nothing seen yet.
    Unknown,
    Working,
    /// Its turn ended: the user is up, or it waits on background work.
    TurnEnded,
    /// A question or plan approval is open.
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// No session yet.
    Empty,
    Working,
    WaitingOnYou,
    Paused,
    Done,
    Idle,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "NO SESSION",
            Self::Working => "WORKING",
            Self::WaitingOnYou => "WAITING ON YOU",
            Self::Paused => "PAUSED",
            Self::Done => "DONE",
            Self::Idle => "IDLE",
        }
    }
}

#[derive(Debug, Default)]
pub struct SessionInfo {
    pub id: Option<Arc<str>>,
    pub title: Option<Arc<str>>,
    pub project: Option<Arc<str>>,
    pub branch: Option<Arc<str>>,
    pub cwd: Option<Arc<str>>,
    pub first_prompt: Option<Arc<str>>,
    pub started_ms: Option<i64>,
}

pub struct PlanTracker {
    pub agent: AgentKind,
    pub session: SessionInfo,
    pub document: Option<PlanDocument>,
    deltas: Vec<Delta>,
    next_order: u64,
    runs: Vec<PlanRun>,
    /// update_plan call ids, whose step reports are trusted.
    plan_calls: HashSet<Arc<str>>,
    tools: Vec<ToolCall>,
    tool_index: HashMap<Arc<str>, usize>,
    /// Open questions and plan approvals.
    blocking: HashSet<Arc<str>>,
    /// Plan approvals sent, by call id.
    exit_plans: HashSet<Arc<str>>,
    checkpoints: Vec<Checkpoint>,
    pull_requests: HashSet<u32>,
    /// Merged spans of active time and the running total at each span's end.
    active: Vec<(i64, i64)>,
    active_totals: Vec<i64>,
    phase: Phase,
    /// The wrap-up that ended the last turn asked the user something.
    asked: bool,
    last_main_ms: Option<i64>,
    last_evidence_ms: Option<i64>,
    last_background_ms: Option<i64>,
    /// Background shell tasks and agents still running, by id, with when
    /// they started.
    background_tasks: HashMap<Arc<str>, i64>,
    /// Bumped on every change.
    pub revision: u64,
}

impl PlanTracker {
    pub fn new(agent: AgentKind) -> Self {
        Self {
            agent,
            session: SessionInfo::default(),
            document: None,
            deltas: Vec::new(),
            next_order: 0,
            runs: Vec::new(),
            plan_calls: HashSet::new(),
            tools: Vec::new(),
            tool_index: HashMap::new(),
            blocking: HashSet::new(),
            exit_plans: HashSet::new(),
            checkpoints: Vec::new(),
            pull_requests: HashSet::new(),
            active: Vec::new(),
            active_totals: Vec::new(),
            phase: Phase::Unknown,
            asked: false,
            last_main_ms: None,
            last_evidence_ms: None,
            last_background_ms: None,
            background_tasks: HashMap::new(),
            revision: 0,
        }
    }

    /// Start over for another session.
    pub fn reset(&mut self, session: SessionInfo) {
        let revision = self.revision + 1;
        *self = Self::new(self.agent);
        self.session = session;
        self.revision = revision;
    }

    pub fn has_session(&self) -> bool {
        self.session.id.is_some()
    }

    pub fn runs(&self) -> &[PlanRun] {
        &self.runs
    }

    pub fn current_run(&self) -> Option<&PlanRun> {
        self.runs.last()
    }

    pub fn tools(&self) -> &[ToolCall] {
        &self.tools
    }

    pub fn checkpoints(&self) -> &[Checkpoint] {
        &self.checkpoints
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// When the main agent last did anything.
    pub fn last_event_ms(&self) -> Option<i64> {
        self.last_evidence_ms
    }

    fn touch(&mut self) {
        self.revision += 1;
    }

    // ---- plan -------------------------------------------------------------

    pub fn plan_op(&mut self, seq: u64, at_ms: Option<i64>, op: PlanOp) {
        self.deltas.push(Delta {
            seq,
            order: self.next_order,
            at_ms,
            op,
        });
        self.next_order += 1;
        self.runs = replay(&self.deltas);
        self.touch();
    }

    /// Remember an update_plan call so its result's step report is trusted.
    pub fn note_plan_call(&mut self, id: Arc<str>) {
        self.plan_calls.insert(id);
    }

    pub fn step_report(
        &mut self,
        id: &str,
        seq: u64,
        at_ms: Option<i64>,
        step: Option<u32>,
        total: u32,
    ) {
        if self.plan_calls.contains(id) {
            self.plan_op(seq, at_ms, PlanOp::Report { step, total });
        }
    }

    pub fn set_document(&mut self, document: PlanDocument) {
        if self.document.as_ref() != Some(&document) {
            self.document = Some(document);
            self.touch();
        }
    }

    pub fn checkpoint(&mut self, kind: CheckpointKind, text: Option<Arc<str>>, at_ms: Option<i64>) {
        // Claude Code repeats some records; keep one of each in a row.
        if self
            .checkpoints
            .last()
            .is_some_and(|last| last.kind == kind && last.text == text)
        {
            return;
        }
        self.checkpoints.push(Checkpoint { kind, text, at_ms });
        if self.checkpoints.len() > MAX_CHECKPOINTS {
            self.checkpoints.remove(0);
        }
        self.touch();
    }

    pub fn pull_request(&mut self, number: u32, at_ms: Option<i64>) {
        if self.pull_requests.insert(number) {
            self.checkpoint(
                CheckpointKind::PullRequest,
                Some(Arc::from(format!("#{number}"))),
                at_ms,
            );
        }
    }

    pub fn exit_plan(&mut self, id: Option<Arc<str>>, at_ms: Option<i64>) {
        if let Some(id) = id {
            self.exit_plans.insert(id);
        }
        self.checkpoint(CheckpointKind::PlanProposed, None, at_ms);
    }

    pub fn wrap_up(
        &mut self,
        seq: u64,
        recap: Arc<str>,
        ask: Option<Arc<str>>,
        blocked: bool,
        at_ms: Option<i64>,
    ) {
        self.asked = ask.is_some() || blocked;
        self.checkpoint(CheckpointKind::WrapUp, Some(recap), at_ms);
        self.plan_op(seq, at_ms, PlanOp::WrapUp);
    }

    // ---- activity ---------------------------------------------------------

    /// Count the time since the last event as work when the agent was
    /// working, and move the clock on.
    fn evidence(&mut self, at_ms: Option<i64>, background: bool) {
        let Some(at) = at_ms else {
            return;
        };
        if background {
            self.last_background_ms = Some(self.last_background_ms.map_or(at, |last| last.max(at)));
        } else {
            self.last_main_ms = Some(self.last_main_ms.map_or(at, |last| last.max(at)));
        }
        let counts = match self.phase {
            Phase::Working => true,
            Phase::TurnEnded => background,
            Phase::Blocked | Phase::Unknown => false,
        };
        if let Some(last) = self.last_evidence_ms {
            if counts && at > last {
                let cap = self.gap_cap();
                let span = (at - last).min(cap);
                self.add_active(at - span, at);
            }
        }
        self.last_evidence_ms = Some(self.last_evidence_ms.map_or(at, |last| last.max(at)));
        if self.session.started_ms.is_none_or(|started| at < started) {
            self.session.started_ms = Some(at);
        }
    }

    fn gap_cap(&self) -> i64 {
        if !self.background_tasks.is_empty() {
            return TOOL_GAP_MS;
        }
        let tool_running = self
            .tools
            .iter()
            .rev()
            .take(32)
            .any(|tool| tool.ended_ms.is_none() && !self.blocking.contains(&tool.id));
        if tool_running {
            TOOL_GAP_MS
        } else {
            THINKING_GAP_MS
        }
    }

    fn add_active(&mut self, start: i64, end: i64) {
        if end <= start {
            return;
        }
        match self.active.last_mut() {
            Some(last) if start <= last.1 => {
                if end > last.1 {
                    let added = end - last.1;
                    last.1 = end;
                    if let Some(total) = self.active_totals.last_mut() {
                        *total += added;
                    }
                }
            }
            Some(last) if start < last.0 => {
                // Out of order (a backfill sorted by time rarely is): insert
                // and rebuild the totals.
                self.active.push((start, end));
                self.active.sort_unstable();
                self.rebuild_active();
            }
            _ => {
                let total = self.active_totals.last().copied().unwrap_or(0) + (end - start);
                self.active.push((start, end));
                self.active_totals.push(total);
            }
        }
    }

    fn rebuild_active(&mut self) {
        let mut merged: Vec<(i64, i64)> = Vec::with_capacity(self.active.len());
        for &(start, end) in &self.active {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        self.active = merged;
        let mut total = 0;
        self.active_totals = self
            .active
            .iter()
            .map(|(start, end)| {
                total += end - start;
                total
            })
            .collect();
    }

    /// Active time before `at`, from the recorded spans.
    fn active_before(&self, at: i64) -> i64 {
        let index = self.active.partition_point(|(start, _)| *start < at);
        if index == 0 {
            return 0;
        }
        let (start, end) = self.active[index - 1];
        let before = if index >= 2 {
            self.active_totals[index - 2]
        } else {
            0
        };
        before + (end.min(at) - start).max(0)
    }

    /// Active time between two moments; with `now`, the gap since the last
    /// event counts too while the agent works.
    pub fn active_between(&self, start: i64, end: Option<i64>, now: i64) -> i64 {
        let until = end.unwrap_or(now);
        let mut active = self.active_before(until) - self.active_before(start);
        if end.is_none() && self.working_now(now) {
            if let Some(last) = self.last_evidence_ms {
                let from = last.max(start);
                active += (now - from).clamp(0, self.gap_cap());
            }
        }
        active.max(0)
    }

    fn working_now(&self, now: i64) -> bool {
        match self.phase {
            Phase::Working => true,
            Phase::TurnEnded => {
                self.last_background_ms
                    .is_some_and(|last| now - last <= BACKGROUND_RECENT_MS)
                    || self
                        .background_tasks
                        .values()
                        .any(|started| now - started <= BACKGROUND_TASK_MS)
            }
            Phase::Blocked | Phase::Unknown => false,
        }
    }

    /// A background shell task or agent started: the agent may end its turn
    /// to wait for it, and is still working.
    pub fn task_started(&mut self, id: Arc<str>, at_ms: Option<i64>) {
        let Some(at) = at_ms else {
            return;
        };
        // Time before the task started counts only if the agent was working.
        self.evidence(at_ms, false);
        self.background_tasks.insert(id, at);
        self.touch();
    }

    pub fn task_finished(&mut self, id: &str, at_ms: Option<i64>) {
        // The gap up to the report counts while the task ran.
        self.evidence(at_ms, true);
        self.background_tasks.remove(id);
        self.touch();
    }

    pub fn status(&self, now: i64) -> Status {
        if !self.has_session() {
            return Status::Empty;
        }
        if self.phase == Phase::Blocked {
            return Status::WaitingOnYou;
        }
        if self.working_now(now) {
            return Status::Working;
        }
        match self.current_run() {
            Some(run) if run.finished() => Status::Done,
            Some(_) if self.asked => Status::WaitingOnYou,
            Some(_) if self.phase == Phase::TurnEnded => Status::Paused,
            _ if self.asked => Status::WaitingOnYou,
            _ => Status::Idle,
        }
    }

    /// The user wrote; their prompt names the goal when nothing else does.
    pub fn prompt(&mut self, text: Option<&str>, at_ms: Option<i64>) {
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            if self.session.first_prompt.is_none() {
                self.session.first_prompt = Some(Arc::from(text));
            }
        }
        self.asked = false;
        self.phase = Phase::Working;
        self.evidence(at_ms, false);
        self.touch();
    }

    /// The agent did something on its main thread.
    pub fn activity(&mut self, at_ms: Option<i64>, ended_turn: bool) {
        if self.phase != Phase::Blocked {
            self.phase = Phase::Working;
        }
        self.evidence(at_ms, false);
        if ended_turn && self.blocking.is_empty() {
            self.phase = Phase::TurnEnded;
        }
        self.touch();
    }

    /// A subagent or other background work did something.
    pub fn background(&mut self, at_ms: Option<i64>) {
        self.evidence(at_ms, true);
        self.touch();
    }

    pub fn turn_started(&mut self, at_ms: Option<i64>) {
        self.asked = false;
        self.phase = Phase::Working;
        self.evidence(at_ms, false);
        self.touch();
    }

    pub fn turn_ended(&mut self, at_ms: Option<i64>) {
        self.evidence(at_ms, false);
        if self.blocking.is_empty() {
            self.phase = Phase::TurnEnded;
        }
        self.touch();
    }

    pub fn tool_started(
        &mut self,
        id: Arc<str>,
        name: Arc<str>,
        detail: Option<Arc<str>>,
        at_ms: Option<i64>,
        subagent: bool,
    ) {
        let Some(at) = at_ms else {
            return;
        };
        if subagent {
            self.evidence(at_ms, true);
        } else {
            if self.phase != Phase::Blocked {
                self.phase = Phase::Working;
            }
            self.evidence(at_ms, false);
            if BLOCKING_TOOLS.contains(&&*name) {
                self.blocking.insert(id.clone());
                self.phase = Phase::Blocked;
            }
        }
        if let Some(&index) = self.tool_index.get(&id) {
            let tool = &mut self.tools[index];
            tool.detail = detail.or(tool.detail.take());
            return;
        }
        let call = ToolCall {
            id: id.clone(),
            name,
            detail,
            started_ms: at,
            ended_ms: None,
            failed: false,
            subagent,
        };
        // Calls stay sorted by start, which `tools_between` relies on. A
        // reader that reports finished calls (Codex) can send one that
        // started before the last.
        if self.tools.last().is_some_and(|last| last.started_ms > at) {
            let index = self.tools.partition_point(|tool| tool.started_ms <= at);
            self.tools.insert(index, call);
            self.reindex_tools();
        } else {
            self.tool_index.insert(id, self.tools.len());
            self.tools.push(call);
        }
        if self.tools.len() > MAX_TOOLS + MAX_TOOLS / 5 {
            self.tools.drain(..self.tools.len() - MAX_TOOLS);
            self.reindex_tools();
        }
        self.touch();
    }

    fn reindex_tools(&mut self) {
        self.tool_index = self
            .tools
            .iter()
            .enumerate()
            .map(|(index, tool)| (tool.id.clone(), index))
            .collect();
    }

    /// A finished tool call, which a reader may report without a start (a
    /// Codex command arrives complete).
    #[allow(clippy::too_many_arguments)]
    pub fn tool_completed(
        &mut self,
        id: Arc<str>,
        name: Arc<str>,
        detail: Option<Arc<str>>,
        started_ms: i64,
        ended_ms: i64,
        failed: bool,
        subagent: bool,
    ) {
        self.tool_started(id.clone(), name, detail, Some(started_ms), subagent);
        self.tool_ended(&id, Some(ended_ms.max(started_ms)), failed);
    }

    /// End every open call, as a reader does when a turn ends without
    /// reporting them (Codex), and clear open questions with them.
    pub fn close_open_tools(&mut self, at_ms: Option<i64>) {
        let Some(at) = at_ms else {
            return;
        };
        for tool in &mut self.tools {
            if tool.ended_ms.is_none() {
                tool.ended_ms = Some(at.max(tool.started_ms));
            }
        }
        self.blocking.clear();
        self.exit_plans.clear();
        if self.phase == Phase::Blocked {
            self.phase = Phase::TurnEnded;
        }
        self.touch();
    }

    pub fn tool_detail(&mut self, id: &str, detail: Arc<str>) {
        if let Some(&index) = self.tool_index.get(id) {
            self.tools[index].detail = Some(detail);
            self.touch();
        }
    }

    pub fn tool_ended(&mut self, id: &str, at_ms: Option<i64>, failed: bool) {
        let subagent = self
            .tool_index
            .get(id)
            .is_some_and(|&index| self.tools[index].subagent);
        self.evidence(at_ms, subagent);
        if let Some(&index) = self.tool_index.get(id) {
            let tool = &mut self.tools[index];
            if tool.ended_ms.is_none() {
                tool.ended_ms = at_ms.or(Some(tool.started_ms));
                tool.failed = failed;
            }
        }
        if self.blocking.remove(id) && self.blocking.is_empty() {
            self.phase = Phase::Working;
        }
        if self.exit_plans.remove(id) {
            let kind = if failed {
                CheckpointKind::PlanSentBack
            } else {
                CheckpointKind::PlanApproved
            };
            self.checkpoint(kind, None, at_ms);
        }
        self.touch();
    }

    /// Tool calls that started in a time window, oldest first.
    pub fn tools_between(&self, start: i64, end: Option<i64>) -> &[ToolCall] {
        let from = self.tools.partition_point(|tool| tool.started_ms < start);
        let to = match end {
            Some(end) => self.tools.partition_point(|tool| tool.started_ms < end),
            None => self.tools.len(),
        };
        &self.tools[from..to.max(from)]
    }

    /// How long each finished step of a plan was active.
    pub fn finished_step_times(&self, run: &PlanRun, now: i64) -> Vec<i64> {
        run.steps
            .iter()
            .filter(|step| step.status == ItemStatus::Completed)
            .filter_map(|step| {
                let (start, end) = (step.started_ms?, step.ended_ms?);
                (end >= start).then(|| self.active_between(start, Some(end), now))
            })
            .collect()
    }

    /// The finished step times of every plan before the current one.
    pub fn earlier_step_times(&self, now: i64) -> Vec<i64> {
        let count = self.runs.len().saturating_sub(1);
        self.runs[..count]
            .iter()
            .flat_map(|run| self.finished_step_times(run, now))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    fn items(spec: &[(&str, ItemStatus)]) -> Vec<PlanItem> {
        spec.iter()
            .map(|(text, status)| PlanItem {
                text: Arc::from(*text),
                status: *status,
            })
            .collect()
    }

    fn statuses(tracker: &PlanTracker) -> Vec<ItemStatus> {
        tracker
            .current_run()
            .unwrap()
            .steps
            .iter()
            .map(|step| step.status)
            .collect()
    }

    use ItemStatus::{Completed as C, InProgress as I, Pending as P};

    fn session() -> SessionInfo {
        SessionInfo {
            id: Some(Arc::from("s")),
            ..SessionInfo::default()
        }
    }

    #[test]
    fn update_plan_deltas_replay_in_file_order() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.plan_op(
            10,
            Some(0),
            PlanOp::Replace {
                items: items(&[("a", I), ("b", P), ("c", P), ("d", P)]),
                scope: None,
            },
        );
        // The advance arrives before the mark but sits later in the file.
        tracker.plan_op(
            30,
            Some(3 * MIN),
            PlanOp::Mark {
                done: vec![2],
                start: Some(3),
            },
        );
        tracker.plan_op(20, Some(MIN), PlanOp::Advance);
        assert_eq!(statuses(&tracker), [C, C, I, P]);
        let run = tracker.current_run().unwrap();
        assert_eq!(run.steps[0].ended_ms, Some(MIN));
        assert_eq!(run.steps[1].started_ms, Some(MIN));
        assert_eq!(run.steps[1].ended_ms, Some(3 * MIN));
        assert_eq!(run.current(), Some(2));
    }

    #[test]
    fn the_last_step_finishes_at_the_wrap_up() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.plan_op(
            1,
            Some(0),
            PlanOp::Replace {
                items: items(&[("a", I), ("b", P)]),
                scope: None,
            },
        );
        tracker.wrap_up(2, Arc::from("mid"), Some(Arc::from("ok?")), true, Some(MIN));
        assert_eq!(
            statuses(&tracker),
            [I, P],
            "a mid-plan wrap-up changes nothing"
        );
        assert_eq!(tracker.status(2 * MIN), Status::WaitingOnYou);
        tracker.plan_op(3, Some(2 * MIN), PlanOp::Advance);
        tracker.wrap_up(4, Arc::from("done"), None, false, Some(3 * MIN));
        assert_eq!(statuses(&tracker), [C, C]);
        assert!(tracker.current_run().unwrap().finished());
    }

    #[test]
    fn a_new_list_closes_the_old_one_and_keeps_shared_steps() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.plan_op(
            1,
            Some(0),
            PlanOp::Replace {
                items: items(&[("a", I), ("b", P)]),
                scope: None,
            },
        );
        tracker.plan_op(2, Some(MIN), PlanOp::Advance);
        tracker.plan_op(
            3,
            Some(2 * MIN),
            PlanOp::Replace {
                items: items(&[("a", C), ("b", I), ("c", P)]),
                scope: Some(Arc::from("continuation")),
            },
        );
        assert_eq!(tracker.runs().len(), 2);
        let run = tracker.current_run().unwrap();
        assert_eq!(run.steps[0].ended_ms, Some(MIN), "a's time carries over");
        assert_eq!(run.steps[1].started_ms, Some(MIN), "b keeps running");
        assert_eq!(tracker.runs()[0].ended_ms, Some(2 * MIN));
    }

    #[test]
    fn step_reports_fix_drift_only_for_known_calls() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.plan_op(
            1,
            Some(0),
            PlanOp::Replace {
                items: items(&[("a", I), ("b", P), ("c", P)]),
                scope: None,
            },
        );
        tracker.step_report("unknown", 2, Some(MIN), Some(3), 3);
        assert_eq!(statuses(&tracker), [I, P, P]);
        tracker.note_plan_call(Arc::from("t"));
        tracker.step_report("t", 3, Some(MIN), Some(3), 3);
        assert_eq!(statuses(&tracker), [C, C, I]);
        tracker.step_report("t", 4, Some(MIN), Some(1), 5);
        assert_eq!(
            statuses(&tracker),
            [C, C, I],
            "a report for another list is ignored"
        );
    }

    #[test]
    fn snapshots_time_the_steps_that_change() {
        let mut tracker = PlanTracker::new(AgentKind::Codex);
        tracker.reset(session());
        tracker.plan_op(
            1,
            Some(0),
            PlanOp::Snapshot {
                items: items(&[("a", I), ("b", P)]),
            },
        );
        tracker.plan_op(
            2,
            Some(MIN),
            PlanOp::Snapshot {
                items: items(&[("a", C), ("b", I)]),
            },
        );
        let run = tracker.current_run().unwrap();
        assert_eq!(tracker.runs().len(), 1);
        assert_eq!(run.steps[0].started_ms, Some(0));
        assert_eq!(run.steps[0].ended_ms, Some(MIN));
        assert_eq!(run.steps[1].started_ms, Some(MIN));
        tracker.plan_op(
            3,
            Some(2 * MIN),
            PlanOp::Snapshot {
                items: items(&[("x", I), ("y", P)]),
            },
        );
        assert_eq!(tracker.runs().len(), 2, "different steps start a new plan");
    }

    #[test]
    fn waiting_on_the_user_does_not_count_as_work() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.prompt(Some("go"), Some(0));
        tracker.activity(Some(MIN), false);
        tracker.tool_started(
            Arc::from("q"),
            Arc::from("AskUserQuestion"),
            None,
            Some(2 * MIN),
            false,
        );
        assert_eq!(tracker.status(3 * MIN), Status::WaitingOnYou);
        // Twenty minutes pass before the answer.
        tracker.tool_ended("q", Some(22 * MIN), false);
        tracker.activity(Some(23 * MIN), true);
        assert_eq!(tracker.active_between(0, Some(23 * MIN), 30 * MIN), 3 * MIN);
        assert_eq!(tracker.status(40 * MIN), Status::Idle);
    }

    #[test]
    fn long_gaps_are_capped_unless_a_tool_runs() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.prompt(Some("go"), Some(0));
        tracker.activity(Some(20 * MIN), false);
        assert_eq!(
            tracker.active_between(0, Some(20 * MIN), 20 * MIN),
            THINKING_GAP_MS
        );
        tracker.tool_started(
            Arc::from("b"),
            Arc::from("Bash"),
            None,
            Some(20 * MIN),
            false,
        );
        tracker.tool_ended("b", Some(32 * MIN), false);
        assert_eq!(
            tracker.active_between(20 * MIN, Some(32 * MIN), 40 * MIN),
            12 * MIN
        );
    }

    #[test]
    fn plan_approval_and_failed_tools_are_recorded() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.exit_plan(Some(Arc::from("x")), Some(0));
        tracker.tool_started(
            Arc::from("x"),
            Arc::from("ExitPlanMode"),
            None,
            Some(0),
            false,
        );
        assert_eq!(tracker.status(MIN), Status::WaitingOnYou);
        tracker.tool_ended("x", Some(MIN), false);
        assert_eq!(
            tracker.checkpoints().last().unwrap().kind,
            CheckpointKind::PlanApproved
        );
        tracker.tool_started(
            Arc::from("b"),
            Arc::from("Bash"),
            None,
            Some(2 * MIN),
            false,
        );
        tracker.tool_detail("b", Arc::from("Run tests"));
        tracker.tool_ended("b", Some(3 * MIN), true);
        let tool = tracker.tools().last().unwrap();
        assert!(tool.failed);
        assert_eq!(tool.detail.as_deref(), Some("Run tests"));
        assert_eq!(tracker.tools_between(2 * MIN, None).len(), 1);
        assert_eq!(tracker.tools_between(0, Some(2 * MIN)).len(), 1);
    }

    #[test]
    fn background_work_keeps_an_ended_turn_working() {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(session());
        tracker.prompt(Some("go"), Some(0));
        tracker.activity(Some(MIN), true);
        tracker.background(Some(2 * MIN));
        assert_eq!(tracker.status(2 * MIN + 30_000), Status::Working);
        assert_eq!(tracker.status(10 * MIN), Status::Idle);
        assert_eq!(tracker.active_between(0, Some(2 * MIN), 10 * MIN), 2 * MIN);
        // A background build keeps it working until it reports back.
        tracker.task_started(Arc::from("b1"), Some(11 * MIN));
        assert_eq!(tracker.status(20 * MIN), Status::Working);
        tracker.task_finished("b1", Some(23 * MIN));
        assert_eq!(tracker.status(30 * MIN), Status::Idle);
        assert_eq!(
            tracker.active_between(11 * MIN, Some(23 * MIN), 30 * MIN),
            12 * MIN
        );
    }
}
