use crate::error::Result;
use crate::history::{Conversation, SessionSource};
use crate::transcript::{load_files, read_jsonl, timestamp, Item, Role, Transcript};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub fn session_root() -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_SESSION_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("PI_CODING_AGENT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    home::home_dir()
                        .unwrap_or_else(|| "~".into())
                        .join(".pi/agent")
                })
                .join("sessions")
        })
}

pub fn load() -> Result<Vec<Conversation>> {
    let root = session_root();
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in root.read_dir()?.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if let Ok(files) = path.read_dir() {
                paths.extend(
                    files
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|p| p.extension().is_some_and(|ext| ext == "jsonl") && p.is_file()),
                );
            }
        } else if path.extension().is_some_and(|ext| ext == "jsonl") && path.is_file() {
            paths.push(path);
        }
    }
    Ok(load_files(SessionSource::Pi, paths, read))
}

pub fn read(path: &Path) -> Result<Transcript> {
    read_jsonl(path, |session, row| {
        match row["type"].as_str() {
            Some("session") => {
                session.id = row["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                session.cwd = row["cwd"].as_str().map(PathBuf::from);
                session.timestamp = timestamp(&row["timestamp"]);
            }
            Some("session_info") => session.title = row["name"].as_str().map(str::to_owned),
            Some("model_change") => session.model = row["modelId"].as_str().map(str::to_owned),
            Some("message") => parse_message(session, &row["message"]),
            _ => {}
        }
        session.tokens = session
            .tokens
            .saturating_add(row["usage"]["totalTokens"].as_u64().unwrap_or(0));
    })
}

fn parse_message(session: &mut Transcript, message: &Value) {
    session.tokens = session
        .tokens
        .saturating_add(message["usage"]["totalTokens"].as_u64().unwrap_or(0));
    let content = &message["content"];
    match message["role"].as_str() {
        Some("assistant" | "user") => {
            let role = if message["role"] == "assistant" {
                Role::Assistant
            } else {
                Role::User
            };
            if let Some(model) = message["model"].as_str() {
                session.model = Some(model.to_owned());
            }
            session.message(role, &text_content(content));
            if role == Role::Assistant {
                for block in content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "toolCall")
                {
                    if let Some(name) = block["name"].as_str() {
                        session.items.push(Item::ToolCall {
                            name: name.to_owned(),
                            input: block["arguments"].clone(),
                        });
                    }
                }
            }
        }
        Some("toolResult") => {
            let output = text_content(content);
            if !output.is_empty() {
                session.items.push(Item::ToolOutput { output });
            }
        }
        Some("bashExecution") => {
            if let Some(command) = message["command"].as_str() {
                session.items.push(Item::ToolCall {
                    name: "bash".into(),
                    input: serde_json::json!({"command": command}),
                });
            }
            if let Some(output) = message["output"].as_str() {
                session.items.push(Item::ToolOutput {
                    output: output.to_owned(),
                });
            }
        }
        _ => {}
    }
}

fn text_content(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
