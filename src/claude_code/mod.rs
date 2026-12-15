//! Claude Code: transcripts under `~/.claude/projects/<project>/<session>.jsonl`
//! (or `$CLAUDE_CONFIG_DIR/projects`), appended to as the session runs.

pub mod plan;
pub mod sessions;
pub mod tailer;
