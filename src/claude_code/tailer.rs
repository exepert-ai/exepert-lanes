//! Background tailer that follows one Claude Code session transcript.
//!
//! The worker thread polls file lengths rather than registering a file
//! watcher: Claude Code only ever appends, a length check is cheap, and the
//! 150 ms cadence is well under the time an edit takes to animate. Like the
//! Codex runtime, the thread talks to the window through bounded channels and
//! is never joined; it exits when the window drops its receiver.

use super::sessions::{self, SessionSummary};
use crate::transcript::{self, RecordSource, SessionEvent};
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

pub const POLL_INTERVAL: Duration = Duration::from_millis(150);
const LATEST_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const SUBAGENT_SCAN_INTERVAL: Duration = Duration::from_secs(1);
/// Follow Latest jumps to another session only when that one was written this
/// recently and the followed one has been quiet this long, so two busy
/// sessions do not trade places on every poll.
const LATEST_SWITCH_WINDOW: Duration = Duration::from_secs(10);
pub const SESSION_LIST_LIMIT: usize = 20;
const READ_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// A single record larger than this is dropped rather than buffered.
const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;
const EVENT_CAPACITY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailCommand {
    FollowLatest,
    Follow(PathBuf),
    RefreshSessions,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailEvent {
    /// A different session is now tracked; a `Backfill` follows.
    SessionChanged(SessionSummary),
    /// Every renderable event already in the session, oldest first.
    Backfill(Vec<SessionEvent>),
    /// Events appended since the previous poll, oldest first.
    Live(Vec<SessionEvent>),
    Sessions(Vec<SessionSummary>),
    /// No session could be followed; the text explains why.
    Idle(String),
}

pub struct SessionTailer {
    commands: Sender<TailCommand>,
    events: Receiver<TailEvent>,
    thread: Option<JoinHandle<()>>,
}

impl SessionTailer {
    pub fn spawn(root: PathBuf, initial: TailCommand) -> io::Result<Self> {
        let (command_tx, command_rx) = unbounded();
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let _ = command_tx.send(initial);
        let thread = thread::Builder::new()
            .name("exepert-live-diff-tailer".to_owned())
            .spawn(move || {
                Worker {
                    root,
                    events: event_tx,
                    follow_latest: false,
                    current: None,
                    last_latest_check: Instant::now(),
                }
                .run(command_rx)
            })?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            thread: Some(thread),
        })
    }

    pub fn send(&self, command: TailCommand) {
        let _ = self.commands.send(command);
    }

    pub fn try_recv(&self) -> Option<TailEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for SessionTailer {
    fn drop(&mut self) {
        let _ = self.commands.send(TailCommand::Shutdown);
        // The worker notices the shutdown or the dropped receiver within one
        // poll; joining here would stall the UI thread on a slow disk.
        drop(self.thread.take());
    }
}

struct Worker {
    root: PathBuf,
    events: Sender<TailEvent>,
    follow_latest: bool,
    current: Option<TrackedSession>,
    last_latest_check: Instant,
}

impl Worker {
    fn run(mut self, commands: Receiver<TailCommand>) {
        loop {
            let alive = match commands.recv_timeout(POLL_INTERVAL) {
                Ok(TailCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(TailCommand::FollowLatest) => {
                    self.follow_latest = true;
                    self.follow_newest(true)
                }
                Ok(TailCommand::Follow(path)) => {
                    self.follow_latest = false;
                    self.follow(path)
                }
                Ok(TailCommand::RefreshSessions) => self.emit(TailEvent::Sessions(
                    sessions::list_sessions(&self.root, SESSION_LIST_LIMIT),
                )),
                Err(RecvTimeoutError::Timeout) => true,
            };
            if !alive || !self.poll() {
                return;
            }
        }
    }

    /// Send to the window; `false` once the window has gone away.
    fn emit(&self, event: TailEvent) -> bool {
        self.events.send(event).is_ok()
    }

    fn follow_newest(&mut self, force: bool) -> bool {
        self.last_latest_check = Instant::now();
        let Some((path, modified)) = sessions::session_files(&self.root).into_iter().next() else {
            return if self.current.is_none() {
                self.emit(TailEvent::Idle(format!(
                    "No Claude Code sessions under {}",
                    self.root.display()
                )))
            } else {
                true
            };
        };
        let Some(current) = self.current.as_ref() else {
            return self.follow(path);
        };
        if current.path == path {
            return true;
        }
        let current_age = current.last_modified().map(age);
        if should_switch(force, current_age, age(modified)) {
            self.follow(path)
        } else {
            true
        }
    }

    fn follow(&mut self, path: PathBuf) -> bool {
        let modified = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .unwrap_or_else(|_| SystemTime::now());
        let summary = sessions::summarize(&path, modified);
        let mut session = TrackedSession::new(path);
        let events = session.read_all();
        self.current = Some(session);
        self.emit(TailEvent::SessionChanged(summary)) && self.emit(TailEvent::Backfill(events))
    }

    fn poll(&mut self) -> bool {
        if self.follow_latest
            && self.last_latest_check.elapsed() >= LATEST_CHECK_INTERVAL
            && !self.follow_newest(false)
        {
            return false;
        }
        let Some(session) = self.current.as_mut() else {
            return true;
        };
        let events = session.read_new();
        events.is_empty() || self.emit(TailEvent::Live(events))
    }
}

fn age(modified: SystemTime) -> Duration {
    SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
}

/// Whether Follow Latest should leave the followed session (last written
/// `current_age` ago, `None` if unknown) for one written `newest_age` ago.
fn should_switch(force: bool, current_age: Option<Duration>, newest_age: Duration) -> bool {
    force
        || (newest_age <= LATEST_SWITCH_WINDOW
            && current_age.is_none_or(|age| age >= LATEST_SWITCH_WINDOW))
}

/// A session's transcript and its subagents', read as they grow. The PLAN
/// peek worker reads other sessions with it too.
pub struct TrackedSession {
    path: PathBuf,
    files: Vec<TrackedFile>,
    last_subagent_scan: Instant,
}

impl TrackedSession {
    /// The newest write to the session or any of its subagents.
    fn last_modified(&self) -> Option<SystemTime> {
        self.files
            .iter()
            .filter_map(|file| {
                fs::metadata(&file.path)
                    .and_then(|meta| meta.modified())
                    .ok()
            })
            .max()
    }

    pub fn new(path: PathBuf) -> Self {
        let mut files = vec![TrackedFile::new(path.clone(), false)];
        files.extend(
            sessions::subagent_files(&path)
                .into_iter()
                .map(|file| TrackedFile::new(file, true)),
        );
        Self {
            path,
            files,
            last_subagent_scan: Instant::now(),
        }
    }

    fn read_all(&mut self) -> Vec<SessionEvent> {
        let mut events = self
            .files
            .iter_mut()
            .flat_map(TrackedFile::read_new)
            .collect::<Vec<_>>();
        sort_by_time(&mut events);
        events
    }

    pub fn read_new(&mut self) -> Vec<SessionEvent> {
        if self.last_subagent_scan.elapsed() >= SUBAGENT_SCAN_INTERVAL {
            self.last_subagent_scan = Instant::now();
            for file in sessions::subagent_files(&self.path) {
                if !self.files.iter().any(|tracked| tracked.path == file) {
                    self.files.push(TrackedFile::new(file, true));
                }
            }
        }
        self.read_all()
    }
}

/// Main-session and subagent records interleave by time; titles carry none and
/// keep their place at the end.
fn sort_by_time(events: &mut [SessionEvent]) {
    events.sort_by_key(|event| event.at_ms().unwrap_or(i64::MAX));
}

pub(crate) struct TrackedFile {
    path: PathBuf,
    subagent: bool,
    offset: u64,
    /// Where the line being assembled in `pending` starts in the file.
    line_start: u64,
    pending: Vec<u8>,
    skipping_oversized: bool,
}

impl TrackedFile {
    pub(crate) fn new(path: PathBuf, subagent: bool) -> Self {
        Self {
            path,
            subagent,
            offset: 0,
            line_start: 0,
            pending: Vec::new(),
            skipping_oversized: false,
        }
    }

    /// Parse every complete line appended since the last call. A trailing
    /// partial line waits for its newline; a file that shrank is re-read.
    pub(crate) fn read_new(&mut self) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        let Ok(mut file) = fs::File::open(&self.path) else {
            return events;
        };
        let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
            return events;
        };
        if length < self.offset {
            self.offset = 0;
            self.line_start = 0;
            self.pending.clear();
            self.skipping_oversized = false;
        }
        if length == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return events;
        }
        let mut chunk = vec![0; READ_CHUNK_BYTES];
        while self.offset < length {
            let wanted = ((length - self.offset) as usize).min(READ_CHUNK_BYTES);
            let read = match file.read(&mut chunk[..wanted]) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let chunk_start = self.offset;
            self.offset += read as u64;
            self.consume(&chunk[..read], chunk_start, &mut events);
        }
        events
    }

    fn consume(&mut self, bytes: &[u8], chunk_start: u64, events: &mut Vec<SessionEvent>) {
        let mut rest = bytes;
        let mut consumed = 0u64;
        while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
            let (line, after) = rest.split_at(newline);
            rest = &after[1..];
            consumed += newline as u64 + 1;
            let line_start = std::mem::replace(&mut self.line_start, chunk_start + consumed);
            if self.skipping_oversized {
                self.skipping_oversized = false;
                continue;
            }
            if self.pending.is_empty() {
                self.parse(line, line_start, events);
            } else {
                self.pending.extend_from_slice(line);
                let complete = std::mem::take(&mut self.pending);
                self.parse(&complete, line_start, events);
            }
        }
        if self.skipping_oversized {
            return;
        }
        self.pending.extend_from_slice(rest);
        if self.pending.len() > MAX_PENDING_BYTES {
            self.pending = Vec::new();
            self.skipping_oversized = true;
        }
    }

    fn parse(&self, line: &[u8], line_start: u64, events: &mut Vec<SessionEvent>) {
        let len = line.len() as u64;
        let line = String::from_utf8_lossy(line);
        let first = events.len();
        transcript::parse_events(&line, self.subagent, events);
        for event in &mut events[first..] {
            match event {
                SessionEvent::Edit(edit) => {
                    if let Some(edit) = Arc::get_mut(edit) {
                        edit.source = Some(RecordSource {
                            path: self.path.clone(),
                            offset: line_start,
                            len,
                        });
                    }
                }
                // Plan changes replay in file order; see `PlanRecord::seq`.
                SessionEvent::Plan(record) => {
                    if let Some(record) = Arc::get_mut(record) {
                        record.seq = line_start;
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_code::sessions::tests::scratch_dir;
    use std::{io::Write, path::Path};

    const PROMPT: &str = r#"{"type":"user","message":{"role":"user","content":"first ask"},"timestamp":"2026-10-13T15:00:00Z","cwd":"C:\\repo"}"#;
    const EDIT: &str = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"t","type":"tool_result","content":"ok"}]},"timestamp":"2026-10-13T15:00:05Z","toolUseResult":{"filePath":"C:\\repo\\a.rs","structuredPatch":[{"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-a","+b"]}]},"cwd":"C:\\repo"}"#;
    const SUBAGENT_EDIT: &str = r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":[{"tool_use_id":"u","type":"tool_result","content":"ok"}]},"timestamp":"2026-10-13T15:00:02Z","toolUseResult":{"filePath":"C:\\repo\\b.rs","structuredPatch":[{"oldStart":1,"oldLines":0,"newStart":1,"newLines":1,"lines":["+c"]}]},"cwd":"C:\\repo"}"#;

    fn append(path: &Path, text: &str) {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open transcript");
        file.write_all(text.as_bytes()).expect("append");
    }

    #[test]
    fn split_lines_are_delivered_exactly_once() {
        let root = scratch_dir("tracked-file");
        let path = root.join("s.jsonl");
        append(&path, &format!("{PROMPT}\n"));
        let mut file = TrackedFile::new(path.clone(), false);
        assert_eq!(file.read_new().len(), 1);
        assert!(file.read_new().is_empty());

        let (head, tail) = EDIT.split_at(EDIT.len() / 2);
        append(&path, head);
        assert!(file.read_new().is_empty(), "a partial line waits");
        append(&path, &format!("{tail}\nnot json\n"));
        let events = file.read_new();
        // The edit, then the end of its tool call.
        assert_eq!(events.len(), 2);
        let SessionEvent::Edit(edit) = &events[0] else {
            panic!("expected an edit");
        };
        assert_eq!(edit.path, "C:\\repo\\a.rs");
        // The split record still points at its exact bytes in the file.
        let source = edit.source.as_ref().expect("edit source");
        assert_eq!(
            (source.offset, source.len),
            (PROMPT.len() as u64 + 1, EDIT.len() as u64)
        );
        let texts = transcript::read_source_texts(source).expect("record reads back");
        assert_eq!(texts.before, None, "this fixture carries no originalFile");
        assert!(file.read_new().is_empty());

        fs::write(&path, format!("{PROMPT}\n")).unwrap();
        assert_eq!(file.read_new().len(), 1, "a rewritten file is read again");
        let _ = fs::remove_dir_all(root);
    }

    fn next_event(tailer: &SessionTailer) -> TailEvent {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(event) = tailer.try_recv() {
                return event;
            }
            assert!(Instant::now() < deadline, "tailer produced no event");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn tailer_backfills_then_streams_main_and_subagent_records() {
        let root = scratch_dir("tailer");
        let project = root.join("C--repo");
        let subagents = project.join("s").join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        let session = project.join("s.jsonl");
        append(&session, &format!("{PROMPT}\n"));

        let tailer = SessionTailer::spawn(root.clone(), TailCommand::FollowLatest).unwrap();
        assert!(matches!(
            next_event(&tailer),
            TailEvent::SessionChanged(summary) if summary.id == "s" && summary.project_label == "repo"
        ));
        assert!(matches!(next_event(&tailer), TailEvent::Backfill(events) if events.len() == 1));

        append(
            &subagents.join("agent-1.jsonl"),
            &format!("{SUBAGENT_EDIT}\n"),
        );
        append(&session, &format!("{EDIT}\n"));
        let mut live = Vec::new();
        let edits = |events: &[SessionEvent]| {
            events
                .iter()
                .filter(|event| matches!(event, SessionEvent::Edit(_)))
                .count()
        };
        while edits(&live) < 2 {
            match next_event(&tailer) {
                TailEvent::Live(events) => live.extend(events),
                other => panic!("unexpected {other:?}"),
            }
        }
        let paths = live
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Edit(edit) => Some((edit.path.as_str(), edit.stamp.subagent)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&("C:\\repo\\a.rs", false)));
        assert!(paths.contains(&("C:\\repo\\b.rs", true)));

        tailer.send(TailCommand::RefreshSessions);
        assert!(matches!(next_event(&tailer), TailEvent::Sessions(list) if list.len() == 1));
        drop(tailer);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn follow_latest_waits_for_the_followed_session_to_go_quiet() {
        let seconds = Duration::from_secs;
        assert!(should_switch(true, Some(seconds(0)), seconds(600)));
        assert!(should_switch(false, Some(seconds(30)), seconds(1)));
        assert!(should_switch(false, None, seconds(1)));
        assert!(
            !should_switch(false, Some(seconds(2)), seconds(1)),
            "both busy: stay"
        );
        assert!(
            !should_switch(false, Some(seconds(30)), seconds(60)),
            "neither busy: stay"
        );
    }

    #[test]
    fn an_empty_projects_root_reports_idle() {
        let root = scratch_dir("idle");
        let tailer = SessionTailer::spawn(root.clone(), TailCommand::FollowLatest).unwrap();
        assert!(matches!(next_event(&tailer), TailEvent::Idle(_)));
        drop(tailer);
        let _ = fs::remove_dir_all(root);
    }
}
