use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn cli(home: &Path, args: &[&str]) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_ah"))
        .args(args)
        .env("HOME", home)
        .env("AGENT_HISTORY_CACHE_DIR", home.join("cache"))
        .env("PI_CODING_AGENT_SESSION_DIR", home.join("pi"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"))
        .env("PATH", home.join("bin"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

fn check_transcript(home: &Path, source: &str, id: &str, label: &str) {
    let shown = cli(home, &["--source", source, "--show", id]);
    assert!(shown.contains("First request"));
    assert!(shown.contains("replyneedle"));
    assert!(shown.contains(label));
    assert!(shown.contains("toolneedle"));
    assert!(!shown.contains("hiddenneedle"));
    assert!(cli(home, &["--source", source, "--exact", "replyneedle"]).contains(id));
    assert!(cli(
        home,
        &["--source", source, "--group", "messages", "toolneedle"]
    )
    .is_empty());
    let hits = cli(
        home,
        &[
            "--source",
            source,
            "--scope",
            "tools",
            "--group",
            "messages",
            "toolneedle",
        ],
    );
    assert!(hits.contains("tool_output"));
    let export = cli(
        home,
        &[
            "--source",
            source,
            "--export",
            id,
            "--out",
            home.to_str().unwrap(),
        ],
    );
    let markdown = fs::read_to_string(export.trim()).unwrap();
    assert!(markdown.contains(&format!("## {label}\n\nreplyneedle")));
    assert!(!markdown.contains("toolneedle"));
    let doctor: Value = serde_json::from_str(&cli(home, &["--doctor", "--json"])).unwrap();
    assert_eq!(doctor["ok"], true);
    assert_eq!(doctor["status"]["sources"][source]["sessions"], 1);
}

// Record argv and cwd without starting a model session.
fn install_recorder(home: &Path, source: &str) {
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let executable = bin.join(source);
    fs::write(&executable, "#!/bin/sh\npwd -P\nprintf '%s\\n' \"$@\"\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn pi_history_uses_header_id_and_resumes_the_exact_file() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let project = home.join("work space");
    let sessions = home.join("pi/--work-space--");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir(&project).unwrap();
    let path = sessions.join("stamp_random.jsonl");
    let rows = [
        json!({"type":"session","id":"pi-id","cwd":project,"timestamp":"2026-12-01T12:00:00Z"}),
        json!({"type":"message","message":{"role":"user","content":"First request"}}),
        json!({"type":"session_info","name":"Named Pi session"}),
        json!({"type":"message","message":{"role":"assistant","model":"model-p","usage":{"totalTokens":23},"content":[{"type":"thinking","thinking":"hiddenneedle"},{"type":"text","text":"replyneedle"},{"type":"toolCall","name":"read","arguments":{"path":"sample"}}]}}),
        json!({"type":"message","message":{"role":"toolResult","content":[{"type":"text","text":"toolneedle"}]}}),
    ];
    fs::write(
        &path,
        rows.map(|r| r.to_string()).join("\n") + "\n{\"partial\"",
    )
    .unwrap();
    check_transcript(home, "pi", "pi-id", "Pi");
    let list = cli(
        home,
        &["--source", "pi", "--directory", "work space", "--list"],
    );
    assert!(list.contains("Named Pi session"));
    install_recorder(home, "pi");
    assert_eq!(
        cli(home, &["--source", "pi", "--resume", "pi-id"]),
        format!(
            "{}\n--session\n{}\n",
            project.canonicalize().unwrap().display(),
            path.canonicalize().unwrap().display()
        )
    );
}

#[test]
fn agy_history_prefers_full_transcript_and_reads_workspace() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let root = home.join(".gemini/antigravity-cli");
    let logs = root.join("brain/agy-id/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let project = home.join("work space");
    fs::create_dir(&project).unwrap();
    let db = Connection::open(root.join("conversation_summaries.db")).unwrap();
    db.execute_batch("CREATE TABLE conversation_summaries (conversation_id TEXT, title TEXT, workspace_uris TEXT);").unwrap();
    db.execute(
        "INSERT INTO conversation_summaries VALUES ('agy-id','Named Agy session',?1)",
        [json!([format!("file://{}/work%20space", home.display())]).to_string()],
    )
    .unwrap();
    drop(db);
    let rows = [
        json!({"type":"USER_INPUT","created_at":"2026-12-01T12:00:00Z","content":"<USER_REQUEST>First request</USER_REQUEST><ADDITIONAL_METADATA>hiddenneedle</ADDITIONAL_METADATA>"}),
        json!({"type":"PLANNER_RESPONSE","content":"replyneedle","thinking":"hiddenneedle","model":"model-a","tool_calls":[{"name":"read","args":{"path":"sample"}}]}),
        json!({"type":"GENERIC","content":"toolneedle"}),
    ];
    fs::write(
        logs.join("transcript_full.jsonl"),
        rows.map(|r| r.to_string()).join("\n"),
    )
    .unwrap();
    fs::write(
        logs.join("transcript.jsonl"),
        r#"{"type":"USER_INPUT","content":"Short fallback"}"#,
    )
    .unwrap();
    check_transcript(home, "antigravity", "agy-id", "Antigravity");
    let list = cli(home, &["--source", "antigravity", "--list"]);
    assert!(list.contains("[antigravity]"));
    assert_eq!(list, cli(home, &["--source", "agy", "--list"]));
    assert!(cli(
        home,
        &["--source", "agy", "--list", "--directory", "work space"]
    )
    .contains("Named Agy session"));
    install_recorder(home, "agy");
    assert_eq!(
        cli(home, &["--source", "agy", "--resume", "agy-id"]),
        format!(
            "{}\n--conversation\nagy-id\n",
            project.canonicalize().unwrap().display()
        )
    );
    fs::remove_file(logs.join("transcript_full.jsonl")).unwrap();
    assert!(cli(home, &["--source", "agy", "--show", "agy-id"]).contains("Short fallback"));
}
