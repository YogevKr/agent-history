use crate::error::Result;
use crate::history::{Conversation, SessionSource};
use crate::path::format_short_name_from_path;
use crate::startup_cache::{file_fingerprint, StartupCache};
use chrono::{DateTime, Local};
use rayon::prelude::*;
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Item {
    Message {
        role: Role,
        text: String,
    },
    ToolCall {
        name: String,
        input: serde_json::Value,
    },
    ToolOutput {
        output: String,
    },
}

#[derive(Default)]
pub struct Transcript {
    pub id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub tokens: u64,
    pub timestamp: Option<DateTime<Local>>,
    pub items: Vec<Item>,
}

impl Transcript {
    pub fn message(&mut self, role: Role, text: &str) {
        if !text.trim().is_empty() {
            self.items.push(Item::Message {
                role,
                text: text.to_owned(),
            });
        }
    }

    fn conversation(self, source: SessionSource, path: &Path) -> Option<Conversation> {
        let timestamp = self
            .timestamp
            .or_else(|| Some(path.metadata().ok()?.modified().ok()?.into()))?;
        let messages = self.items.iter().filter_map(|item| match item {
            Item::Message { role, text } => Some((role, text)),
            _ => None,
        });
        let message_count = messages.clone().count();
        let preview = messages
            .clone()
            .find(|(role, _)| **role == Role::User)
            .or_else(|| messages.clone().next())
            .map(|(_, text)| text.trim().chars().take(200).collect())
            .unwrap_or_default();
        if self.items.is_empty() {
            return None;
        }
        Some(Conversation {
            path: path.to_owned(),
            source,
            session_id: self.id?,
            timestamp,
            preview,
            directory_name: self.cwd.as_deref().map(format_short_name_from_path),
            cwd: self.cwd,
            model: self.model,
            custom_title: self.title,
            total_tokens: self.tokens,
            message_count,
            full_text: String::new(),
            duration_minutes: None,
            summary: None,
            git_branch: None,
            subagent_name: None,
            hierarchy_root_id: None,
            hierarchy_has_children: false,
            hierarchy_has_next_sibling: false,
            hierarchy_marker: None,
            hierarchy_depth: 0,
            hierarchy_order: 0,
            hierarchy_sort_timestamp: timestamp,
        })
    }
}

pub fn read_jsonl(
    path: &Path,
    mut parse: impl FnMut(&mut Transcript, &Value),
) -> Result<Transcript> {
    let mut transcript = Transcript::default();
    for line in BufReader::new(File::open(path)?).lines() {
        if let Ok(record) = serde_json::from_str(&line?) {
            parse(&mut transcript, &record);
        }
    }
    Ok(transcript)
}

pub fn timestamp(value: &Value) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|dt| dt.with_timezone(&Local))
}

pub fn read_items(conv: &Conversation) -> Result<Vec<Item>> {
    match conv.source {
        SessionSource::Pi => Ok(crate::pi::read(&conv.path)?.items),
        SessionSource::Agy => Ok(crate::agy::read(&conv.path)?.items),
        SessionSource::Codex => {
            let reader = BufReader::new(File::open(&conv.path)?);
            Ok(crate::codex_items::codex_items(
                &crate::codex_items::read_codex_lines(reader),
            ))
        }
        SessionSource::Claude => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Claude sessions use content blocks",
        )
        .into()),
    }
}

pub fn load_files(
    source: SessionSource,
    files: Vec<PathBuf>,
    read: fn(&Path) -> Result<Transcript>,
) -> Vec<Conversation> {
    // Keep the on-disk key used by existing Antigravity installations.
    let key = match source {
        SessionSource::Agy => "agy".to_owned(),
        _ => source.to_string(),
    };
    let mut cache = StartupCache::open_default();
    let entries = cache
        .as_ref()
        .map(|cache| cache.load_source_entries(&key))
        .unwrap_or_default();
    let parsed: Vec<_> = files
        .par_iter()
        .filter_map(|path| {
            let name = path.to_string_lossy();
            let fingerprint = file_fingerprint(path);
            if let Some((saved, data)) = entries.get(name.as_ref()) {
                if Some(*saved) == fingerprint {
                    if let Ok(conv) = serde_json::from_str::<Option<Conversation>>(data) {
                        return Some((conv, None));
                    }
                }
            }
            let conv = read(path).ok()?.conversation(source, path);
            let fresh = fingerprint
                .and_then(|fp| Some((name.into_owned(), fp, serde_json::to_string(&conv).ok()?)));
            Some((conv, fresh))
        })
        .collect();
    let (sessions, fresh): (Vec<_>, Vec<_>) = parsed.into_iter().unzip();
    if let Some(cache) = &mut cache {
        cache.store_entries(&key, &fresh.into_iter().flatten().collect::<Vec<_>>());
        cache.prune_missing(
            &key,
            &files
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        );
    }
    sessions.into_iter().flatten().collect()
}
