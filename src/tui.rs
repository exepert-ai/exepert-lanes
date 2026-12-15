//! `exepert-lanes top`: a live terminal dashboard of every agent session.
//!
//! [`draw`] paints one frame from a [`Dashboard`], so the same code draws
//! the live screen ([`run`]) and the README pictures (a test backend).

use crate::{
    dashboard::{Dashboard, FeedKind, LaneView},
    lanes::{LaneCommand, LanesWorker},
    plan::{AgentKind, Status},
    transcript::ActivityKind,
};
use ratatui::{
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Cell, Paragraph, Row, Table, TableState},
    Frame,
};
use std::{
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The dashboard's palette.
pub mod colors {
    use ratatui::style::Color;
    pub const CLAUDE: Color = Color::Rgb(0xD9, 0x77, 0x57);
    pub const CODEX: Color = Color::Rgb(0x10, 0xA3, 0x7F);
    pub const ILMU: Color = Color::Rgb(0x4F, 0x8C, 0xF7);
    pub const TEXT: Color = Color::Rgb(0xE6, 0xE6, 0xE6);
    pub const DIM: Color = Color::Rgb(0x8A, 0x8F, 0x98);
    pub const FAINT: Color = Color::Rgb(0x4A, 0x4F, 0x58);
    pub const ACCENT: Color = Color::Rgb(0xC8, 0xF0, 0x00);
    pub const WARN: Color = Color::Rgb(0xF5, 0xB7, 0x31);
    pub const GOOD: Color = Color::Rgb(0x4A, 0xDE, 0x80);
    pub const BAD: Color = Color::Rgb(0xF8, 0x71, 0x71);
    pub const ADDED: Color = Color::Rgb(0x4A, 0xDE, 0x80);
    pub const REMOVED: Color = Color::Rgb(0xF8, 0x71, 0x71);
    pub const SELECTED: Color = Color::Rgb(0x26, 0x2A, 0x33);
}

/// What the viewer has chosen.
#[derive(Debug, Default)]
pub struct Ui {
    /// The selected session, by its place in the shown list.
    pub selected: usize,
    /// Show only one agent's sessions.
    pub agent: Option<AgentKind>,
    /// The feed takes most of the screen.
    pub expanded: bool,
    table: TableState,
}

impl Ui {
    /// The next agent filter: all, Claude Code, Codex, ILMUcode, all.
    pub fn cycle_agent(&mut self) {
        self.agent = match self.agent {
            None => Some(AgentKind::Claude),
            Some(AgentKind::Claude) => Some(AgentKind::Codex),
            Some(AgentKind::Codex) => Some(AgentKind::Ilmu),
            Some(AgentKind::Ilmu) => None,
        };
        self.selected = 0;
    }
}

/// Follow every live session until `q`, Esc or Ctrl+C.
pub fn run() -> io::Result<()> {
    let worker = LanesWorker::spawn()?;
    worker.send(LaneCommand::Active(true));
    let mut terminal = ratatui::init();
    let mut dashboard = Dashboard::default();
    let mut ui = Ui::default();
    let result = loop {
        for report in worker.try_iter() {
            dashboard.apply(report);
        }
        let now = now_ms();
        if let Err(error) = terminal.draw(|frame| draw(frame, &dashboard, &mut ui, now)) {
            break Err(error);
        }
        match event::poll(Duration::from_millis(120)) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => break Err(error),
        }
        let key = match event::read() {
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => key,
            Ok(_) => continue,
            Err(error) => break Err(error),
        };
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break Ok(()),
            KeyCode::Up | KeyCode::Char('k') => ui.selected = ui.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => ui.selected = ui.selected.saturating_add(1),
            KeyCode::Char('a') => ui.cycle_agent(),
            KeyCode::Enter => ui.expanded = !ui.expanded,
            _ => {}
        }
    };
    ratatui::restore();
    result
}

/// The sessions shown, most urgent first: waiting on you, working, paused,
/// done, idle; then the most recently active.
pub fn shown<'a>(dashboard: &'a Dashboard, ui: &Ui, now_ms: i64) -> Vec<&'a LaneView> {
    let mut lanes = dashboard
        .lanes()
        .iter()
        .filter(|lane| ui.agent.is_none_or(|agent| lane.agent() == agent))
        .collect::<Vec<_>>();
    lanes.sort_by_key(|lane| {
        let rank = match lane.status(now_ms) {
            Status::WaitingOnYou => 0,
            Status::Working => 1,
            Status::Paused => 2,
            Status::Done => 3,
            Status::Idle | Status::Empty => 4,
        };
        (rank, std::cmp::Reverse(lane.last_event_ms.unwrap_or(0)))
    });
    lanes
}

/// Paint one frame.
pub fn draw(frame: &mut Frame, dashboard: &Dashboard, ui: &mut Ui, now_ms: i64) {
    let lanes = shown(dashboard, ui, now_ms);
    ui.selected = ui.selected.min(lanes.len().saturating_sub(1));
    let area = frame.area();
    let table_height = (lanes.len() as u16 + 3).clamp(5, area.height / 2 + 2);
    let [header, table_area, feed_area, footer] = if ui.expanded {
        Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(0),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .areas(area)
    } else {
        Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(table_height),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .areas(area)
    };
    draw_header(frame, header, dashboard, &lanes, now_ms);
    if lanes.is_empty() {
        let message = Paragraph::new(vec![
            Line::from(""),
            Line::styled("Waiting for agent sessions…", Style::new().fg(colors::TEXT)),
            Line::styled(
                "Start Claude Code, Codex or ILMUcode: every session written in the last minute shows up here.",
                Style::new().fg(colors::DIM),
            ),
        ])
        .alignment(Alignment::Center)
        .block(panel(" Sessions "));
        frame.render_widget(message, table_area.union(feed_area));
    } else {
        if !ui.expanded {
            draw_table(frame, table_area, &lanes, ui, now_ms);
        }
        draw_feed(frame, feed_area, lanes[ui.selected], now_ms);
    }
    draw_footer(frame, footer, ui);
}

fn draw_header(
    frame: &mut Frame,
    area: Rect,
    dashboard: &Dashboard,
    lanes: &[&LaneView],
    now_ms: i64,
) {
    let (input, output) = dashboard.tokens();
    let edits = dashboard.lanes().iter().map(|lane| lane.edits).sum::<u64>();
    let waiting = lanes
        .iter()
        .filter(|lane| lane.status(now_ms) == Status::WaitingOnYou)
        .count();
    let mut spans = vec![
        Span::styled(
            " exepert-lanes ",
            Style::new()
                .fg(Color::Black)
                .bg(colors::ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!("{} live", dashboard.lanes().len()),
            Style::new().fg(colors::TEXT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ·  ", Style::new().fg(colors::FAINT)),
        Span::styled(
            format!("{} in", compact(input)),
            Style::new().fg(colors::DIM),
        ),
        Span::styled(" / ", Style::new().fg(colors::FAINT)),
        Span::styled(
            format!("{} out", compact(output)),
            Style::new().fg(colors::DIM),
        ),
        Span::styled("  ·  ", Style::new().fg(colors::FAINT)),
        Span::styled(format!("{edits} edits"), Style::new().fg(colors::DIM)),
    ];
    if waiting > 0 {
        spans.push(Span::styled("  ·  ", Style::new().fg(colors::FAINT)));
        spans.push(Span::styled(
            format!("◆ {waiting} waiting on you"),
            Style::new().fg(colors::WARN).add_modifier(Modifier::BOLD),
        ));
    }
    frame.render_widget(Line::from(spans), area);
}

fn draw_table(frame: &mut Frame, area: Rect, lanes: &[&LaneView], ui: &mut Ui, now_ms: i64) {
    let head = Style::new().fg(colors::DIM).add_modifier(Modifier::BOLD);
    let header = Row::new(
        [
            "AGENT",
            "STATE",
            "PROJECT · BRANCH",
            "SESSION",
            "STEP",
            "TOKENS",
            "EDITS",
            "LAST",
        ]
        .map(|title| Cell::from(title).style(head)),
    );
    let rows = lanes.iter().map(|lane| {
        let project = lane.meta.project.as_deref().unwrap_or("-");
        let place = match lane.branch() {
            Some(branch) => Line::from(vec![
                Span::styled(project.to_owned(), Style::new().fg(colors::TEXT)),
                Span::styled(format!(" · {branch}"), Style::new().fg(colors::DIM)),
            ]),
            None => Line::styled(project.to_owned(), Style::new().fg(colors::TEXT)),
        };
        let step = match (lane.step(), lane.progress()) {
            (Some((number, total, text)), _) => Line::from(vec![
                Span::styled(
                    format!("{number}/{total} "),
                    Style::new().fg(colors::ACCENT),
                ),
                Span::styled(text.to_string(), Style::new().fg(colors::TEXT)),
            ]),
            (None, Some((done, total))) if done == total => {
                Line::styled(format!("✓ {total}/{total}"), Style::new().fg(colors::GOOD))
            }
            (None, Some((done, total))) => {
                Line::styled(format!("{done}/{total}"), Style::new().fg(colors::DIM))
            }
            (None, None) => Line::styled("—", Style::new().fg(colors::FAINT)),
        };
        let edits = Line::from(vec![
            Span::styled(
                format!("+{}", lane.lines_added),
                Style::new().fg(colors::ADDED),
            ),
            Span::raw(" "),
            Span::styled(
                format!("-{}", lane.lines_removed),
                Style::new().fg(colors::REMOVED),
            ),
        ]);
        Row::new(vec![
            Cell::from(agent_badge(lane.agent())),
            Cell::from(state_line(lane, now_ms)),
            Cell::from(place),
            Cell::from(Line::styled(lane.label(), Style::new().fg(colors::TEXT))),
            Cell::from(step),
            Cell::from(if lane.input_tokens + lane.output_tokens == 0 {
                Line::styled("—", Style::new().fg(colors::FAINT))
            } else {
                Line::styled(
                    format!(
                        "{}/{}",
                        compact(lane.input_tokens),
                        compact(lane.output_tokens)
                    ),
                    Style::new().fg(colors::DIM),
                )
            }),
            Cell::from(if lane.lines_added + lane.lines_removed == 0 {
                Line::styled("—", Style::new().fg(colors::FAINT))
            } else {
                edits
            }),
            Cell::from(Line::styled(
                ago(lane.last_event_ms, now_ms),
                Style::new().fg(colors::DIM),
            )),
        ])
    });
    let table = Table::new(
        rows,
        [
            Constraint::Length(13),
            Constraint::Length(14),
            Constraint::Fill(2),
            Constraint::Fill(3),
            Constraint::Fill(3),
            Constraint::Length(13),
            Constraint::Length(11),
            Constraint::Length(5),
        ],
    )
    .header(header)
    .column_spacing(1)
    .row_highlight_style(Style::new().bg(colors::SELECTED))
    .highlight_symbol("▌")
    .block(panel(" Sessions "));
    ui.table.select(Some(ui.selected));
    frame.render_stateful_widget(table, area, &mut ui.table);
}

fn draw_feed(frame: &mut Frame, area: Rect, lane: &LaneView, now_ms: i64) {
    let capacity = area.height.saturating_sub(2) as usize;
    let lines = lane
        .feed
        .iter()
        .rev()
        .take(capacity)
        .rev()
        .map(|item| {
            let (glyph, color) = match item.kind {
                FeedKind::Prompt => ("›", colors::ACCENT),
                FeedKind::Edit => ("±", colors::GOOD),
                FeedKind::Command => ("$", colors::WARN),
                FeedKind::Plan => ("≡", colors::ILMU),
                FeedKind::Task => ("•", colors::DIM),
                FeedKind::Signal => ("!", colors::WARN),
                FeedKind::Error => ("×", colors::BAD),
            };
            let text_style = match item.kind {
                FeedKind::Prompt => Style::new().fg(colors::TEXT).add_modifier(Modifier::BOLD),
                _ => Style::new().fg(colors::TEXT),
            };
            Line::from(vec![
                Span::styled(
                    format!("{:>4} ", ago(item.at_ms, now_ms)),
                    Style::new().fg(colors::FAINT),
                ),
                Span::styled(format!("{glyph} "), Style::new().fg(color)),
                Span::styled(item.text.clone(), text_style),
            ])
        })
        .collect::<Vec<_>>();
    let mut title = vec![
        Span::raw(" "),
        Span::styled(
            lane.meta.project.as_deref().unwrap_or("-").to_owned(),
            Style::new().fg(colors::TEXT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" · {} ", lane.label()),
            Style::new().fg(colors::DIM),
        ),
    ];
    if let Some(model) = &lane.model {
        title.push(Span::styled(
            format!("· {model} "),
            Style::new().fg(colors::FAINT),
        ));
    }
    let mut block = panel("").title(Line::from(title));
    if let Some((done, total)) = lane.progress() {
        block = block.title_top(
            Line::from(vec![
                Span::styled(" plan ", Style::new().fg(colors::DIM)),
                Span::styled(meter(done, total), Style::new().fg(colors::ACCENT)),
                Span::styled(format!(" {done}/{total} "), Style::new().fg(colors::DIM)),
            ])
            .alignment(Alignment::Right),
        );
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_footer(frame: &mut Frame, area: Rect, ui: &Ui) {
    let key = Style::new().fg(colors::TEXT).add_modifier(Modifier::BOLD);
    let dim = Style::new().fg(colors::DIM);
    let filter = match ui.agent {
        None => "all agents",
        Some(agent) => agent_name(agent),
    };
    frame.render_widget(
        Line::from(vec![
            Span::styled(" ↑↓", key),
            Span::styled(" select   ", dim),
            Span::styled("enter", key),
            Span::styled(
                if ui.expanded {
                    " sessions   "
                } else {
                    " expand feed   "
                },
                dim,
            ),
            Span::styled("a", key),
            Span::styled(format!(" {filter}   "), dim),
            Span::styled("q", key),
            Span::styled(" quit", dim),
        ]),
        area,
    );
}

fn panel(title: &str) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(colors::FAINT))
        .title(Span::styled(title, Style::new().fg(colors::DIM)))
}

fn agent_badge(agent: AgentKind) -> Line<'static> {
    let color = agent_color(agent);
    Line::from(vec![
        Span::styled("● ", Style::new().fg(color)),
        Span::styled(
            agent_name(agent),
            Style::new().fg(color).add_modifier(Modifier::BOLD),
        ),
    ])
}

/// "Claude Code", "Codex" or "ILMUcode".
pub fn agent_name(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude Code",
        AgentKind::Codex => "Codex",
        AgentKind::Ilmu => "ILMUcode",
    }
}

pub fn agent_color(agent: AgentKind) -> Color {
    match agent {
        AgentKind::Claude => colors::CLAUDE,
        AgentKind::Codex => colors::CODEX,
        AgentKind::Ilmu => colors::ILMU,
    }
}

fn state_line(lane: &LaneView, now_ms: i64) -> Line<'static> {
    match lane.status(now_ms) {
        Status::WaitingOnYou => Line::styled(
            "◆ needs you",
            Style::new().fg(colors::WARN).add_modifier(Modifier::BOLD),
        ),
        Status::Working => {
            let spinner = SPINNER[(now_ms / 100).rem_euclid(SPINNER.len() as i64) as usize];
            let (word, color) = activity_word(lane.activity);
            Line::from(vec![
                Span::styled(format!("{spinner} "), Style::new().fg(color)),
                Span::styled(word, Style::new().fg(color)),
            ])
        }
        Status::Paused => Line::styled("‖ paused", Style::new().fg(colors::DIM)),
        Status::Done => Line::styled("✓ done", Style::new().fg(colors::GOOD)),
        Status::Idle | Status::Empty => Line::styled("· idle", Style::new().fg(colors::FAINT)),
    }
}

fn activity_word(activity: Option<ActivityKind>) -> (&'static str, Color) {
    match activity {
        Some(ActivityKind::Thinking) => ("thinking", colors::ILMU),
        Some(ActivityKind::Responding) => ("writing", colors::TEXT),
        Some(ActivityKind::Planning) => ("planning", colors::ACCENT),
        Some(ActivityKind::Reading) => ("reading", colors::DIM),
        Some(ActivityKind::Researching) => ("researching", colors::DIM),
        Some(ActivityKind::Editing) => ("editing", colors::GOOD),
        Some(ActivityKind::Running) => ("running", colors::WARN),
        Some(ActivityKind::Delegating) => ("delegating", colors::CLAUDE),
        Some(ActivityKind::Tool) => ("using a tool", colors::DIM),
        Some(ActivityKind::Error) => ("hit an error", colors::BAD),
        Some(ActivityKind::Compacted) => ("compacting", colors::DIM),
        None => ("working", colors::TEXT),
    }
}

fn meter(done: usize, total: usize) -> String {
    let width = total.min(10);
    let filled = (done * width).checked_div(total).unwrap_or(0);
    format!("{}{}", "▰".repeat(filled), "▱".repeat(width - filled))
}

/// 950, 1.2k, 3.4M.
pub fn compact(value: u64) -> String {
    match value {
        0..=999 => value.to_string(),
        1_000..=999_999 => format!("{:.1}k", value as f64 / 1_000.0),
        _ => format!("{:.1}M", value as f64 / 1_000_000.0),
    }
}

/// 5s, 3m, 2h, 4d.
pub fn ago(at_ms: Option<i64>, now_ms: i64) -> String {
    let Some(at) = at_ms else {
        return "—".to_owned();
    };
    let seconds = (now_ms - at).max(0) / 1_000;
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        lanes::{LaneKey, LaneMeta, LaneReport},
        transcript::parse_events,
    };
    use ratatui::{backend::TestBackend, Terminal};
    use std::{path::PathBuf, sync::Arc};

    #[test]
    fn numbers_and_ages_read_short() {
        assert_eq!(compact(950), "950");
        assert_eq!(compact(1_250), "1.2k");
        assert_eq!(compact(3_400_000), "3.4M");
        assert_eq!(ago(Some(0), 5_000), "5s");
        assert_eq!(ago(Some(0), 180_000), "3m");
        assert_eq!(ago(None, 0), "—");
        assert_eq!(meter(3, 5), "▰▰▰▱▱");
    }

    #[test]
    fn a_frame_shows_each_session_and_the_selected_feed() {
        let mut out = Vec::new();
        for line in include_str!("../tests/fixtures/claude-plan-tracker.jsonl").lines() {
            parse_events(line, false, &mut out);
        }
        let mut dashboard = Dashboard::default();
        dashboard.apply(LaneReport::Born {
            key: LaneKey::Claude(PathBuf::from("/p/s.jsonl")),
            meta: LaneMeta {
                project: Some(Arc::from("acme-web")),
                ..LaneMeta::default()
            },
            events: out,
        });
        dashboard.apply(LaneReport::Born {
            key: LaneKey::Ilmu(Arc::from("sess_1")),
            meta: LaneMeta {
                project: Some(Arc::from("handbook")),
                title: Some(Arc::from("Add search")),
                ..LaneMeta::default()
            },
            events: Vec::new(),
        });
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        let mut ui = Ui::default();
        terminal
            .draw(|frame| draw(frame, &dashboard, &mut ui, 1_795_150_900_000))
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for text in [
            "exepert-lanes",
            "2 live",
            "Claude Code",
            "ILMUcode",
            "acme-web",
            "handbook",
            "Add search",
        ] {
            assert!(screen.contains(text), "{text} missing");
        }
        ui.cycle_agent();
        terminal
            .draw(|frame| draw(frame, &dashboard, &mut ui, 1_795_150_900_000))
            .unwrap();
        let filtered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            !filtered.contains("handbook"),
            "the Claude filter hides ILMUcode"
        );
    }
}
