//! Claude Code session events into the PLAN tracker.

use super::sessions::SessionSummary;
use crate::{
    plan::{CheckpointKind, PlanDocument, PlanOp, PlanTracker, SessionInfo},
    plan_records::{PlanRecord, PlanRecordKind},
    transcript::{ActivityKind, SessionEvent, SignalKind, StopReason, TaskEvent},
};
use std::sync::Arc;

pub fn session_info(summary: &SessionSummary) -> SessionInfo {
    SessionInfo {
        id: Some(Arc::from(summary.id.as_str())),
        title: summary.title.as_deref().map(Arc::from),
        project: Some(Arc::from(summary.project_label.as_str())),
        branch: None,
        cwd: summary.cwd.as_deref().map(Arc::from),
        first_prompt: None,
        started_ms: None,
    }
}

pub fn observe(tracker: &mut PlanTracker, event: &SessionEvent) {
    if let Some(stamp) = event.stamp().filter(|stamp| !stamp.subagent) {
        if let Some(branch) = stamp.branch.as_deref() {
            if tracker.session.branch.as_deref() != Some(branch) {
                tracker.session.branch = Some(Arc::from(branch));
            }
        }
        if tracker.session.cwd.is_none() {
            tracker.session.cwd = stamp.cwd.as_deref().map(Arc::from);
        }
    }
    match event {
        SessionEvent::Title(title) => {
            tracker.session.title = Some(Arc::from(title.as_str()));
            tracker.revision += 1;
        }
        SessionEvent::Prompt(prompt) => {
            tracker.prompt(Some(&prompt.text), prompt.stamp.at_ms);
        }
        SessionEvent::Activity(activity) => {
            let at = activity.stamp.at_ms;
            let subagent = activity.stamp.subagent;
            match activity.kind {
                ActivityKind::Error => {
                    if let Some(id) = &activity.detail.tool_use_id {
                        tracker.tool_ended(id, at, true);
                    }
                    return;
                }
                ActivityKind::Compacted => {
                    if !subagent {
                        tracker.checkpoint(CheckpointKind::Compacted, None, at);
                    }
                    return;
                }
                _ => {}
            }
            if let (Some(tool), Some(id)) = (&activity.tool, &activity.detail.tool_use_id) {
                if tool.ends_with("__update_plan") {
                    tracker.note_plan_call(id.clone());
                }
                tracker.tool_started(id.clone(), Arc::from(tool.as_str()), None, at, subagent);
            }
            if subagent {
                tracker.background(at);
            } else {
                let ended = activity.detail.stop_reason == Some(StopReason::EndTurn);
                tracker.activity(at, ended);
            }
        }
        SessionEvent::Signal { kind, stamp } => match kind {
            SignalKind::ToolDone { tool_use_id } => {
                tracker.tool_ended(tool_use_id, stamp.at_ms, false);
            }
            SignalKind::Interrupted => {
                tracker.checkpoint(CheckpointKind::Interrupted, None, stamp.at_ms);
                tracker.turn_ended(stamp.at_ms);
            }
            SignalKind::CompactBoundary { .. } => {
                if !stamp.subagent {
                    tracker.checkpoint(CheckpointKind::Compacted, None, stamp.at_ms);
                }
            }
            SignalKind::ApiRetry { .. } => {}
        },
        SessionEvent::Plan(record) => plan_record(tracker, record),
        SessionEvent::Edit(edit) => {
            if edit.stamp.subagent {
                tracker.background(edit.stamp.at_ms);
            }
        }
        SessionEvent::Task(TaskEvent::Started(start)) if !start.stamp.subagent => {
            tracker.task_started(start.task_id.clone(), start.stamp.at_ms);
        }
        SessionEvent::Task(TaskEvent::Finished(finish)) if !finish.stamp.subagent => {
            tracker.task_finished(&finish.task_id, finish.stamp.at_ms);
        }
        SessionEvent::Command(_) | SessionEvent::Task(_) => {}
    }
}

fn plan_record(tracker: &mut PlanTracker, record: &PlanRecord) {
    let at = record.stamp.at_ms;
    let main = !record.stamp.subagent;
    match &record.kind {
        PlanRecordKind::Replace {
            tool_use_id,
            items,
            scope,
        } if main => {
            if let Some(id) = tool_use_id {
                tracker.note_plan_call(id.clone());
            }
            tracker.plan_op(
                record.seq,
                at,
                PlanOp::Replace {
                    items: items.clone(),
                    scope: scope.clone(),
                },
            );
        }
        PlanRecordKind::Advance { tool_use_id } if main => {
            if let Some(id) = tool_use_id {
                tracker.note_plan_call(id.clone());
            }
            tracker.plan_op(record.seq, at, PlanOp::Advance);
        }
        PlanRecordKind::Mark {
            tool_use_id,
            done,
            start,
        } if main => {
            if let Some(id) = tool_use_id {
                tracker.note_plan_call(id.clone());
            }
            tracker.plan_op(
                record.seq,
                at,
                PlanOp::Mark {
                    done: done.clone(),
                    start: *start,
                },
            );
        }
        PlanRecordKind::Snapshot { items } if main => {
            tracker.plan_op(
                record.seq,
                at,
                PlanOp::Snapshot {
                    items: items.clone(),
                },
            );
        }
        PlanRecordKind::Document { path } if main => {
            tracker.set_document(PlanDocument::Path(path.clone()));
        }
        PlanRecordKind::ExitPlan { tool_use_id, path } if main => {
            if let Some(path) = path {
                tracker.set_document(PlanDocument::Path(path.clone()));
            }
            tracker.exit_plan(tool_use_id.clone(), at);
        }
        PlanRecordKind::Chapter { title } if main => {
            tracker.checkpoint(CheckpointKind::Chapter, Some(title.clone()), at);
        }
        PlanRecordKind::WrapUp {
            recap,
            ask,
            blocked,
        } if main => {
            tracker.wrap_up(record.seq, recap.clone(), ask.clone(), *blocked, at);
        }
        PlanRecordKind::StepReport {
            tool_use_id,
            step,
            total,
        } if main => {
            tracker.step_report(tool_use_id, record.seq, at, *step, *total);
        }
        PlanRecordKind::ToolDetail {
            tool_use_id,
            detail,
        } => tracker.tool_detail(tool_use_id, detail.clone()),
        PlanRecordKind::PullRequest { number, .. } => tracker.pull_request(*number, at),
        // A subagent's own plan is its business; its tools still count.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_records::ItemStatus;
    use crate::{
        plan::{AgentKind, Status},
        transcript::parse_events,
    };

    const FIXTURE: &str = include_str!("../../tests/fixtures/claude-plan-tracker.jsonl");

    fn tracker_from_fixture() -> PlanTracker {
        let mut tracker = PlanTracker::new(AgentKind::Claude);
        tracker.reset(SessionInfo {
            id: Some(Arc::from("fixture")),
            ..SessionInfo::default()
        });
        let mut offset = 0u64;
        for line in FIXTURE.lines() {
            let mut events = Vec::new();
            parse_events(line, false, &mut events);
            for event in &mut events {
                if let SessionEvent::Plan(record) = event {
                    Arc::get_mut(record).unwrap().seq = offset;
                }
            }
            for event in &events {
                observe(&mut tracker, event);
            }
            offset += line.len() as u64 + 1;
        }
        tracker
    }

    #[test]
    fn a_real_transcript_replays_its_plan_tools_and_checkpoints() {
        let tracker = tracker_from_fixture();
        let run = tracker.current_run().expect("a plan");
        let statuses = run.steps.iter().map(|step| step.status).collect::<Vec<_>>();
        assert_eq!(
            statuses,
            [
                ItemStatus::Completed,
                ItemStatus::Completed,
                ItemStatus::InProgress,
                ItemStatus::Pending
            ]
        );
        assert_eq!(
            &*run.steps[0].text,
            "Explore Brain agent data, layout and plan sources"
        );
        assert!(matches!(
            &tracker.document,
            Some(PlanDocument::Path(path)) if path.ends_with("moonlit-map.md")
        ));
        let kinds = tracker
            .checkpoints()
            .iter()
            .map(|checkpoint| checkpoint.kind)
            .collect::<Vec<_>>();
        assert!(kinds.contains(&CheckpointKind::Chapter));
        assert!(kinds.contains(&CheckpointKind::PlanApproved));
        assert!(kinds.contains(&CheckpointKind::PullRequest));
        let bash = tracker
            .tools()
            .iter()
            .find(|tool| &*tool.name == "Bash")
            .expect("a Bash call");
        assert_eq!(bash.detail.as_deref(), Some("Check the fix worktree state"));
        assert!(bash.ended_ms.is_some());
        assert!(tracker.tools().iter().any(|tool| tool.failed));
        assert_eq!(
            tracker.session.branch.as_deref(),
            Some("feat/desktop-plan-tracker")
        );
        assert_ne!(tracker.status(i64::MAX / 2), Status::Empty);
    }

    #[test]
    fn copies_of_plan_calls_in_api_requests_are_ignored() {
        let tracker = tracker_from_fixture();
        assert_eq!(tracker.runs().len(), 1, "the api-request copy adds no plan");
    }
}
