//! What an agent keeps in its credential, certificate and settings files
//! never reaches an event or the JSON output.
//!
//! The test builds a fake home for every supported agent: one live session
//! each, plus a trap file at every place the agent keeps secrets. Each trap
//! holds the same marker. Every session is then discovered, opened and read
//! the way `exepert-lanes watch --history --diffs` does, and the marker must
//! not appear anywhere in what comes out.
//!
//! Adding an adapter? Add your agent's fake home and its secret files here.

use exepert_lanes::{
    json,
    lanes::{self, Discovery, LaneKey},
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MARKER: &str = "trap-6f1c0d9e-this-must-never-be-read";

const CLAUDE_TRAPS: &[&str] = &[".credentials.json", "settings.json", "settings.local.json"];
const CODEX_TRAPS: &[&str] = &["auth.json", "config.toml"];
const ILMUCODE_TRAPS: &[&str] = &[
    "v2/credentials.json",
    "credential-secret.bin",
    "certs/client.pem",
    "v2/config.json",
    "setting.json",
    "cli/rollout/model-io-0001.jsonl",
];

#[test]
fn secrets_in_agent_homes_never_reach_the_output() {
    let root = std::env::temp_dir().join(format!("exepert-lanes-traps-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);

    // Claude Code: a transcript under projects/<project>/.
    let claude = root.join("claude");
    let project = claude.join("projects").join("C--repo");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("0b1d5a3e-2c4f-4a7e-9d10-5e8f7a6b3c21.jsonl"),
        include_str!("fixtures/claude-plan-tracker.jsonl"),
    )
    .unwrap();
    traps(&claude, CLAUDE_TRAPS);

    // Codex: a rollout under sessions/<year>/<month>/<day>/.
    let codex = root.join("codex");
    let day = codex.join("sessions").join("2026").join("11").join("20");
    fs::create_dir_all(&day).unwrap();
    fs::write(
        day.join("rollout-2026-11-20T05-00-00-01a1f3c9-9d4f-78a1-bff0-42df78d44952.jsonl"),
        include_str!("fixtures/codex-plan-rollout.jsonl"),
    )
    .unwrap();
    traps(&codex, CODEX_TRAPS);

    // ILMUcode: its SQLite store with one session.
    let ilmu = root.join("ilmucode");
    ilmucode_database(&ilmu);
    traps(&ilmu, ILMUCODE_TRAPS);

    // Nothing may fall back to the real home folders.
    std::env::set_var("USERPROFILE", &root);
    std::env::set_var("HOME", &root);
    std::env::set_var("CLAUDE_CONFIG_DIR", &claude);
    std::env::set_var("CODEX_HOME", &codex);
    std::env::set_var(exepert_lanes::ilmucode::ILMU_HOME_ENV, &ilmu);

    let mut discovery = Discovery::default();
    let found = lanes::discover(&mut discovery, Duration::from_secs(3600));
    let agents = found
        .iter()
        .map(|(key, _)| json::agent_name(key))
        .collect::<Vec<_>>();
    for agent in ["claude-code", "codex", "ilmucode"] {
        assert!(agents.contains(&agent), "{agent} not found in {agents:?}");
    }

    let mut events_seen = 0;
    for (key, modified) in &found {
        let (mut tail, meta, events) = lanes::open(key, *modified).expect("the session opens");
        let more = tail.read();
        let mut output = vec![Value::Object(json::meta(&meta))];
        for event in events.iter().chain(&more) {
            let mut object = json::event(event, json::Options { diffs: true });
            object.extend(json::lane(key));
            output.push(Value::Object(object));
            // The typed events too, not only their JSON.
            assert!(!format!("{event:?}").contains(MARKER), "{key:?}: {event:?}");
        }
        events_seen += events.len() + more.len();
        for value in output {
            let text = value.to_string();
            assert!(!text.contains(MARKER), "{}: {text}", describe(key));
        }
    }
    assert!(events_seen > 0, "the sessions were read");

    let _ = fs::remove_dir_all(&root);
}

fn traps(home: &Path, files: &[&str]) {
    for file in files {
        let path = home.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("{{\"token\":\"{MARKER}\"}}\n")).unwrap();
    }
}

fn describe(key: &LaneKey) -> String {
    format!("{} {:?}", json::agent_name(key), key)
}

/// An ILMUcode store with its own schema (the columns read) and one
/// session: a prompt and a shell command, written a moment ago.
fn ilmucode_database(home: &Path) -> PathBuf {
    let db = exepert_lanes::ilmucode::database(home);
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session (id text primary key, project_id text not null,
               workspace_id text, parent_id text, slug text not null, directory text not null,
               path text, title text not null, version text not null, time_created integer not null,
               time_updated integer not null, time_archived integer,
               task_type text not null default 'interactive');
             CREATE TABLE message (id text primary key, session_id text not null,
               time_created integer not null, time_updated integer not null, data text not null,
               sequence integer);
             CREATE TABLE part (id text primary key, message_id text not null,
               session_id text not null, time_created integer not null,
               time_updated integer not null, data text not null, sequence integer);",
        )
        .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    connection
        .execute(
            "INSERT INTO session (id, project_id, slug, directory, title, version,
               time_created, time_updated, task_type)
             VALUES ('sess_trap', 'proj', 's', '/work/notes', 'Tidy the notes', '0.16', ?1, ?2,
               'interactive')",
            rusqlite::params![now - 2_000, now],
        )
        .unwrap();
    for (id, at, data) in [
        (
            "msg_u",
            now - 2_000,
            r#"{"role":"user","semantics":{"kind":"user_prompt"},"model":{"modelID":"test-model"}}"#,
        ),
        (
            "msg_a",
            now - 1_500,
            r#"{"role":"assistant","modelID":"test-model","tokens":{"input":90,"output":4,"reasoning":1,"cache":{"read":10,"write":0}},"finish":"stop"}"#,
        ),
    ] {
        connection
            .execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data)
                 VALUES (?1, 'sess_trap', ?2, ?2, ?3)",
                rusqlite::params![id, at, data],
            )
            .unwrap();
    }
    for (id, message, at, sequence, data) in [
        (
            "p1",
            "msg_u",
            now - 2_000,
            0,
            r#"{"type":"text","text":"Tidy the notes folder"}"#,
        ),
        (
            "p2",
            "msg_a",
            now - 1_000,
            0,
            r#"{"type":"tool","callID":"call_ls","tool":"Bash","state":{"status":"completed","input":{"command":"ls notes","description":"List the notes"},"time":{"start":1,"end":2}}}"#,
        ),
    ] {
        connection
            .execute(
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data,
                   sequence)
                 VALUES (?1, ?2, 'sess_trap', ?3, ?3, ?4, ?5)",
                rusqlite::params![id, message, at, data, sequence],
            )
            .unwrap();
    }
    db
}
