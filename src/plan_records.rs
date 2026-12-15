//! Plan and progress records in a Claude Code transcript, for the PLAN
//! tracker.
//!
//! The agent publishes its checklist with `mcp__ccd_turn__update_plan`: a
//! call with `items` replaces the list, later calls move it on with
//! `advance`, or with `done` and `start` (1-based). The Claude Code CLI uses
//! `TodoWrite`, which sends the whole list each time. Around those, a few
//! records mark checkpoints: the plan file a plan-mode session writes
//! (`planFilePath`), its approval (`ExitPlanMode`), chapters, the wrap-up
//! recap, and pull requests. Each tool call's short detail (a command's
//! description, a file path, a search pattern) lets the tracker show what a
//! step is doing.
//!
//! Every text is folded, scrubbed with [`scrub_credentials`] and capped. The
//! agent's replies, tool output and plan text are never read here: a plan
//! file is read from disk by the tracker, and only while it is shown.

use crate::transcript::{parse_timestamp_ms, scrub_credentials, Stamp};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

/// The most of one checklist step kept.
pub const STEP_TEXT_CHARS: usize = 400;
/// The most of a tool call's detail kept.
pub const TOOL_DETAIL_CHARS: usize = 160;
/// The most of a chapter title, wrap-up recap or question kept.
pub const NOTE_CHARS: usize = 300;
/// The most steps one list keeps.
pub const MAX_STEPS: usize = 64;

/// What Claude Code's update_plan result says, which checks the replay.
const STEP_REPORT_LEAD: &str = "Plan updated: step ";
const PLAN_SHOWN_LEAD: &str = "Plan shown (";
pub(super) const STEP_REPORT_MARKERS: [&str; 2] = [STEP_REPORT_LEAD, PLAN_SHOWN_LEAD];
pub(super) const PLAN_FILE_MARKER: &str = "\"planFilePath\"";
pub(super) const ATTACHMENT_MARKER: &str = "\"type\":\"attachment\"";
pub(super) const PR_LINK_MARKER: &str = "\"type\":\"pr-link\"";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemStatus {
    Pending,
    InProgress,
    Completed,
}

impl ItemStatus {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "completed" | "done" | "complete" => Self::Completed,
            "in_progress" | "in-progress" | "active" | "running" => Self::InProgress,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    pub text: Arc<str>,
    pub status: ItemStatus,
}

/// One plan or progress record, with where it sits in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRecord {
    pub kind: PlanRecordKind,
    pub stamp: Stamp,
    /// The byte offset of the record's line in its transcript, set by the
    /// tailer. Timestamps can run backwards in a transcript (a compaction
    /// summary is stamped when it was prepared), so plan changes replay in
    /// this order.
    pub seq: u64,
}

impl PlanRecord {
    /// Changes to the plan itself, which a long session's history keeps when
    /// it trims older events; tool details and reports can go.
    pub fn is_structural(&self) -> bool {
        !matches!(
            self.kind,
            PlanRecordKind::ToolDetail { .. } | PlanRecordKind::PullRequest { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRecordKind {
    /// `update_plan` with `items`: the whole list, starting a new plan.
    Replace {
        tool_use_id: Option<Arc<str>>,
        items: Vec<PlanItem>,
        scope: Option<Arc<str>>,
    },
    /// `update_plan` with `advance`: the current step is done and the next
    /// one starts.
    Advance { tool_use_id: Option<Arc<str>> },
    /// `update_plan` with `done` and/or `start`, 1-based.
    Mark {
        tool_use_id: Option<Arc<str>>,
        done: Vec<u32>,
        start: Option<u32>,
    },
    /// `TodoWrite`: the whole list with its statuses.
    Snapshot { items: Vec<PlanItem> },
    /// The plan file a plan-mode session writes.
    Document { path: Arc<str> },
    /// `ExitPlanMode`: the plan goes to the user, who approves it when the
    /// call succeeds.
    ExitPlan {
        tool_use_id: Option<Arc<str>>,
        path: Option<Arc<str>>,
    },
    /// `mark_chapter`.
    Chapter { title: Arc<str> },
    /// `wrap_up`: the turn's recap and the question it leaves, if any.
    WrapUp {
        recap: Arc<str>,
        ask: Option<Arc<str>>,
        blocked: bool,
    },
    /// What a tool call works on, for the step's tool list.
    ToolDetail {
        tool_use_id: Arc<str>,
        detail: Arc<str>,
    },
    /// What Claude Code answered an update_plan call: step `step` (when one
    /// is in progress) of `total`.
    StepReport {
        tool_use_id: Arc<str>,
        step: Option<u32>,
        total: u32,
    },
    /// A pull request the session opened.
    PullRequest { number: u32, url: Arc<str> },
}

/// A note for the tracker: whitespace folded, scrubbed, at most `limit`
/// characters.
pub fn note_text(raw: &str, limit: usize) -> String {
    let folded = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let scrubbed = scrub_credentials(&folded);
    let mut chars = scrubbed.chars();
    let mut text = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        text.push('…');
    }
    text
}

fn note(raw: &str, limit: usize) -> Option<Arc<str>> {
    let text = note_text(raw, limit);
    (!text.is_empty()).then(|| Arc::from(text))
}

/// A path for a tool row: its last three parts.
pub fn short_path(raw: &str) -> String {
    let forward = raw.trim().replace('\\', "/");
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

/// Checklist items from `[{content|step, status}]`; others are skipped.
pub fn plan_items(value: &Value) -> Vec<PlanItem> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let text = item
                .get("content")
                .or_else(|| item.get("step"))
                .or_else(|| item.get("subject"))
                .and_then(Value::as_str)?;
            Some(PlanItem {
                text: note(text, STEP_TEXT_CHARS)?,
                status: item
                    .get("status")
                    .and_then(Value::as_str)
                    .map_or(ItemStatus::Pending, ItemStatus::parse),
            })
        })
        .take(MAX_STEPS)
        .collect()
}

/// 1-based step numbers from `[1, 2]` or a single number.
pub fn step_numbers(value: &Value) -> Vec<u32> {
    match value {
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_u64)
            .filter_map(|number| u32::try_from(number).ok())
            .filter(|number| *number >= 1)
            .take(MAX_STEPS)
            .collect(),
        Value::Number(number) => number
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .filter(|number| *number >= 1)
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// The inputs of the tools the tracker reads, as the transcript parser hands
/// them over. Every field is optional; a tool reads only its own.
#[derive(Default)]
pub struct ToolFields<'a> {
    pub command: Option<&'a str>,
    pub description: Option<&'a str>,
    pub file_path: Option<&'a str>,
    pub pattern: Option<&'a str>,
    pub url: Option<&'a str>,
    pub query: Option<&'a str>,
    pub title: Option<&'a str>,
    pub recap: Option<&'a str>,
    pub ask: Option<&'a str>,
    pub scope: Option<&'a str>,
    pub plan_file_path: Option<&'a str>,
    pub advance: bool,
    pub blocked: bool,
    pub items: Option<&'a Value>,
    pub todos: Option<&'a Value>,
    pub done: Option<&'a Value>,
    pub start: Option<&'a Value>,
}

/// The plan records one tool call yields.
pub fn tool_records(
    name: &str,
    tool_use_id: Option<&str>,
    fields: &ToolFields<'_>,
) -> Vec<PlanRecordKind> {
    let id = tool_use_id.map(Arc::from);
    let mut out = Vec::new();
    if name.ends_with("__update_plan") {
        if let Some(items) = fields.items {
            out.push(PlanRecordKind::Replace {
                tool_use_id: id.clone(),
                items: plan_items(items),
                scope: fields.scope.and_then(|scope| note(scope, 40)),
            });
        } else if fields.advance {
            out.push(PlanRecordKind::Advance {
                tool_use_id: id.clone(),
            });
        } else if fields.done.is_some() || fields.start.is_some() {
            out.push(PlanRecordKind::Mark {
                tool_use_id: id.clone(),
                done: fields.done.map(step_numbers).unwrap_or_default(),
                start: fields
                    .start
                    .map(step_numbers)
                    .and_then(|numbers| numbers.first().copied()),
            });
        }
    } else if name == "TodoWrite" {
        if let Some(todos) = fields.todos {
            out.push(PlanRecordKind::Snapshot {
                items: plan_items(todos),
            });
        }
    } else if name == "ExitPlanMode" {
        let path: Option<Arc<str>> = fields
            .plan_file_path
            .map(str::trim)
            .filter(|path| !path.is_empty() && !path.contains('\n'))
            .map(Arc::from);
        if let Some(path) = &path {
            out.push(PlanRecordKind::Document { path: path.clone() });
        }
        out.push(PlanRecordKind::ExitPlan {
            tool_use_id: id.clone(),
            path,
        });
    } else if name.ends_with("__mark_chapter") {
        if let Some(title) = fields.title.and_then(|title| note(title, NOTE_CHARS)) {
            out.push(PlanRecordKind::Chapter { title });
        }
    } else if name.ends_with("__wrap_up") {
        if let Some(recap) = fields.recap.and_then(|recap| note(recap, NOTE_CHARS)) {
            out.push(PlanRecordKind::WrapUp {
                recap,
                ask: fields.ask.and_then(|ask| note(ask, NOTE_CHARS)),
                blocked: fields.blocked,
            });
        }
    }
    if let (Some(id), Some(detail)) = (id, tool_detail(name, fields)) {
        out.push(PlanRecordKind::ToolDetail {
            tool_use_id: id,
            detail,
        });
    }
    out
}

/// What a tool call works on, in a few words.
fn tool_detail(name: &str, fields: &ToolFields<'_>) -> Option<Arc<str>> {
    let text = match name {
        "Bash" | "PowerShell" | "Monitor" => fields
            .description
            .filter(|text| !text.trim().is_empty())
            .or_else(|| fields.command.and_then(|command| command.lines().next()))?
            .to_owned(),
        "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "NotebookRead" => {
            short_path(fields.file_path?)
        }
        "Grep" | "Glob" => fields.pattern?.to_owned(),
        "WebFetch" => fields.url?.to_owned(),
        "WebSearch" => fields.query?.to_owned(),
        "Agent" | "Task" => fields.description?.to_owned(),
        _ if name.ends_with("__mark_chapter") => fields.title?.to_owned(),
        _ => fields.description?.to_owned(),
    };
    note(&text, TOOL_DETAIL_CHARS)
}

/// "Plan updated: step K of N …" or "Plan shown (N steps)." in an
/// update_plan result.
pub fn parse_step_report(text: &str) -> Option<(Option<u32>, u32)> {
    if let Some(start) = text.find(STEP_REPORT_LEAD) {
        let rest = &text[start + STEP_REPORT_LEAD.len()..];
        let (step, rest) = rest.split_once(" of ")?;
        let total = rest
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>();
        return Some((Some(step.trim().parse().ok()?), total.parse().ok()?));
    }
    let start = text.find(PLAN_SHOWN_LEAD)?;
    let rest = &text[start + PLAN_SHOWN_LEAD.len()..];
    let total = rest
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    Some((None, total.parse().ok()?))
}

#[derive(Deserialize)]
struct RawResultRecord {
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(default)]
    timestamp: Option<String>,
    message: RawResultMessage,
}

#[derive(Deserialize)]
struct RawResultMessage {
    #[serde(default)]
    content: Vec<RawResultBlock>,
}

#[derive(Deserialize)]
struct RawResultBlock {
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default)]
    content: Option<Value>,
}

fn result_text(content: &Value) -> Option<&str> {
    match content {
        Value::String(text) => Some(text),
        Value::Array(blocks) => blocks
            .iter()
            .find_map(|block| block.get("text").and_then(Value::as_str)),
        _ => None,
    }
}

/// The step report in a tool result line, when it carries one. The tracker
/// accepts it only for a call it knows is an update_plan.
pub fn step_report(line: &str, subagent: bool) -> Option<PlanRecord> {
    let record = serde_json::from_str::<RawResultRecord>(line.trim()).ok()?;
    let block = record.message.content.first()?;
    let text = result_text(block.content.as_ref()?)?;
    let (step, total) = parse_step_report(text.get(..text.len().min(400))?)?;
    Some(PlanRecord {
        kind: PlanRecordKind::StepReport {
            tool_use_id: Arc::from(block.tool_use_id.as_deref()?),
            step,
            total,
        },
        stamp: Stamp {
            at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
            subagent: subagent || record.is_sidechain,
            ..Stamp::default()
        },
        seq: 0,
    })
}

#[derive(Deserialize)]
struct RawAttachmentRecord {
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    #[serde(default)]
    timestamp: Option<String>,
    attachment: RawPlanAttachment,
}

#[derive(Deserialize)]
struct RawPlanAttachment {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "planFilePath", default)]
    plan_file_path: Option<String>,
    #[serde(rename = "isSubAgent", default)]
    is_sub_agent: bool,
}

/// A `plan_mode`, `plan_mode_exit` or `plan_file_reference` attachment: the
/// session's plan file. Its `planContent` is skipped.
pub fn plan_attachment(line: &str, subagent: bool) -> Option<PlanRecord> {
    let record = serde_json::from_str::<RawAttachmentRecord>(line.trim()).ok()?;
    let attachment = record.attachment;
    if !matches!(
        attachment.kind.as_str(),
        "plan_mode" | "plan_mode_exit" | "plan_mode_reentry" | "plan_file_reference"
    ) || attachment.is_sub_agent
    {
        return None;
    }
    let path = attachment.plan_file_path?;
    let path = path.trim();
    if path.is_empty() || path.contains('\n') {
        return None;
    }
    Some(PlanRecord {
        kind: PlanRecordKind::Document {
            path: Arc::from(path),
        },
        stamp: Stamp {
            at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
            subagent: subagent || record.is_sidechain,
            ..Stamp::default()
        },
        seq: 0,
    })
}

#[derive(Deserialize)]
struct RawPrLink {
    #[serde(rename = "prNumber", default)]
    pr_number: Option<u64>,
    #[serde(rename = "prUrl", default)]
    pr_url: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

/// A `pr-link` record. Claude Code repeats it; the tracker keeps one per
/// number.
pub fn pr_link(line: &str, subagent: bool) -> Option<PlanRecord> {
    let record = serde_json::from_str::<RawPrLink>(line.trim()).ok()?;
    let url = record.pr_url?;
    if !url.starts_with("https://") || url.len() > 300 {
        return None;
    }
    Some(PlanRecord {
        kind: PlanRecordKind::PullRequest {
            number: u32::try_from(record.pr_number?).ok()?,
            url: Arc::from(url),
        },
        stamp: Stamp {
            at_ms: record.timestamp.as_deref().and_then(parse_timestamp_ms),
            subagent,
            ..Stamp::default()
        },
        seq: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn items_are_folded_scrubbed_and_capped() {
        let value = json!([
            {"content": "  Build   the column ", "status": "in_progress"},
            {"content": "Rotate token=abc123def", "status": "pending"},
            {"step": "Codex step", "status": "completed"},
            {"status": "pending"},
            {"content": "x".repeat(500), "status": "weird"}
        ]);
        let items = plan_items(&value);
        assert_eq!(items.len(), 4);
        assert_eq!(&*items[0].text, "Build the column");
        assert_eq!(items[0].status, ItemStatus::InProgress);
        assert_eq!(&*items[1].text, "Rotate token=••••");
        assert_eq!(items[2].status, ItemStatus::Completed);
        assert_eq!(items[3].status, ItemStatus::Pending);
        assert_eq!(items[3].text.chars().count(), STEP_TEXT_CHARS + 1);
    }

    #[test]
    fn update_plan_calls_become_replace_advance_and_mark() {
        let items = json!([{"content": "One", "status": "in_progress"}]);
        let replace = tool_records(
            "mcp__ccd_turn__update_plan",
            Some("t1"),
            &ToolFields {
                items: Some(&items),
                scope: Some("first_task"),
                ..ToolFields::default()
            },
        );
        assert!(matches!(
            &replace[..],
            [PlanRecordKind::Replace { items, scope: Some(scope), .. }]
                if items.len() == 1 && &**scope == "first_task"
        ));
        let advance = tool_records(
            "mcp__ccd_turn__update_plan",
            Some("t2"),
            &ToolFields {
                advance: true,
                ..ToolFields::default()
            },
        );
        assert!(matches!(&advance[..], [PlanRecordKind::Advance { .. }]));
        let done = json!([1, 2]);
        let start = json!(3);
        let mark = tool_records(
            "mcp__ccd_turn__update_plan",
            Some("t3"),
            &ToolFields {
                done: Some(&done),
                start: Some(&start),
                ..ToolFields::default()
            },
        );
        assert!(matches!(
            &mark[..],
            [PlanRecordKind::Mark { done, start: Some(3), .. }] if done == &[1, 2]
        ));
    }

    #[test]
    fn tool_details_name_what_a_call_works_on() {
        let bash = tool_records(
            "Bash",
            Some("b"),
            &ToolFields {
                command: Some("cargo test\n--release"),
                description: Some("Run the tests"),
                ..ToolFields::default()
            },
        );
        assert!(matches!(
            &bash[..],
            [PlanRecordKind::ToolDetail { detail, .. }] if &**detail == "Run the tests"
        ));
        let read = tool_records(
            "Read",
            Some("r"),
            &ToolFields {
                file_path: Some("C:\\repo\\desktop\\src\\atlas\\window.rs"),
                ..ToolFields::default()
            },
        );
        assert!(matches!(
            &read[..],
            [PlanRecordKind::ToolDetail { detail, .. }] if &**detail == "…/src/atlas/window.rs"
        ));
        assert!(tool_records("Read", None, &ToolFields::default()).is_empty());
    }

    #[test]
    fn exit_plan_mode_names_the_plan_file() {
        let records = tool_records(
            "ExitPlanMode",
            Some("x"),
            &ToolFields {
                plan_file_path: Some("C:\\Users\\me\\.claude\\plans\\a-b.md"),
                ..ToolFields::default()
            },
        );
        assert!(
            matches!(&records[0], PlanRecordKind::Document { path } if path.ends_with("a-b.md"))
        );
        assert!(matches!(
            &records[1],
            PlanRecordKind::ExitPlan { path: Some(_), .. }
        ));
    }

    #[test]
    fn step_reports_parse_both_shapes() {
        assert_eq!(
            parse_step_report("Plan updated: step 3 of 7 is in progress."),
            Some((Some(3), 7))
        );
        assert_eq!(parse_step_report("Plan shown (5 steps)."), Some((None, 5)));
        assert_eq!(parse_step_report("Plan updated."), None);
        let line = r#"{"type":"user","timestamp":"2026-11-20T04:00:00Z","message":{"role":"user","content":[{"tool_use_id":"toolu_9","type":"tool_result","content":"Plan updated: step 2 of 4 is in progress."}]}}"#;
        let report = step_report(line, false).unwrap();
        assert!(matches!(
            report.kind,
            PlanRecordKind::StepReport {
                step: Some(2),
                total: 4,
                ..
            }
        ));
    }

    #[test]
    fn plan_attachments_and_pr_links_are_read() {
        let line = r#"{"type":"attachment","timestamp":"2026-11-20T04:00:00Z","attachment":{"type":"plan_mode","reminderType":"full","isSubAgent":false,"planFilePath":"C:\\Users\\me\\.claude\\plans\\x.md","planExists":false}}"#;
        let record = plan_attachment(line, false).unwrap();
        assert!(
            matches!(record.kind, PlanRecordKind::Document { ref path } if path.ends_with("x.md"))
        );
        let other =
            r#"{"type":"attachment","attachment":{"type":"file","planFilePath":"C:\\x.md"}}"#;
        assert!(plan_attachment(other, false).is_none());
        let pr = r#"{"type":"pr-link","prNumber":186,"prUrl":"https://github.com/o/r/pull/186","prRepository":"o/r","timestamp":"2026-11-20T04:00:00Z"}"#;
        assert!(matches!(
            pr_link(pr, false).unwrap().kind,
            PlanRecordKind::PullRequest { number: 186, .. }
        ));
    }
}
