use crate::error::Result;
use crate::history::{Conversation, SessionSource};
use crate::path::format_short_name_from_path;
use crate::transcript::{load_files, read_jsonl, timestamp, Item, Role, Transcript};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

pub fn brain_root() -> PathBuf {
    home::home_dir()
        .unwrap_or_else(|| "~".into())
        .join(".gemini/antigravity-cli/brain")
}

pub fn load() -> Result<Vec<Conversation>> {
    let root = brain_root();
    if !root.exists() {
        return Ok(Vec::new());
    }
    let files = root
        .read_dir()?
        .flatten()
        .filter_map(|entry| {
            let logs = entry.path().join(".system_generated/logs");
            ["transcript_full.jsonl", "transcript.jsonl"]
                .iter()
                .map(|name| logs.join(name))
                .find(|p| p.is_file())
        })
        .collect();
    let mut sessions = load_files(SessionSource::Agy, files, read);
    if let Some(dir) = root.parent() {
        let _ = add_summaries(&dir.join("conversation_summaries.db"), &mut sessions);
    }
    Ok(sessions)
}

fn add_summaries(path: &Path, sessions: &mut [Conversation]) -> rusqlite::Result<()> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut query = db.prepare(
        "SELECT title, workspace_uris FROM conversation_summaries WHERE conversation_id = ?1",
    )?;
    for session in sessions {
        if let Ok((title, uris)) = query.query_row([&session.session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            session.custom_title = Some(title).filter(|s| !s.is_empty());
            session.cwd = serde_json::from_str::<Vec<String>>(&uris)
                .ok()
                .and_then(|uris| uris.iter().find_map(|uri| local_file_path(uri)));
            session.directory_name = session.cwd.as_deref().map(format_short_name_from_path);
        }
    }
    Ok(())
}

fn local_file_path(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let path = uri.strip_prefix("file://")?;
    if !path.starts_with('/') {
        return None;
    }
    let mut decoded = Vec::new();
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = (bytes.next()? as char).to_digit(16)?;
            let low = (bytes.next()? as char).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        });
    }
    Some(std::ffi::OsString::from_vec(decoded).into())
}

pub fn read(path: &Path) -> Result<Transcript> {
    let mut session = read_jsonl(path, |session, row| {
        if session.timestamp.is_none() {
            session.timestamp = timestamp(&row["created_at"]);
        }
        let content = row["content"].as_str().unwrap_or_default();
        match row["type"].as_str() {
            Some("USER_INPUT") => {
                let text = content
                    .strip_prefix("<USER_REQUEST>")
                    .and_then(|s| s.split_once("</USER_REQUEST>"))
                    .map(|(request, _)| request.trim())
                    .unwrap_or(content);
                session.message(Role::User, text);
            }
            Some("PLANNER_RESPONSE") => {
                if let Some(model) = row["model"].as_str() {
                    session.model = Some(model.to_owned());
                }
                for field in [
                    "input_tokens",
                    "output_tokens",
                    "cache_read_tokens",
                    "cache_write_tokens",
                ] {
                    session.tokens = session
                        .tokens
                        .saturating_add(row[field].as_u64().unwrap_or(0));
                }
                session.message(Role::Assistant, content);
                if let Some(calls) = row["tool_calls"].as_array() {
                    for call in calls {
                        if let Some(name) = call["name"].as_str() {
                            session.items.push(Item::ToolCall {
                                name: name.to_owned(),
                                input: call["args"].clone(),
                            });
                        }
                    }
                }
            }
            Some("GENERIC") if !content.is_empty() => session.items.push(Item::ToolOutput {
                output: content.to_owned(),
            }),
            _ => {}
        }
    })?;
    // brain/<conversation id>/.system_generated/logs/transcript[_full].jsonl
    session.id = path
        .ancestors()
        .nth(3)
        .and_then(Path::file_name)
        .and_then(|id| id.to_str())
        .map(str::to_owned);
    Ok(session)
}
