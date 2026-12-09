use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::PathBuf;

/// Source of a session
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum SessionSource {
    Claude,
    Codex,
    Pi,
    #[value(name = "antigravity", alias = "agy")]
    Agy,
}

impl SessionSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Pi => "Pi",
            Self::Agy => "Antigravity",
        }
    }
}

impl std::fmt::Display for SessionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionSource::Claude => write!(f, "claude"),
            SessionSource::Codex => write!(f, "codex"),
            SessionSource::Pi => write!(f, "pi"),
            SessionSource::Agy => write!(f, "antigravity"),
        }
    }
}

/// Unified conversation representation across all session sources
#[derive(Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub path: PathBuf,
    pub source: SessionSource,
    pub session_id: String,
    pub timestamp: DateTime<Local>,
    pub preview: String,
    pub full_text: String,
    pub directory_name: Option<String>,
    pub cwd: Option<PathBuf>,
    pub message_count: usize,
    pub model: Option<String>,
    pub total_tokens: u64,
    pub duration_minutes: Option<u64>,
    pub summary: Option<String>,
    pub custom_title: Option<String>,
    pub git_branch: Option<String>,
    pub subagent_name: Option<String>,
    pub hierarchy_root_id: Option<String>,
    pub hierarchy_has_children: bool,
    pub hierarchy_has_next_sibling: bool,
    pub hierarchy_marker: Option<String>,
    pub hierarchy_depth: usize,
    pub hierarchy_order: usize,
    pub hierarchy_sort_timestamp: DateTime<Local>,
}

pub fn compare_conversations(a: &Conversation, b: &Conversation) -> Ordering {
    b.timestamp
        .cmp(&a.timestamp)
        .then_with(|| b.hierarchy_sort_timestamp.cmp(&a.hierarchy_sort_timestamp))
        .then_with(|| a.hierarchy_order.cmp(&b.hierarchy_order))
        .then_with(|| a.session_id.cmp(&b.session_id))
}
