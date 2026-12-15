//! One JSON object per event: the format `exepert-lanes watch --json`
//! prints, kept here so other tools can use the same shape.
//!
//! Every object has `"type"` and, where the record says them, `"at_ms"`
//! (ms since 1970), `"cwd"`, `"branch"` and `"subagent"`. The rest depends
//! on the type; see the README for the full list. New fields may be added
//! in minor versions; fields are not renamed or removed before 1.0 without
//! a note in the changelog.

use crate::{
    lanes::{LaneKey, LaneMeta},
    plan_records::{ItemStatus, PlanItem, PlanRecordKind},
    transcript::{
        ActivityKind, EditKind, LineKind, RetryReason, SessionEvent, SignalKind, Stamp, StopReason,
        TaskEvent, TaskKind, TaskOutcome,
    },
};
use serde_json::{json, Map, Value};

/// What to put in each object.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Include every edit's hunks (`"hunks"`), not only its line counts.
    pub diffs: bool,
}

/// The session a lane follows, as `"agent"` and `"session"`.
pub fn lane(key: &LaneKey) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert("agent".into(), json!(agent_name(key)));
    let session = match key {
        LaneKey::Claude(path) | LaneKey::Codex(path) => path.to_string_lossy().into_owned(),
        LaneKey::Ilmu(id) => id.to_string(),
    };
    object.insert("session".into(), json!(session));
    object
}

/// `"claude-code"`, `"codex"` or `"ilmucode"`.
pub fn agent_name(key: &LaneKey) -> &'static str {
    match key {
        LaneKey::Claude(_) => "claude-code",
        LaneKey::Codex(_) => "codex",
        LaneKey::Ilmu(_) => "ilmucode",
    }
}

/// A lane's labels.
pub fn meta(meta: &LaneMeta) -> Map<String, Value> {
    let mut object = Map::new();
    put(&mut object, "title", meta.title.as_deref());
    put(&mut object, "project", meta.project.as_deref());
    put(&mut object, "branch", meta.branch.as_deref());
    put(&mut object, "folder", meta.folder.as_deref());
    if let Some(began) = meta.began_ms {
        object.insert("began_ms".into(), json!(began));
    }
    object
}

/// One event.
pub fn event(event: &SessionEvent, options: Options) -> Map<String, Value> {
    let mut object = Map::new();
    match event {
        SessionEvent::Prompt(prompt) => {
            object.insert("type".into(), json!("prompt"));
            object.insert("text".into(), json!(prompt.text));
        }
        SessionEvent::Edit(edit) => {
            object.insert("type".into(), json!("edit"));
            object.insert("path".into(), json!(edit.path));
            object.insert(
                "edit".into(),
                json!(match edit.kind {
                    EditKind::Create => "create",
                    EditKind::Update => "update",
                    EditKind::Edit => "edit",
                }),
            );
            object.insert("added".into(), json!(edit.added()));
            object.insert("removed".into(), json!(edit.removed()));
            object.insert("redacted".into(), json!(edit.redacted));
            if options.diffs && !edit.redacted {
                let hunks = edit
                    .hunks
                    .iter()
                    .map(|hunk| {
                        let lines = hunk
                            .lines
                            .iter()
                            .map(|line| {
                                let sign = match line.kind {
                                    LineKind::Context => ' ',
                                    LineKind::Removed => '-',
                                    LineKind::Added => '+',
                                };
                                format!("{sign}{}", line.text)
                            })
                            .collect::<Vec<_>>();
                        json!({
                            "old_start": hunk.old_start,
                            "new_start": hunk.new_start,
                            "lines": lines,
                        })
                    })
                    .collect::<Vec<_>>();
                object.insert("hunks".into(), json!(hunks));
            }
        }
        SessionEvent::Title(title) => {
            object.insert("type".into(), json!("title"));
            object.insert("title".into(), json!(title));
        }
        SessionEvent::Activity(activity) => {
            object.insert("type".into(), json!("activity"));
            object.insert("activity".into(), json!(activity_name(activity.kind)));
            put(&mut object, "tool", activity.tool.as_deref());
            put(&mut object, "model", activity.model.as_deref());
            if let Some(usage) = activity.usage {
                object.insert(
                    "usage".into(),
                    json!({
                        "context": usage.context,
                        "input": usage.input,
                        "output": usage.output,
                        "thinking": usage.thinking,
                        "cache_write": usage.cache_write,
                        "cache_read": usage.cache_read,
                    }),
                );
            }
            if let Some(reason) = activity.detail.stop_reason {
                object.insert("stop_reason".into(), json!(stop_name(reason)));
            }
            put(
                &mut object,
                "tool_use_id",
                activity.detail.tool_use_id.as_deref(),
            );
        }
        SessionEvent::Signal { kind, .. } => {
            object.insert("type".into(), json!("signal"));
            match kind {
                SignalKind::ToolDone { tool_use_id } => {
                    object.insert("signal".into(), json!("tool_done"));
                    object.insert("tool_use_id".into(), json!(&**tool_use_id));
                }
                SignalKind::Interrupted => {
                    object.insert("signal".into(), json!("interrupted"));
                }
                SignalKind::ApiRetry {
                    attempt,
                    max,
                    reason,
                } => {
                    object.insert("signal".into(), json!("api_retry"));
                    object.insert("attempt".into(), json!(attempt));
                    object.insert("max".into(), json!(max));
                    object.insert(
                        "reason".into(),
                        json!(match reason {
                            RetryReason::Network => "network",
                            RetryReason::RateLimit => "rate_limit",
                            RetryReason::Other => "other",
                        }),
                    );
                }
                SignalKind::CompactBoundary { pre_tokens, auto } => {
                    object.insert("signal".into(), json!("compacted"));
                    object.insert("pre_tokens".into(), json!(pre_tokens));
                    object.insert("auto".into(), json!(auto));
                }
            }
        }
        SessionEvent::Command(command) => {
            object.insert("type".into(), json!("command"));
            object.insert("tool".into(), json!(&*command.tool));
            object.insert("command".into(), json!(&*command.command));
            put(&mut object, "description", command.description.as_deref());
            object.insert("background".into(), json!(command.background));
            object.insert("tool_use_id".into(), json!(&*command.tool_use_id));
        }
        SessionEvent::Task(TaskEvent::Started(start)) => {
            object.insert("type".into(), json!("task_started"));
            object.insert("task_id".into(), json!(&*start.task_id));
            object.insert("task".into(), json!(task_name(start.kind)));
            put(&mut object, "description", start.description.as_deref());
            put(&mut object, "output_path", start.output_path.as_deref());
        }
        SessionEvent::Task(TaskEvent::Finished(finish)) => {
            object.insert("type".into(), json!("task_finished"));
            object.insert("task_id".into(), json!(&*finish.task_id));
            object.insert(
                "outcome".into(),
                json!(match finish.outcome {
                    TaskOutcome::Completed => "completed",
                    TaskOutcome::Failed => "failed",
                    TaskOutcome::Killed => "killed",
                    TaskOutcome::Stopped => "stopped",
                    TaskOutcome::Other => "other",
                }),
            );
            object.insert("summary".into(), json!(&*finish.summary));
            if let Some(code) = finish.exit_code {
                object.insert("exit_code".into(), json!(code));
            }
            if let Some(usage) = finish.usage {
                object.insert(
                    "usage".into(),
                    json!({
                        "total_tokens": usage.total_tokens,
                        "tool_uses": usage.tool_uses,
                        "duration_ms": usage.duration_ms,
                    }),
                );
            }
        }
        SessionEvent::Plan(record) => {
            object.insert("type".into(), json!("plan"));
            plan(&mut object, &record.kind);
        }
    }
    if let Some(stamp) = event.stamp() {
        stamp_fields(&mut object, stamp);
    }
    object
}

fn plan(object: &mut Map<String, Value>, kind: &PlanRecordKind) {
    let (name, fields) = match kind {
        PlanRecordKind::Replace { items, scope, .. } => (
            "replace",
            json!({ "items": plan_items(items), "scope": scope.as_deref() }),
        ),
        PlanRecordKind::Advance { .. } => ("advance", json!({})),
        PlanRecordKind::Mark { done, start, .. } => {
            ("mark", json!({ "done": done, "start": start }))
        }
        PlanRecordKind::Snapshot { items } => ("todos", json!({ "items": plan_items(items) })),
        PlanRecordKind::Document { path } => ("document", json!({ "path": &**path })),
        PlanRecordKind::ExitPlan { path, .. } => ("exit_plan", json!({ "path": path.as_deref() })),
        PlanRecordKind::Chapter { title } => ("chapter", json!({ "title": &**title })),
        PlanRecordKind::WrapUp {
            recap,
            ask,
            blocked,
        } => (
            "wrap_up",
            json!({ "recap": &**recap, "ask": ask.as_deref(), "blocked": blocked }),
        ),
        PlanRecordKind::ToolDetail {
            tool_use_id,
            detail,
        } => (
            "tool_detail",
            json!({ "tool_use_id": &**tool_use_id, "detail": &**detail }),
        ),
        PlanRecordKind::StepReport { step, total, .. } => {
            ("step_report", json!({ "step": step, "total": total }))
        }
        PlanRecordKind::PullRequest { number, url } => {
            ("pull_request", json!({ "number": number, "url": &**url }))
        }
    };
    object.insert("plan".into(), json!(name));
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            if !value.is_null() {
                object.insert(key, value);
            }
        }
    }
}

fn plan_items(items: &[PlanItem]) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            json!({
                "text": &*item.text,
                "status": match item.status {
                    ItemStatus::Pending => "pending",
                    ItemStatus::InProgress => "in_progress",
                    ItemStatus::Completed => "completed",
                },
            })
        })
        .collect()
}

fn stamp_fields(object: &mut Map<String, Value>, stamp: &Stamp) {
    if let Some(at) = stamp.at_ms {
        object.insert("at_ms".into(), json!(at));
    }
    put(object, "cwd", stamp.cwd.as_deref());
    put(object, "branch", stamp.branch.as_deref());
    if stamp.subagent {
        object.insert("subagent".into(), json!(true));
    }
}

fn put(object: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        object.insert(key.into(), json!(value));
    }
}

/// The activity's name in the JSON output.
pub fn activity_name(kind: ActivityKind) -> &'static str {
    match kind {
        ActivityKind::Thinking => "thinking",
        ActivityKind::Responding => "responding",
        ActivityKind::Planning => "planning",
        ActivityKind::Reading => "reading",
        ActivityKind::Researching => "researching",
        ActivityKind::Editing => "editing",
        ActivityKind::Running => "running",
        ActivityKind::Delegating => "delegating",
        ActivityKind::Tool => "tool",
        ActivityKind::Error => "error",
        ActivityKind::Compacted => "compacted",
    }
}

fn stop_name(reason: StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::ToolUse => "tool_use",
        StopReason::MaxTokens => "max_tokens",
        StopReason::StopSequence => "stop_sequence",
        StopReason::PauseTurn => "pause_turn",
        StopReason::Refusal => "refusal",
        StopReason::Other => "other",
    }
}

fn task_name(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Shell => "shell",
        TaskKind::Agent => "agent",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::parse_events;

    const PLAN_FIXTURE: &str = include_str!("../tests/fixtures/claude-plan-tracker.jsonl");
    const TASK_FIXTURE: &str = include_str!("../tests/fixtures/claude-background-tasks.jsonl");

    #[test]
    fn every_fixture_event_has_a_type_and_the_plan_reads_back() {
        let mut types = std::collections::BTreeSet::new();
        let mut plan_items = None;
        for fixture in [PLAN_FIXTURE, TASK_FIXTURE] {
            for event in events(fixture) {
                let object = event_object(&event);
                let kind = object["type"].as_str().expect("a type").to_owned();
                if kind == "plan" && object["plan"] == "replace" {
                    plan_items = Some(object["items"].clone());
                }
                types.insert(kind);
            }
        }
        for expected in [
            "prompt",
            "activity",
            "plan",
            "command",
            "task_started",
            "task_finished",
        ] {
            assert!(types.contains(expected), "no {expected} in {types:?}");
        }
        let items = plan_items.expect("a replace record");
        assert_eq!(items[0]["status"], "in_progress");
    }

    #[test]
    fn a_fake_key_in_a_command_never_reaches_the_json() {
        for event in events(TASK_FIXTURE) {
            let text = Value::Object(event_object(&event)).to_string();
            assert!(
                !text.contains("fake0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8"),
                "{text}"
            );
        }
    }

    fn events(fixture: &str) -> Vec<SessionEvent> {
        let mut out = Vec::new();
        for line in fixture.lines() {
            parse_events(line, false, &mut out);
        }
        out
    }

    fn event_object(event: &SessionEvent) -> Map<String, Value> {
        super::event(event, Options { diffs: true })
    }
}
