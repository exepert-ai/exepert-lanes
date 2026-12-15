//! Discovery of Claude Code sessions under `~/.claude/projects`.
//!
//! Each project folder (the session's working directory, slugged) holds one
//! `<session-id>.jsonl` transcript per session. Subagent transcripts sit one
//! level deeper in `<session-id>/subagents/` and are not sessions of their own.

use crate::transcript::{self, SessionEvent};
use serde::Deserialize;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

/// How much of a transcript is read to label it in the session picker.
const SUMMARY_SCAN_BYTES: u64 = 512 * 1024;
const TAIL_SCAN_BYTES: u64 = 64 * 1024;
const MAX_TITLE_CHARS: usize = 72;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub modified: SystemTime,
    pub title: Option<String>,
    pub project_label: String,
    pub cwd: Option<String>,
}

#[derive(Deserialize)]
struct CwdRecord {
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct CustomTitleFile {
    #[serde(rename = "customTitle", default)]
    custom_title: Option<String>,
}

/// `~/.claude`: Claude Code's own plans, memory, settings and transcripts.
pub fn claude_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home));
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| PathBuf::from(home).join(".claude"))
}

pub fn projects_root() -> Option<PathBuf> {
    claude_home().map(|home| home.join("projects"))
}

/// Top-level session transcripts, newest first.
pub fn session_files(root: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(projects) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut files = projects
        .flatten()
        .filter(|project| project.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|project| fs::read_dir(project.path()).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            metadata
                .is_file()
                .then(|| Some((entry.path(), metadata.modified().ok()?)))
                .flatten()
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    files
}

pub fn list_sessions(root: &Path, limit: usize) -> Vec<SessionSummary> {
    session_files(root)
        .into_iter()
        .take(limit)
        .map(|(path, modified)| summarize(&path, modified))
        .collect()
}

/// Subagent transcripts that belong to `session`.
pub fn subagent_files(session: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(stem)) = (session.parent(), session.file_stem()) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent.join(stem).join("subagents")) else {
        return Vec::new();
    };
    let mut files = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

/// Label a transcript from its first records: working directory, the last
/// custom title in the scanned prefix (or the sidecar `custom-title.json`),
/// else the first prompt.
pub fn summarize(path: &Path, modified: SystemTime) -> SessionSummary {
    let id = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slug = path
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut cwd = None;
    let mut record_title = None;
    let mut first_prompt = None;
    if let Ok(file) = fs::File::open(path) {
        let reader = BufReader::new(file.take(SUMMARY_SCAN_BYTES));
        for line in reader.split(b'\n').map_while(Result::ok) {
            let Ok(line) = std::str::from_utf8(&line) else {
                continue;
            };
            if cwd.is_none() && line.contains("\"cwd\":") {
                cwd = serde_json::from_str::<CwdRecord>(line)
                    .ok()
                    .and_then(|record| record.cwd)
                    .filter(|cwd| !cwd.is_empty());
            }
            match transcript::parse_line(line, false) {
                Some(SessionEvent::Title(title)) => record_title = Some(title),
                Some(SessionEvent::Prompt(prompt)) if first_prompt.is_none() => {
                    first_prompt = Some(prompt.text)
                }
                _ => {}
            }
        }
    }
    // A pasted image or long first prompt can fill the scanned prefix with one
    // incomplete line; every recent record carries the cwd too.
    if cwd.is_none() {
        cwd = tail_cwd(path);
    }
    let sidecar_title = path
        .parent()
        .map(|parent| parent.join(&id).join("custom-title.json"))
        .and_then(|sidecar| fs::read(sidecar).ok())
        .and_then(|bytes| serde_json::from_slice::<CustomTitleFile>(&bytes).ok())
        .and_then(|file| file.custom_title)
        .filter(|title| !title.trim().is_empty());
    let title = record_title
        .or(sidecar_title)
        .or(first_prompt)
        .map(|title| shorten(title.trim(), MAX_TITLE_CHARS));
    let project_label = cwd.as_deref().map(project_label).unwrap_or(slug);
    SessionSummary {
        id,
        path: path.to_path_buf(),
        modified,
        title,
        project_label,
        cwd,
    }
}

#[derive(Deserialize)]
struct BranchRecord {
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
}

/// The newest `cwd` among the complete lines in the last part of a transcript.
fn tail_cwd(path: &Path) -> Option<String> {
    let complete = tail_lines(path)?;
    complete
        .split(|byte| *byte == b'\n')
        .rev()
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter(|line| line.contains("\"cwd\":"))
        .find_map(|line| serde_json::from_str::<CwdRecord>(line).ok()?.cwd)
        .filter(|cwd| !cwd.is_empty())
}

/// The newest `gitBranch` among the complete lines in the last part of a
/// transcript: the branch the session works on now.
pub fn tail_branch(path: &Path) -> Option<String> {
    let complete = tail_lines(path)?;
    complete
        .split(|byte| *byte == b'\n')
        .rev()
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter(|line| line.contains("\"gitBranch\":"))
        .find_map(|line| serde_json::from_str::<BranchRecord>(line).ok()?.git_branch)
        .filter(|branch| !branch.is_empty())
}

/// The complete lines in the last [`TAIL_SCAN_BYTES`] of a transcript.
fn tail_lines(path: &Path) -> Option<Vec<u8>> {
    let mut file = fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(TAIL_SCAN_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    if start == 0 {
        Some(tail)
    } else {
        // The first line is cut off at `start`.
        let cut = tail.iter().position(|byte| *byte == b'\n')? + 1;
        Some(tail.split_off(cut))
    }
}

/// `web-main` for a plain checkout; `notes-app / desktop-live-diff` for a
/// worktree under `<repo>/.claude/worktrees/<name>`.
pub fn project_label(cwd: &str) -> String {
    let parts = cwd
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    match parts.as_slice() {
        [.., repo, ".claude", "worktrees", name] => format!("{repo} / {name}"),
        [.., last] => (*last).to_owned(),
        [] => cwd.to_owned(),
    }
}

fn shorten(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut short = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        short.push('…');
    }
    short
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    pub(crate) fn scratch_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "exepert-live-diff-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn set_modified(path: &Path, seconds: u64) {
        let file = fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime");
        file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .expect("set mtime");
    }

    #[test]
    fn sessions_are_listed_newest_first_with_labels() {
        let root = scratch_dir("sessions");
        let web = root.join("C--work-acme-web-main");
        let worktree = root.join("C--repo--claude-worktrees-glow");
        fs::create_dir_all(web.join("old").join("subagents")).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            web.join("old.jsonl"),
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"build the leaderboard"},"cwd":"C:\\work\\acme\\web-main"}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(
            web.join("old").join("subagents").join("agent-1.jsonl"),
            "{}\n",
        )
        .unwrap();
        fs::write(
            web.join("old").join("subagents").join("agent-1.meta.json"),
            "{}",
        )
        .unwrap();
        fs::write(
            worktree.join("new.jsonl"),
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"glow"},"cwd":"C:\\repo\\.claude\\worktrees\\glow"}"#,
                "\n",
                r#"{"type":"custom-title","customTitle":"Glow pass"}"#,
                "\n",
            ),
        )
        .unwrap();
        set_modified(&web.join("old.jsonl"), 1_000);
        set_modified(&worktree.join("new.jsonl"), 2_000);

        let sessions = list_sessions(&root, 10);
        assert_eq!(sessions.len(), 2, "subagent files are not sessions");
        assert_eq!(sessions[0].id, "new");
        assert_eq!(sessions[0].project_label, "repo / glow");
        assert_eq!(sessions[0].title.as_deref(), Some("Glow pass"));
        assert_eq!(sessions[1].project_label, "web-main");
        assert_eq!(sessions[1].title.as_deref(), Some("build the leaderboard"));
        assert_eq!(
            subagent_files(&web.join("old.jsonl")),
            vec![web.join("old").join("subagents").join("agent-1.jsonl")]
        );
        assert!(list_sessions(&root.join("missing"), 10).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sidecar_titles_and_slug_fallbacks_label_sessions() {
        let root = scratch_dir("sidecar");
        let project = root.join("C--somewhere");
        fs::create_dir_all(project.join("abc")).unwrap();
        fs::write(project.join("abc.jsonl"), "{\"type\":\"summary\"}\n").unwrap();
        fs::write(
            project.join("abc").join("custom-title.json"),
            r#"{"customTitle":"Renamed in the app"}"#,
        )
        .unwrap();
        let summary = summarize(&project.join("abc.jsonl"), SystemTime::now());
        assert_eq!(summary.title.as_deref(), Some("Renamed in the app"));
        assert_eq!(summary.project_label, "C--somewhere");
        assert_eq!(summary.cwd, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_oversized_opening_record_falls_back_to_the_tail_for_the_cwd() {
        let root = scratch_dir("tail-cwd");
        let project = root.join("C--work-notes-app");
        fs::create_dir_all(&project).unwrap();
        let huge = format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{}\"}},\"cwd\":\"C:\\\\early\"}}\n",
            "x".repeat(SUMMARY_SCAN_BYTES as usize + 10)
        );
        let tail = "{\"type\":\"assistant\",\"cwd\":\"C:\\\\work\\\\notes-app\"}\n";
        fs::write(project.join("big.jsonl"), format!("{huge}{tail}")).unwrap();
        let summary = summarize(&project.join("big.jsonl"), SystemTime::now());
        assert_eq!(summary.cwd.as_deref(), Some("C:\\work\\notes-app"));
        assert_eq!(summary.project_label, "notes-app");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn project_labels_name_worktrees() {
        assert_eq!(project_label("C:\\work\\acme\\web-main"), "web-main");
        assert_eq!(
            project_label("C:\\work\\notes-app\\.claude\\worktrees\\desktop-live-diff"),
            "notes-app / desktop-live-diff"
        );
        assert_eq!(project_label("/home/me/app/"), "app");
    }
}
