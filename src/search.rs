use crate::claude::{
    extract_search_text_from_user, extract_text_from_assistant, extract_text_from_user,
    ContentBlock, LogEntry,
};
use crate::claude_parser::process_claude_file;
use crate::codex_parser::{process_codex_file, process_codex_file_with_items};
use crate::history::{Conversation, SessionSource};
use crate::transcript::{Item, Role};
use chrono::{DateTime, Duration, Local};
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SEARCH_INDEX_FILE: &str = "search-index-v5.sqlite";
/// Indexes of earlier versions. They are derived data, several GB in size, and
/// nothing reads them after an upgrade.
const LEGACY_SEARCH_INDEX_FILES: [&str; 4] = [
    "search-index-v1.sqlite",
    "search-index-v2.sqlite",
    "search-index-v3.sqlite",
    "search-index-v4.sqlite",
];
/// Session bytes to parse before the results go to the index. This bounds the
/// memory and the write-ahead log of a full rebuild.
const INDEX_BATCH_BYTES: u64 = 512 * 1024 * 1024;
const MAX_INDEXED_MESSAGE_TEXT: usize = 64 * 1024;

/// Precomputed search data for a conversation
#[derive(Clone)]
pub struct SearchableConversation {
    /// Lowercased full text for searching
    pub text_lower: String,
    /// Original conversation index
    pub index: usize,
}

/// Persistent full-context search index.
#[derive(Clone)]
pub enum FullSearchIndex {
    Sqlite(SqliteSearchIndex),
    InMemory(Vec<SearchableConversation>),
}

#[derive(Clone)]
pub struct SqliteSearchIndex {
    db_path: PathBuf,
    rowid_to_index: HashMap<i64, usize>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SearchScope {
    #[default]
    Visible,
    Transcript,
    Tools,
    Internal,
    All,
}

impl SearchScope {
    fn matches(self, role: SearchRole) -> bool {
        match self {
            SearchScope::Visible | SearchScope::Transcript => {
                matches!(role, SearchRole::User | SearchRole::Assistant)
            }
            SearchScope::Tools | SearchScope::Internal => {
                matches!(role, SearchRole::Tool | SearchRole::ToolOutput)
            }
            SearchScope::All => true,
        }
    }

    fn sql_filter(self) -> Option<&'static str> {
        match self {
            SearchScope::Visible | SearchScope::Transcript => {
                Some("message_meta.role in ('user', 'assistant')")
            }
            SearchScope::Tools | SearchScope::Internal => {
                Some("message_meta.role in ('tool', 'tool_output')")
            }
            SearchScope::All => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchRole {
    User,
    Assistant,
    Tool,
    ToolOutput,
}

impl SearchRole {
    pub fn as_str(self) -> &'static str {
        match self {
            SearchRole::User => "user",
            SearchRole::Assistant => "assistant",
            SearchRole::Tool => "tool",
            SearchRole::ToolOutput => "tool_output",
        }
    }

    fn from_str(role: &str) -> Option<Self> {
        match role {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            "tool_output" => Some(Self::ToolOutput),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchMessage {
    pub message_index: usize,
    pub role: SearchRole,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct MessageSearchHit {
    pub conversation_index: usize,
    pub message_index: usize,
    pub role: SearchRole,
    pub snippet: String,
    pub score: f64,
}

/// Normalize text for search: lowercase, replace non-alphanumeric chars with spaces
fn normalize_for_search(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '.' {
            out.extend(ch.to_lowercase());
        } else {
            out.push(' ');
        }
    }
    out
}

fn normalize_for_index_body(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if is_zero_width(ch) || ch == '\r' {
            continue;
        }
        if ch.is_whitespace() {
            if !last_space && !out.is_empty() {
                out.push(' ');
                last_space = true;
            }
            continue;
        }
        out.extend(ch.to_lowercase());
        last_space = false;
    }
    out.trim().to_string()
}

fn is_zero_width(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
    )
}

/// Precompute lowercased search text for all conversations
pub fn precompute_search_text(conversations: &[Conversation]) -> Vec<SearchableConversation> {
    conversations
        .par_iter()
        .enumerate()
        .map(|(idx, conv)| SearchableConversation {
            text_lower: conversation_search_text_lower(conv),
            index: idx,
        })
        .collect()
}

/// Precompute full-context search as a persistent SQLite FTS5 index. Falls back
/// to in-memory search when the index cannot be opened or updated.
pub fn precompute_full_search_index(conversations: &[Conversation]) -> FullSearchIndex {
    if let Some(db_path) = default_search_index_path() {
        return precompute_full_search_index_with_db_path(conversations, &db_path);
    }

    FullSearchIndex::InMemory(precompute_uncached_full_search_text(conversations))
}

fn precompute_full_search_index_with_db_path(
    conversations: &[Conversation],
    db_path: &Path,
) -> FullSearchIndex {
    build_sqlite_search_index(conversations, db_path).unwrap_or_else(|_| {
        FullSearchIndex::InMemory(precompute_uncached_full_search_text(conversations))
    })
}

fn precompute_uncached_full_search_text(
    conversations: &[Conversation],
) -> Vec<SearchableConversation> {
    conversations
        .par_iter()
        .enumerate()
        .map(|(idx, conv)| SearchableConversation {
            text_lower: uncached_full_search_text_lower(conv),
            index: idx,
        })
        .collect()
}

fn uncached_full_search_text_lower(conv: &Conversation) -> String {
    if !conv.full_text.is_empty() {
        return conversation_search_text_lower(conv);
    }

    let modified = std::fs::metadata(&conv.path)
        .and_then(|metadata| metadata.modified())
        .ok();
    hydrate_full_conversation(conv, modified)
        .map(|parsed| conversation_search_text_lower(&parsed))
        .unwrap_or_else(|| conversation_search_text_lower(conv))
}

/// Index body and message rows for one session. Codex rollouts can be huge
/// and are re-indexed on every append, so parse them once for both outputs
/// instead of hydrating the body and the messages in separate passes.
fn indexed_body_and_messages(
    conv: &Conversation,
    modified: SystemTime,
) -> (String, Vec<SearchMessage>) {
    if matches!(conv.source, SessionSource::Pi | SessionSource::Agy) {
        let messages = search_messages_for_conversation(conv);
        let mut parsed = conv.clone();
        parsed.full_text = transcript_text(&messages);
        return (conversation_index_body(&parsed), messages);
    }

    if conv.source == SessionSource::Codex && conv.full_text.is_empty() {
        if let Ok(Some((parsed, items))) =
            process_codex_file_with_items(conv.path.clone(), Some(modified))
        {
            return (
                conversation_index_body(&parsed),
                messages_from_items(&items),
            );
        }
    }

    (
        full_search_index_body_with_modified(conv, modified),
        search_messages_for_conversation(conv),
    )
}

fn full_search_index_body_with_modified(conv: &Conversation, modified: SystemTime) -> String {
    if !conv.full_text.is_empty() {
        return conversation_index_body(conv);
    }

    hydrate_full_conversation(conv, Some(modified))
        .map(|parsed| conversation_index_body(&parsed))
        .unwrap_or_else(|| conversation_index_body(conv))
}

fn transcript_text(messages: &[SearchMessage]) -> String {
    let mut body = String::new();
    for message in messages {
        body.push(' ');
        body.push_str(&message.text);
    }
    body
}

fn hydrate_full_conversation(
    conv: &Conversation,
    modified: Option<SystemTime>,
) -> Option<Conversation> {
    match conv.source {
        SessionSource::Pi | SessionSource::Agy => {
            let mut parsed = conv.clone();
            parsed.full_text = transcript_text(&search_messages_for_conversation(conv));
            Some(parsed)
        }
        SessionSource::Claude => process_claude_file(conv.path.clone(), modified)
            .ok()
            .flatten(),
        SessionSource::Codex => process_codex_file(conv.path.clone(), modified)
            .ok()
            .flatten(),
    }
}

fn conversation_search_text_lower(conv: &Conversation) -> String {
    let mut text = conv.full_text.clone();
    let metadata = conversation_metadata_text(conv);
    if !metadata.is_empty() {
        text.push(' ');
        text.push_str(&metadata);
    }
    normalize_for_search(&text)
}

fn conversation_index_body(conv: &Conversation) -> String {
    let mut text = conv.full_text.clone();
    let metadata = conversation_metadata_text(conv);
    if !metadata.is_empty() {
        text.push(' ');
        text.push_str(&metadata);
    }
    normalize_for_index_body(&text)
}

fn conversation_metadata_text(conv: &Conversation) -> String {
    let mut parts = Vec::new();
    if !conv.preview.is_empty() {
        parts.push(conv.preview.as_str());
    }
    if let Some(name) = conv.directory_name.as_deref() {
        parts.push(name);
    }
    if let Some(name) = conv.subagent_name.as_deref() {
        parts.push(name);
    }
    if let Some(summary) = conv.summary.as_deref() {
        parts.push(summary);
    }
    if let Some(title) = conv.custom_title.as_deref() {
        parts.push(title);
    }
    parts.join(" ")
}

pub fn search_messages_for_conversation(conv: &Conversation) -> Vec<SearchMessage> {
    match conv.source {
        SessionSource::Claude => claude_search_messages(&conv.path).unwrap_or_default(),
        SessionSource::Codex | SessionSource::Pi | SessionSource::Agy => {
            crate::transcript::read_items(conv)
                .map(|items| messages_from_items(&items))
                .unwrap_or_default()
        }
    }
}

fn claude_search_messages(path: &Path) -> std::io::Result<Vec<SearchMessage>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut messages = Vec::new();

    for line in reader.lines().map_while(std::result::Result::ok) {
        if line.trim().is_empty() {
            continue;
        }

        let Ok(entry) = serde_json::from_str::<LogEntry>(&line) else {
            continue;
        };

        match entry {
            LogEntry::User {
                message,
                parent_tool_use_id,
                ..
            } => {
                let role = if parent_tool_use_id.is_some() {
                    SearchRole::ToolOutput
                } else {
                    SearchRole::User
                };
                let text = if parent_tool_use_id.is_some() {
                    extract_search_text_from_user(&message)
                } else {
                    extract_text_from_user(&message)
                };
                push_search_message(&mut messages, role, truncate_indexed_message_text(&text));
            }
            LogEntry::Assistant {
                message,
                parent_tool_use_id,
                ..
            } => {
                let role = if parent_tool_use_id.is_some() {
                    SearchRole::ToolOutput
                } else {
                    SearchRole::Assistant
                };
                push_search_message(
                    &mut messages,
                    role,
                    truncate_indexed_message_text(&extract_text_from_assistant(&message)),
                );

                for block in message.content {
                    match block {
                        ContentBlock::ToolUse { name, input, .. } => {
                            let text = if input.is_null() {
                                name
                            } else {
                                format!("{name} {input}")
                            };
                            push_search_message(
                                &mut messages,
                                SearchRole::Tool,
                                truncate_indexed_message_text(&text),
                            );
                        }
                        ContentBlock::ToolResult {
                            content: Some(content),
                            ..
                        } => {
                            push_search_message(
                                &mut messages,
                                SearchRole::ToolOutput,
                                truncate_indexed_message_text(&content.to_string()),
                            );
                        }
                        _ => {}
                    }
                }
            }
            LogEntry::Summary { summary } => {
                push_search_message(&mut messages, SearchRole::Assistant, summary);
            }
            LogEntry::CustomTitle { custom_title } => {
                push_search_message(&mut messages, SearchRole::Assistant, custom_title);
            }
            LogEntry::System { extra, subtype, .. } => {
                let text = if extra.is_null() {
                    subtype
                } else {
                    format!("{subtype} {extra}")
                };
                push_search_message(
                    &mut messages,
                    SearchRole::Tool,
                    truncate_indexed_message_text(&text),
                );
            }
            LogEntry::Progress {} | LogEntry::FileHistorySnapshot { .. } => {}
        }
    }

    Ok(messages)
}

fn messages_from_items(items: &[Item]) -> Vec<SearchMessage> {
    let mut messages = Vec::new();

    for item in items {
        match item {
            Item::Message { role, text } => {
                let role = match role {
                    Role::User => SearchRole::User,
                    Role::Assistant => SearchRole::Assistant,
                };
                push_search_message(&mut messages, role, truncate_indexed_message_text(text));
            }
            Item::ToolCall { name, input } => {
                let text = if input.is_null() {
                    name.clone()
                } else {
                    format!("{} {}", name, input)
                };
                push_search_message(&mut messages, SearchRole::Tool, text);
            }
            Item::ToolOutput { output } => {
                push_search_message(
                    &mut messages,
                    SearchRole::ToolOutput,
                    truncate_indexed_message_text(output),
                );
            }
        }
    }

    messages
}

fn push_search_message(messages: &mut Vec<SearchMessage>, role: SearchRole, text: String) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }

    messages.push(SearchMessage {
        message_index: messages.len(),
        role,
        text: text.to_string(),
    });
}

fn truncate_indexed_message_text(text: &str) -> String {
    if text.len() <= MAX_INDEXED_MESSAGE_TEXT {
        return text.to_string();
    }

    let mut end = MAX_INDEXED_MESSAGE_TEXT;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn default_search_index_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("AGENT_HISTORY_CACHE_DIR") {
        return Some(PathBuf::from(dir).join(SEARCH_INDEX_FILE));
    }
    Some(
        home::home_dir()?
            .join(".cache")
            .join("agent-history")
            .join(SEARCH_INDEX_FILE),
    )
}

pub fn search_index_path() -> Option<PathBuf> {
    default_search_index_path()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SearchFileFingerprint {
    size: i64,
    modified_secs: i64,
    modified_nanos: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SearchMeta {
    rowid: i64,
    session_id: String,
    fingerprint: SearchFileFingerprint,
}

struct IndexedSession {
    path: String,
    session_id: String,
    fingerprint: SearchFileFingerprint,
    body: String,
    messages: Vec<IndexedMessage>,
}

struct IndexedMessage {
    message_index: usize,
    role: SearchRole,
    body: String,
}

impl IndexedMessage {
    fn content_hash(&self) -> i64 {
        let mut hasher = DefaultHasher::new();
        self.role.as_str().hash(&mut hasher);
        self.body.hash(&mut hasher);
        hasher.finish() as i64
    }
}

type SearchIndexResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn file_fingerprint(path: &Path) -> Option<(SearchFileFingerprint, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    Some((
        SearchFileFingerprint {
            size: metadata.len().try_into().ok()?,
            modified_secs: duration.as_secs().try_into().ok()?,
            modified_nanos: duration.subsec_nanos().into(),
        },
        modified,
    ))
}

fn build_sqlite_search_index(
    conversations: &[Conversation],
    db_path: &Path,
) -> SearchIndexResult<FullSearchIndex> {
    if let Some(parent) = db_path.parent() {
        ensure_private_cache_dir(parent)?;
    }

    remove_legacy_search_indexes(db_path);

    let mut conn = Connection::open(db_path)?;
    set_private_file_permissions(db_path)?;
    // The FTS tables are contentless: they hold the terms, not a second copy of
    // the text. `symbols` serves the literal terms that FTS does not tokenize.
    // `body` is kept only for user and assistant messages, for fast snippets.
    // auto_vacuum has an effect only before the first table exists.
    conn.execute_batch(
        "
        PRAGMA auto_vacuum = INCREMENTAL;
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        CREATE TABLE IF NOT EXISTS session_meta (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL UNIQUE,
            session_id TEXT NOT NULL,
            size INTEGER NOT NULL,
            modified_secs INTEGER NOT NULL,
            modified_nanos INTEGER NOT NULL,
            symbols TEXT NOT NULL
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS session_fts USING fts5(
            body,
            content = '',
            contentless_delete = 1,
            tokenize = 'unicode61'
        );
        CREATE TABLE IF NOT EXISTS message_meta (
            id INTEGER PRIMARY KEY,
            session INTEGER NOT NULL,
            message_index INTEGER NOT NULL,
            role TEXT NOT NULL,
            content_hash INTEGER NOT NULL,
            UNIQUE(session, message_index)
        );
        CREATE TABLE IF NOT EXISTS message_text (
            id INTEGER PRIMARY KEY,
            symbols TEXT NOT NULL,
            body TEXT
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(
            body,
            content = '',
            contentless_delete = 1,
            tokenize = 'unicode61'
        );
        ",
    )?;

    let meta = sync_sqlite_search_index(&mut conn, conversations)?;

    let path_to_index: HashMap<String, usize> = conversations
        .iter()
        .enumerate()
        .map(|(idx, conv)| (conv.path.to_string_lossy().to_string(), idx))
        .collect();
    let rowid_to_index = meta
        .into_iter()
        .filter_map(|(path, meta)| path_to_index.get(&path).map(|idx| (meta.rowid, *idx)))
        .collect();

    Ok(FullSearchIndex::Sqlite(SqliteSearchIndex {
        db_path: db_path.to_path_buf(),
        rowid_to_index,
    }))
}

fn remove_legacy_search_indexes(db_path: &Path) {
    if db_path.file_name() != Some(SEARCH_INDEX_FILE.as_ref()) {
        return;
    }
    for name in LEGACY_SEARCH_INDEX_FILES {
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(db_path.with_file_name(format!("{name}{suffix}")));
        }
    }
}

fn ensure_private_cache_dir(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    fs::create_dir_all(path)?;
    set_private_dir_permissions(path)
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_file_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn sync_sqlite_search_index(
    conn: &mut Connection,
    conversations: &[Conversation],
) -> SearchIndexResult<HashMap<String, SearchMeta>> {
    let existing = read_sqlite_meta(conn)?;

    // This also removes sessions that are no longer listed, but keeps sessions
    // that only the current filters exclude.
    let gone: Vec<&String> = existing
        .keys()
        .filter(|path| matches!(Path::new(path).try_exists(), Ok(false)))
        .collect();

    let stale: Vec<(&Conversation, SearchFileFingerprint, SystemTime)> = conversations
        .iter()
        .filter_map(|conv| {
            let (fingerprint, modified) = file_fingerprint(&conv.path)?;
            let unchanged = existing
                .get(conv.path.to_string_lossy().as_ref())
                .is_some_and(|meta| {
                    meta.session_id == conv.session_id && meta.fingerprint == fingerprint
                });
            (!unchanged).then_some((conv, fingerprint, modified))
        })
        .collect();

    if gone.is_empty() && stale.is_empty() {
        return Ok(existing);
    }

    if !gone.is_empty() {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for path in gone {
            delete_indexed_path(&tx, path)?;
        }
        tx.commit()?;
    }

    let mut rest = stale.as_slice();
    while !rest.is_empty() {
        let (batch, tail) = rest.split_at(batch_len(rest.iter().map(|(_, file, _)| file.size)));
        rest = tail;
        let sessions: Vec<IndexedSession> = batch
            .par_iter()
            .map(|(conv, fingerprint, modified)| indexed_session(conv, *fingerprint, *modified))
            .collect();

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for session in &sessions {
            upsert_session(&tx, session)?;
        }
        tx.commit()?;
    }

    reclaim_disk_space(conn);
    Ok(read_sqlite_meta(conn)?)
}

/// Number of leading files that fit in one batch. One file always fits.
fn batch_len(sizes: impl Iterator<Item = i64>) -> usize {
    let mut total = 0u64;
    let mut count = 0;
    for size in sizes {
        total = total.saturating_add(size.max(0) as u64);
        if count > 0 && total > INDEX_BATCH_BYTES {
            break;
        }
        count += 1;
    }
    count
}

fn indexed_session(
    conv: &Conversation,
    fingerprint: SearchFileFingerprint,
    modified: SystemTime,
) -> IndexedSession {
    let (body, messages) = indexed_body_and_messages(conv, modified);
    IndexedSession {
        path: conv.path.to_string_lossy().to_string(),
        session_id: conv.session_id.clone(),
        fingerprint,
        body,
        messages: messages
            .into_iter()
            .map(|message| IndexedMessage {
                message_index: message.message_index,
                role: message.role,
                body: normalize_for_index_body(&message.text),
            })
            .collect(),
    }
}

/// Write one session. Agents append to their session files, so most messages of
/// a changed session are already in the index: write only the ones that differ.
fn upsert_session(conn: &Connection, session: &IndexedSession) -> rusqlite::Result<()> {
    let session_rowid: i64 = conn
        .prepare_cached(
            "
            INSERT INTO session_meta(path, session_id, size, modified_secs, modified_nanos, symbols)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(path) DO UPDATE SET
                session_id = excluded.session_id,
                size = excluded.size,
                modified_secs = excluded.modified_secs,
                modified_nanos = excluded.modified_nanos,
                symbols = excluded.symbols
            RETURNING id
            ",
        )?
        .query_row(
            params![
                session.path,
                session.session_id,
                session.fingerprint.size,
                session.fingerprint.modified_secs,
                session.fingerprint.modified_nanos,
                symbol_runs(&session.body)
            ],
            |row| row.get(0),
        )?;
    conn.prepare_cached("DELETE FROM session_fts WHERE rowid = ?1")?
        .execute(params![session_rowid])?;
    conn.prepare_cached("INSERT INTO session_fts(rowid, body) VALUES (?1, ?2)")?
        .execute(params![session_rowid, session.body])?;

    let mut indexed: HashMap<usize, (i64, i64)> = conn
        .prepare_cached(
            "SELECT message_index, id, content_hash FROM message_meta WHERE session = ?1",
        )?
        .query_map(params![session_rowid], |row| {
            Ok((row.get::<_, i64>(0)? as usize, (row.get(1)?, row.get(2)?)))
        })?
        .collect::<rusqlite::Result<_>>()?;

    for message in &session.messages {
        let content_hash = message.content_hash();
        if let Some((rowid, indexed_hash)) = indexed.remove(&message.message_index) {
            if indexed_hash == content_hash {
                continue;
            }
            delete_message(conn, rowid)?;
        }

        conn.prepare_cached(
            "
            INSERT INTO message_meta(session, message_index, role, content_hash)
            VALUES (?1, ?2, ?3, ?4)
            ",
        )?
        .execute(params![
            session_rowid,
            message.message_index as i64,
            message.role.as_str(),
            content_hash
        ])?;
        let rowid = conn.last_insert_rowid();
        let snippet_body = matches!(message.role, SearchRole::User | SearchRole::Assistant)
            .then_some(&message.body);
        conn.prepare_cached("INSERT INTO message_text(id, symbols, body) VALUES (?1, ?2, ?3)")?
            .execute(params![rowid, symbol_runs(&message.body), snippet_body])?;
        conn.prepare_cached("INSERT INTO message_fts(rowid, body) VALUES (?1, ?2)")?
            .execute(params![rowid, message.body])?;
    }

    for (rowid, _) in indexed.into_values() {
        delete_message(conn, rowid)?;
    }
    Ok(())
}

/// Distinct runs of symbol characters. A literal term has no letter, digit or
/// space, so it is in the text exactly when it is in one of these runs.
fn symbol_runs(body: &str) -> String {
    // SQLite LIKE stops at a NUL character, so a run must not contain one.
    body.split(|ch: char| ch.is_alphanumeric() || ch.is_whitespace() || ch == '\0')
        .filter(|run| !run.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A contentless FTS table only marks deleted rows. Their terms stay on the disk
/// until a merge rewrites the segment. SQLite selects the segments that need it.
/// The limit bounds the work of one run; the next run continues.
fn merge_deleted_terms(conn: &Connection, table: &str) -> rusqlite::Result<()> {
    const PAGES_PER_STEP: i64 = 2_000;
    const MAX_STEPS: usize = 32;

    let sql = format!("INSERT INTO {table}({table}, rank) VALUES ('merge', ?1)");
    let mut stmt = conn.prepare(&sql)?;
    for _ in 0..MAX_STEPS {
        let before = conn.total_changes();
        stmt.execute([PAGES_PER_STEP])?;
        // SQLite documents fewer than 2 changes as "nothing left to merge".
        if conn.total_changes() - before < 2 {
            break;
        }
    }
    Ok(())
}

/// Give free pages back to the disk. The index is complete without this step,
/// so another process that holds the lock is not an error.
fn reclaim_disk_space(conn: &Connection) {
    for table in ["session_fts", "message_fts"] {
        let _ = merge_deleted_terms(conn, table);
    }
    let pragma = |name| conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0));
    if let (Ok(free), Ok(pages)) = (pragma("freelist_count"), pragma("page_count")) {
        if free > pages / 10 {
            // Each step frees one page, so read the statement to its end.
            // `execute_batch` does only the first step.
            let _ = conn
                .prepare("PRAGMA incremental_vacuum")
                .and_then(|mut stmt| {
                    let mut rows = stmt.query([])?;
                    while rows.next()?.is_some() {}
                    Ok(())
                });
        }
    }
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
}

fn read_sqlite_meta(conn: &Connection) -> rusqlite::Result<HashMap<String, SearchMeta>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, session_id, size, modified_secs, modified_nanos FROM session_meta",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(1)?,
            SearchMeta {
                rowid: row.get(0)?,
                session_id: row.get(2)?,
                fingerprint: SearchFileFingerprint {
                    size: row.get(3)?,
                    modified_secs: row.get(4)?,
                    modified_nanos: row.get(5)?,
                },
            },
        ))
    })?;

    let mut meta = HashMap::new();
    for row in rows {
        let (path, entry) = row?;
        meta.insert(path, entry);
    }
    Ok(meta)
}

fn delete_indexed_path(conn: &Connection, path: &str) -> rusqlite::Result<()> {
    let session: Option<i64> = conn
        .query_row(
            "SELECT id FROM session_meta WHERE path = ?1",
            params![path],
            |row| row.get(0),
        )
        .optional()?;
    let Some(session) = session else {
        return Ok(());
    };
    for table in ["message_fts WHERE rowid", "message_text WHERE id"] {
        conn.execute(
            &format!("DELETE FROM {table} IN (SELECT id FROM message_meta WHERE session = ?1)"),
            params![session],
        )?;
    }
    conn.execute("DELETE FROM message_meta WHERE session = ?1", [session])?;
    conn.execute("DELETE FROM session_fts WHERE rowid = ?1", [session])?;
    conn.execute("DELETE FROM session_meta WHERE id = ?1", [session])?;
    Ok(())
}

fn delete_message(conn: &Connection, rowid: i64) -> rusqlite::Result<()> {
    for sql in [
        "DELETE FROM message_fts WHERE rowid = ?1",
        "DELETE FROM message_text WHERE id = ?1",
        "DELETE FROM message_meta WHERE id = ?1",
    ] {
        conn.prepare_cached(sql)?.execute([rowid])?;
    }
    Ok(())
}

/// Filter conversations based on query.
/// Returns indices into the original conversations vec, newest first.
pub fn search(
    conversations: &[Conversation],
    searchable: &[SearchableConversation],
    query: &str,
    now: DateTime<Local>,
) -> Vec<usize> {
    if let Some(exact_query) = exact_syntax_query(query) {
        return search_exact(conversations, searchable, exact_query, now);
    }

    let query = query.trim();
    if query.is_empty() {
        return (0..conversations.len()).collect();
    }

    let query_lower = normalize_for_search(query);
    let query_words: Vec<&str> = query_lower.split_whitespace().collect();
    if query_words.is_empty() {
        return (0..conversations.len()).collect();
    }

    let mut scored: Vec<(usize, f64, DateTime<Local>)> = searchable
        .par_iter()
        .filter_map(|s| {
            let score = score_text(
                &s.text_lower,
                &query_words,
                conversations[s.index].timestamp,
                now,
            );
            if score > 0.0 {
                Some((s.index, score, conversations[s.index].timestamp))
            } else {
                None
            }
        })
        .collect();

    // Keep all result surfaces chronological; relevance only breaks timestamp ties.
    scored.sort_unstable_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });

    scored.into_iter().map(|(idx, _, _)| idx).collect()
}

/// Filter conversations whose normalized search text contains every query token exactly.
pub fn search_exact(
    conversations: &[Conversation],
    searchable: &[SearchableConversation],
    query: &str,
    _now: DateTime<Local>,
) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return (0..conversations.len()).collect();
    }

    let query_lower = normalize_for_search(query);
    let query_words: Vec<String> = query_lower.split_whitespace().map(String::from).collect();
    if query_words.is_empty() {
        return (0..conversations.len()).collect();
    }

    let mut matches: Vec<(usize, DateTime<Local>)> = searchable
        .par_iter()
        .filter_map(|s| {
            if contains_exact_tokens(&s.text_lower, &query_words) {
                Some((s.index, conversations[s.index].timestamp))
            } else {
                None
            }
        })
        .collect();

    matches.sort_unstable_by_key(|matched| Reverse(matched.1));
    matches.into_iter().map(|(idx, _)| idx).collect()
}

fn contains_exact_tokens(text_lower: &str, query_words: &[String]) -> bool {
    query_words
        .iter()
        .all(|query_word| text_lower.split_whitespace().any(|word| word == query_word))
}

/// Search conversations through the full-context index.
pub fn search_full(
    conversations: &[Conversation],
    index: &FullSearchIndex,
    query: &str,
    now: DateTime<Local>,
) -> Vec<usize> {
    if let Some(exact_query) = exact_syntax_query(query) {
        return search_full_exact(conversations, index, exact_query, now);
    }

    match index {
        FullSearchIndex::Sqlite(index) => search_sqlite(conversations, index, query, false)
            .unwrap_or_else(|_| {
                let searchable = precompute_uncached_full_search_text(conversations);
                search(conversations, &searchable, query, now)
            }),
        FullSearchIndex::InMemory(searchable) => search(conversations, searchable, query, now),
    }
}

/// Search conversations through the full-context index using exact token matches.
pub fn search_full_exact(
    conversations: &[Conversation],
    index: &FullSearchIndex,
    query: &str,
    now: DateTime<Local>,
) -> Vec<usize> {
    match index {
        FullSearchIndex::Sqlite(index) => {
            let candidates =
                search_sqlite(conversations, index, query, true).unwrap_or_else(|_| {
                    let searchable = precompute_uncached_full_search_text(conversations);
                    search_exact(conversations, &searchable, query, now)
                });
            filter_exact_full_transcript_matches(conversations, candidates, query)
        }
        FullSearchIndex::InMemory(searchable) => {
            let candidates = search_exact(conversations, searchable, query, now);
            filter_exact_full_transcript_matches(conversations, candidates, query)
        }
    }
}

/// Message matches, newest session first, at most `limit`.
pub fn search_message_hits(
    conversations: &[Conversation],
    index: &FullSearchIndex,
    query: &str,
    scope: SearchScope,
    exact: bool,
    limit: usize,
    now: DateTime<Local>,
) -> Vec<MessageSearchHit> {
    let in_memory = || {
        let mut hits = search_message_hits_in_memory(conversations, query, scope, exact, now);
        hits.truncate(limit);
        hits
    };
    match index {
        FullSearchIndex::Sqlite(index) => {
            search_sqlite_messages(conversations, index, query, scope, exact, limit)
                .unwrap_or_else(|_| in_memory())
        }
        FullSearchIndex::InMemory(_) => in_memory(),
    }
}

fn search_message_hits_in_memory(
    conversations: &[Conversation],
    query: &str,
    scope: SearchScope,
    exact: bool,
    now: DateTime<Local>,
) -> Vec<MessageSearchHit> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }

    let normalized_query = normalize_for_search(query);
    let query_words: Vec<String> = normalized_query
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if query_words.is_empty() {
        return Vec::new();
    }

    let mut hits: Vec<(MessageSearchHit, DateTime<Local>)> = conversations
        .par_iter()
        .enumerate()
        .flat_map(|(conversation_index, conv)| {
            let query_words = query_words.clone();
            search_messages_for_conversation(conv)
                .into_iter()
                .filter(|message| scope.matches(message.role))
                .filter_map(move |message| {
                    let body = normalize_for_search(&message.text);
                    let matched = if exact {
                        contains_exact_tokens(&body, &query_words)
                    } else {
                        let words: Vec<&str> = query_words.iter().map(String::as_str).collect();
                        score_text(&body, &words, conv.timestamp, now) > 0.0
                    };
                    matched.then(|| {
                        (
                            MessageSearchHit {
                                conversation_index,
                                message_index: message.message_index,
                                role: message.role,
                                snippet: snippet_for_query(&message.text, &query_words),
                                score: 0.0,
                            },
                            conv.timestamp,
                        )
                    })
                })
                .collect::<Vec<_>>()
        })
        .collect();

    hits.sort_unstable_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.conversation_index.cmp(&b.0.conversation_index))
            .then_with(|| a.0.message_index.cmp(&b.0.message_index))
    });
    hits.into_iter().map(|(hit, _)| hit).collect()
}

fn search_sqlite_messages(
    conversations: &[Conversation],
    index: &SqliteSearchIndex,
    query: &str,
    scope: SearchScope,
    exact: bool,
    limit: usize,
) -> rusqlite::Result<Vec<MessageSearchHit>> {
    let suffix = if exact { "" } else { "*" };
    let Some(plan) = fts_query_plan(query.trim(), suffix) else {
        return Ok(Vec::new());
    };
    let mut filter = fts_filter("message_fts", "message_text", plan);
    if let Some(scope_sql) = scope.sql_filter() {
        filter.where_sql.push_str(" AND ");
        filter.where_sql.push_str(scope_sql);
    }
    let FtsFilter {
        where_sql,
        args,
        rank_sql,
        fts_join_sql,
    } = filter;

    let conn = Connection::open_with_flags(&index.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare(&format!(
        "
        SELECT message_meta.id, message_meta.session, message_meta.message_index,
            message_meta.role, {rank_sql} AS rank
        FROM message_text
        JOIN message_meta ON message_meta.id = message_text.id
        {fts_join_sql}
        WHERE {where_sql}
        ORDER BY rank, message_meta.id
        "
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, f64>(4)?,
        ))
    })?;

    let mut hits = Vec::new();
    for row in rows {
        let (rowid, session, message_index, role, score) = row?;
        let Some(&conversation_index) = index.rowid_to_index.get(&session) else {
            continue;
        };
        hits.push((
            rowid,
            MessageSearchHit {
                conversation_index,
                message_index: message_index.try_into().unwrap_or(0),
                role: SearchRole::from_str(&role).unwrap_or(SearchRole::Tool),
                snippet: String::new(),
                score,
            },
        ));
    }

    hits.sort_unstable_by(|(_, a), (_, b)| {
        conversations[b.conversation_index]
            .timestamp
            .cmp(&conversations[a.conversation_index].timestamp)
            .then_with(|| {
                a.score
                    .partial_cmp(&b.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.conversation_index.cmp(&b.conversation_index))
            .then_with(|| a.message_index.cmp(&b.message_index))
    });
    hits.truncate(limit);
    fill_snippets(&conn, conversations, &mut hits, query, exact)?;

    Ok(hits.into_iter().map(|(_, hit)| hit).collect())
}

/// The index has the text of user and assistant messages only. For tool
/// messages, read the session file, one time for each session.
fn fill_snippets(
    conn: &Connection,
    conversations: &[Conversation],
    hits: &mut [(i64, MessageSearchHit)],
    query: &str,
    exact: bool,
) -> rusqlite::Result<()> {
    let words = snippet_words(query);
    let mut from_file: BTreeMap<usize, Vec<&mut MessageSearchHit>> = BTreeMap::new();
    let mut stmt = conn.prepare("SELECT body FROM message_text WHERE id = ?1")?;
    for (rowid, hit) in hits {
        match stmt.query_row([*rowid], |row| row.get::<_, Option<String>>(0))? {
            Some(body) => hit.snippet = highlighted_snippet(&body, &words, exact),
            None => from_file
                .entry(hit.conversation_index)
                .or_default()
                .push(hit),
        }
    }

    from_file
        .into_par_iter()
        .for_each(|(conversation_index, hits)| {
            let messages = search_messages_for_conversation(&conversations[conversation_index]);
            for hit in hits {
                if let Some(message) = messages.get(hit.message_index) {
                    let body = normalize_for_index_body(&message.text);
                    hit.snippet = highlighted_snippet(&body, &words, exact);
                }
            }
        });
    Ok(())
}

fn filter_exact_full_transcript_matches(
    conversations: &[Conversation],
    candidates: Vec<usize>,
    query: &str,
) -> Vec<usize> {
    let Some(query_words) = exact_query_words(query) else {
        return candidates;
    };

    candidates
        .into_iter()
        .filter(|&idx| {
            let text_lower = full_transcript_text_lower(&conversations[idx]);
            contains_exact_tokens(&text_lower, &query_words)
        })
        .collect()
}

fn exact_query_words(query: &str) -> Option<Vec<String>> {
    let normalized = normalize_for_search(query);
    let query_words: Vec<String> = normalized.split_whitespace().map(String::from).collect();
    (!query_words.is_empty()).then_some(query_words)
}

fn exact_syntax_query(query: &str) -> Option<&str> {
    let query = query.trim();
    let exact_query = query.strip_prefix('\'')?.trim();
    (!exact_query.is_empty()).then_some(exact_query)
}

fn full_transcript_text_lower(conv: &Conversation) -> String {
    if !conv.full_text.is_empty() {
        return normalize_for_search(&conv.full_text);
    }

    let modified = std::fs::metadata(&conv.path)
        .and_then(|metadata| metadata.modified())
        .ok();
    hydrate_full_conversation(conv, modified)
        .map(|parsed| normalize_for_search(&parsed.full_text))
        .unwrap_or_default()
}

fn search_sqlite(
    conversations: &[Conversation],
    index: &SqliteSearchIndex,
    query: &str,
    exact: bool,
) -> rusqlite::Result<Vec<usize>> {
    let suffix = if exact { "" } else { "*" };
    let Some(plan) = fts_query_plan(query.trim(), suffix) else {
        return Ok((0..conversations.len()).collect());
    };
    let FtsFilter {
        where_sql,
        args,
        rank_sql,
        fts_join_sql,
    } = fts_filter("session_fts", "session_meta", plan);

    let conn = Connection::open_with_flags(&index.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare(&format!(
        "
        SELECT session_meta.id, {rank_sql} AS rank
        FROM session_meta
        {fts_join_sql}
        WHERE {where_sql}
        ORDER BY rank, session_meta.id
        "
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
    })?;

    let mut scored = Vec::new();
    for row in rows {
        let (rowid, rank) = row?;
        let Some(&idx) = index.rowid_to_index.get(&rowid) else {
            continue;
        };
        scored.push((idx, rank, conversations[idx].timestamp));
    }

    scored.sort_unstable_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });

    Ok(scored.into_iter().map(|(idx, _, _)| idx).collect())
}

struct FtsQueryPlan {
    match_query: Option<String>,
    literal_terms: Vec<String>,
}

fn fts_query_plan(query: &str, suffix: &str) -> Option<FtsQueryPlan> {
    let (word_terms, literal_terms) = query_terms(query);
    if word_terms.is_empty() && literal_terms.is_empty() {
        return None;
    }

    let match_query = if word_terms.is_empty() {
        None
    } else {
        Some(
            word_terms
                .iter()
                .map(|term| quoted_fts_term(term, suffix))
                .collect::<Vec<_>>()
                .join(" AND "),
        )
    };

    Some(FtsQueryPlan {
        match_query,
        literal_terms,
    })
}

fn query_terms(query: &str) -> (Vec<String>, Vec<String>) {
    let mut word_terms = Vec::new();
    let mut literal_terms = Vec::new();
    let normalized_query = normalize_for_index_body(query);

    for term in normalized_query.split_whitespace() {
        let normalized = normalize_for_search(term);
        let words: Vec<String> = normalized
            .split_whitespace()
            .filter(|word| word.chars().any(char::is_alphanumeric))
            .map(str::to_string)
            .collect();
        if words.is_empty() {
            literal_terms.push(term.to_string());
        } else {
            word_terms.extend(words);
        }
    }

    (word_terms, literal_terms)
}

fn quoted_fts_term(term: &str, suffix: &str) -> String {
    format!("\"{}\"{}", term.replace('"', "\"\""), suffix)
}

struct FtsFilter {
    where_sql: String,
    args: Vec<String>,
    rank_sql: String,
    fts_join_sql: String,
}

/// Words go to the FTS table. Literal terms go to `symbols` in `symbol_table`,
/// because the FTS table does not hold the text. A plan has at least one term.
fn fts_filter(fts_table: &str, symbol_table: &str, plan: FtsQueryPlan) -> FtsFilter {
    let mut clauses = Vec::new();
    let mut args = Vec::new();
    let mut rank_sql = "0.0".to_string();
    let mut fts_join_sql = String::new();

    if let Some(match_query) = plan.match_query {
        clauses.push(format!("{fts_table} MATCH ?"));
        args.push(match_query);
        rank_sql = format!("bm25({fts_table})");
        fts_join_sql = format!("JOIN {fts_table} ON {fts_table}.rowid = {symbol_table}.id");
    }

    for term in plan.literal_terms {
        clauses.push(format!("{symbol_table}.symbols LIKE ? ESCAPE '\\'"));
        args.push(format!("%{}%", escape_like(&term)));
    }

    FtsFilter {
        where_sql: clauses.join(" AND "),
        args,
        rank_sql,
        fts_join_sql,
    }
}

fn escape_like(term: &str) -> String {
    let mut escaped = String::with_capacity(term.len());
    for ch in term.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn clean_snippet(snippet: &str) -> String {
    snippet
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Query words, split in the same way as the FTS tokenizer splits them.
fn snippet_words(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// Text around the first match, with each matched word in brackets.
fn highlighted_snippet(body: &str, words: &[String], exact: bool) -> String {
    const WORDS_BEFORE: usize = 4;
    const WORDS_TOTAL: usize = 16;
    const MAX_BYTES_BEFORE: usize = 60;

    let mut tokens: Vec<(usize, &str)> = Vec::new();
    let mut first_match = None;
    let mut offset = 0;
    for piece in body.split_inclusive(|ch: char| !ch.is_alphanumeric()) {
        let token = piece.trim_end_matches(|ch: char| !ch.is_alphanumeric());
        if !token.is_empty() {
            if first_match.is_none() && is_snippet_match(token, words, exact) {
                first_match = Some(tokens.len());
            }
            tokens.push((offset, token));
            if first_match.is_some_and(|first| tokens.len() > first + WORDS_TOTAL) {
                break;
            }
        }
        offset += piece.len();
    }

    let first = first_match.unwrap_or(0);
    let mut start = first.saturating_sub(WORDS_BEFORE);
    while start < first && tokens[first].0 - tokens[start].0 > MAX_BYTES_BEFORE {
        start += 1;
    }
    let end = (start + WORDS_TOTAL).min(tokens.len());

    let mut position = if start == 0 { 0 } else { tokens[start].0 };
    let mut snippet = String::new();
    if start > 0 {
        snippet.push_str("...");
    }
    for (offset, token) in &tokens[start..end] {
        snippet.push_str(&body[position..*offset]);
        if is_snippet_match(token, words, exact) {
            snippet.push_str(&format!("[{token}]"));
        } else {
            snippet.push_str(token);
        }
        position = offset + token.len();
    }
    if end < tokens.len() {
        snippet.push_str("...");
    } else {
        snippet.push_str(&body[position..]);
    }
    clean_snippet(&snippet)
}

fn is_snippet_match(token: &str, words: &[String], exact: bool) -> bool {
    words.iter().any(|word| {
        if exact {
            token == word
        } else {
            token.starts_with(word.as_str())
        }
    })
}

fn snippet_for_query(text: &str, query_words: &[String]) -> String {
    let compact = clean_snippet(text);
    if compact.is_empty() {
        return String::new();
    }

    let lower = compact.to_lowercase();
    let first_match = query_words
        .iter()
        .filter(|word| !word.is_empty())
        .filter_map(|word| lower.find(word))
        .min()
        .unwrap_or(0);

    let start = compact[..first_match]
        .char_indices()
        .rev()
        .nth(40)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let end = compact[first_match..]
        .char_indices()
        .nth(120)
        .map(|(idx, _)| first_match + idx)
        .unwrap_or(compact.len());

    let mut snippet = String::new();
    if start > 0 {
        snippet.push_str("...");
    }
    snippet.push_str(&compact[start..end]);
    if end < compact.len() {
        snippet.push_str("...");
    }
    snippet
}

/// Score a conversation based on word prefix matching and recency.
/// Each query word must be a prefix of at least one word in the text (AND logic).
fn score_text(
    text_lower: &str,
    query_words: &[&str],
    timestamp: DateTime<Local>,
    now: DateTime<Local>,
) -> f64 {
    if query_words.is_empty() {
        return 0.0;
    }

    // Fast rejection: if a query word isn't present as substring, skip
    for &qw in query_words {
        if !text_lower.contains(qw) {
            return 0.0;
        }
    }

    // Single-pass word matching with prefix match
    let mut matched = vec![false; query_words.len()];
    let mut remaining = query_words.len();

    for text_word in text_lower.split_whitespace() {
        for (i, &qw) in query_words.iter().enumerate() {
            if !matched[i] && text_word.starts_with(qw) {
                matched[i] = true;
                remaining -= 1;
                if remaining == 0 {
                    return (query_words.len() as f64) * recency_multiplier(timestamp, now);
                }
            }
        }
    }

    0.0
}

/// Calculate recency multiplier based on age
fn recency_multiplier(timestamp: DateTime<Local>, now: DateTime<Local>) -> f64 {
    let age = now.signed_duration_since(timestamp);

    if age < Duration::zero() {
        return 3.0;
    }

    if age < Duration::days(1) {
        3.0
    } else if age < Duration::days(7) {
        2.0
    } else if age < Duration::days(30) {
        1.5
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Conversation, SessionSource};
    use std::io::Seek;
    use std::io::Write;
    use std::path::PathBuf;
    use tempfile::{tempdir, NamedTempFile};

    fn conversation(
        source: SessionSource,
        path: PathBuf,
        preview: &str,
        full_text: &str,
    ) -> Conversation {
        let timestamp = Local::now();
        Conversation {
            path,
            source,
            session_id: "session-id".to_string(),
            timestamp,
            preview: preview.to_string(),
            full_text: full_text.to_string(),
            directory_name: Some("directory".to_string()),
            cwd: None,
            message_count: 1,
            model: None,
            total_tokens: 0,
            duration_minutes: None,
            summary: None,
            custom_title: None,
            git_branch: None,
            subagent_name: None,
            hierarchy_root_id: None,
            hierarchy_has_children: false,
            hierarchy_has_next_sibling: false,
            hierarchy_marker: None,
            hierarchy_depth: 0,
            hierarchy_order: 0,
            hierarchy_sort_timestamp: timestamp,
        }
    }

    fn write_codex_jsonl(file: &mut NamedTempFile, lines: &[&str]) {
        file.as_file_mut().set_len(0).unwrap();
        file.as_file_mut().rewind().unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        file.as_file_mut().sync_all().unwrap();
    }

    fn codex_jsonl(lines: &[&str]) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        write_codex_jsonl(&mut file, lines);
        file
    }

    fn claude_jsonl(lines: &[&str]) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        file
    }

    #[test]
    fn precompute_search_text_includes_preview_for_lightweight_rows() {
        let conversations = vec![conversation(
            SessionSource::Codex,
            PathBuf::from("session.jsonl"),
            "Visible preview text",
            "",
        )];
        let searchable = precompute_search_text(&conversations);

        let results = search(&conversations, &searchable, "visible", Local::now());

        assert_eq!(results, vec![0]);
    }

    #[test]
    fn exact_search_requires_whole_tokens() {
        let conversations = vec![
            conversation(
                SessionSource::Codex,
                PathBuf::from("first.jsonl"),
                "pup command",
                "",
            ),
            conversation(
                SessionSource::Codex,
                PathBuf::from("second.jsonl"),
                "puppet config",
                "",
            ),
        ];
        let searchable = precompute_search_text(&conversations);

        let fuzzy_results = search(&conversations, &searchable, "pup", Local::now());
        let exact_results = search_exact(&conversations, &searchable, "pup", Local::now());

        assert_eq!(fuzzy_results.len(), 2);
        assert!(fuzzy_results.contains(&0));
        assert!(fuzzy_results.contains(&1));
        assert_eq!(exact_results, vec![0]);
    }

    #[test]
    fn exact_search_can_use_query_syntax() {
        let conversations = vec![
            conversation(
                SessionSource::Codex,
                PathBuf::from("first.jsonl"),
                "pup command",
                "",
            ),
            conversation(
                SessionSource::Codex,
                PathBuf::from("second.jsonl"),
                "puppet config",
                "",
            ),
        ];
        let searchable = precompute_search_text(&conversations);

        assert_eq!(
            search(&conversations, &searchable, "'pup", Local::now()),
            vec![0]
        );
    }

    #[test]
    fn full_search_index_finds_codex_body_terms_with_sqlite_fts() {
        let file = codex_jsonl(&[
            r#"{"timestamp":"2026-05-21T20:00:00Z","type":"session_meta","payload":{"id":"session-id","cwd":"/tmp/directory"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Visible preview"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"Hidden needle context"}}"#,
        ]);
        let conversations = vec![conversation(
            SessionSource::Codex,
            file.path().to_path_buf(),
            "Visible preview",
            "",
        )];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);
        let results = search_full(&conversations, &index, "needle", Local::now());

        assert_eq!(results, vec![0]);
        assert!(index_path.exists());
    }

    #[test]
    fn full_search_results_are_newest_first_even_when_older_match_ranks_higher() {
        let now = Local::now();
        let older_file = NamedTempFile::new().unwrap();
        let newer_file = NamedTempFile::new().unwrap();
        let mut older = conversation(
            SessionSource::Codex,
            older_file.path().to_path_buf(),
            "needle needle needle needle needle",
            "needle needle needle needle needle",
        );
        older.session_id = "older".to_string();
        older.timestamp = now - Duration::days(2);
        older.hierarchy_sort_timestamp = older.timestamp;
        let mut newer = conversation(
            SessionSource::Codex,
            newer_file.path().to_path_buf(),
            "needle",
            "needle",
        );
        newer.session_id = "newer".to_string();
        newer.timestamp = now - Duration::minutes(1);
        newer.hierarchy_sort_timestamp = newer.timestamp;
        let conversations = vec![older, newer];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);

        assert_eq!(
            search_full(&conversations, &index, "needle", now),
            vec![1, 0]
        );
    }

    #[test]
    fn full_search_quotes_fts_reserved_terms() {
        let file = codex_jsonl(&[
            r#"{"timestamp":"2026-05-21T20:00:00Z","type":"session_meta","payload":{"id":"session-id","cwd":"/tmp/directory"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"AND OR NOT NEAR are literal words"}}"#,
        ]);
        let conversations = vec![conversation(
            SessionSource::Codex,
            file.path().to_path_buf(),
            "reserved words",
            "",
        )];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);

        assert_eq!(
            search_full(&conversations, &index, "AND OR NOT NEAR", Local::now()),
            vec![0]
        );
    }

    #[test]
    fn full_search_uses_literal_fallback_for_symbol_terms() {
        let file = NamedTempFile::new().unwrap();
        let conversations = vec![conversation(
            SessionSource::Codex,
            file.path().to_path_buf(),
            "symbols",
            "Wildcard marker * appears here",
        )];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);

        assert_eq!(
            search_full(&conversations, &index, "*", Local::now()),
            vec![0]
        );
    }

    #[test]
    fn message_search_scope_separates_transcript_from_tools() {
        let file = codex_jsonl(&[
            r#"{"timestamp":"2026-05-21T20:00:00Z","type":"session_meta","payload":{"id":"session-id","cwd":"/tmp/directory"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Visible transcript"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:02Z","type":"response_item","payload":{"type":"function_call","name":"js","arguments":"{\"code\":\"launch-script-name\"}"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:03Z","type":"response_item","payload":{"type":"function_call_output","output":"hidden-tool-needle"}}"#,
        ]);
        let conversations = vec![conversation(
            SessionSource::Codex,
            file.path().to_path_buf(),
            "Visible transcript",
            "",
        )];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);
        let visible = search_message_hits(
            &conversations,
            &index,
            "hidden-tool-needle",
            SearchScope::Visible,
            false,
            usize::MAX,
            Local::now(),
        );
        let tools = search_message_hits(
            &conversations,
            &index,
            "hidden-tool-needle",
            SearchScope::Tools,
            false,
            usize::MAX,
            Local::now(),
        );

        assert!(visible.is_empty());
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].role, SearchRole::ToolOutput);
        assert!(tools[0].snippet.contains("hidden"));

        let script_hits = search_message_hits(
            &conversations,
            &index,
            "launch-script-name",
            SearchScope::Tools,
            false,
            usize::MAX,
            Local::now(),
        );
        assert_eq!(script_hits.len(), 1);
    }

    #[test]
    fn full_exact_search_uses_sqlite_without_prefix_matches() {
        let first = NamedTempFile::new().unwrap();
        let second = NamedTempFile::new().unwrap();
        let third = NamedTempFile::new().unwrap();
        let conversations = vec![
            conversation(
                SessionSource::Codex,
                first.path().to_path_buf(),
                "first",
                "pup command trace",
            ),
            conversation(
                SessionSource::Codex,
                second.path().to_path_buf(),
                "second",
                "puppet command trace",
            ),
            conversation(
                SessionSource::Codex,
                third.path().to_path_buf(),
                "pup metadata only",
                "unrelated command trace",
            ),
        ];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);

        let fuzzy_results = search_full(&conversations, &index, "pup", Local::now());
        assert_eq!(fuzzy_results.len(), 3);
        assert!(fuzzy_results.contains(&0));
        assert!(fuzzy_results.contains(&1));
        assert!(fuzzy_results.contains(&2));
        assert_eq!(
            search_full_exact(&conversations, &index, "pup", Local::now()),
            vec![0]
        );
    }

    #[test]
    fn full_exact_search_can_use_query_syntax() {
        let first = NamedTempFile::new().unwrap();
        let second = NamedTempFile::new().unwrap();
        let conversations = vec![
            conversation(
                SessionSource::Codex,
                first.path().to_path_buf(),
                "first",
                "pup command trace",
            ),
            conversation(
                SessionSource::Codex,
                second.path().to_path_buf(),
                "second",
                "puppet command trace",
            ),
        ];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);

        assert_eq!(
            search_full(&conversations, &index, "'pup", Local::now()),
            vec![0]
        );
    }

    #[test]
    fn full_search_index_hydrates_lightweight_claude_body_terms() {
        let file = claude_jsonl(&[
            r#"{"type":"user","timestamp":"2026-05-21T20:00:01Z","cwd":"/tmp/project","message":{"role":"user","content":"Visible preview"}}"#,
            r#"{"type":"assistant","timestamp":"2026-05-21T20:00:02Z","message":{"role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Hidden needle context"}]}}"#,
        ]);
        let conversations = vec![conversation(
            SessionSource::Claude,
            file.path().to_path_buf(),
            "Visible preview",
            "",
        )];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);
        let results = search_full(&conversations, &index, "hidden needle", Local::now());

        assert_eq!(results, vec![0]);
    }

    #[test]
    fn full_search_index_reindexes_changed_files() {
        let mut file = codex_jsonl(&[
            r#"{"timestamp":"2026-05-21T20:00:00Z","type":"session_meta","payload":{"id":"session-id","cwd":"/tmp/directory"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Visible preview"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"First needle context"}}"#,
        ]);
        let conversations = vec![conversation(
            SessionSource::Codex,
            file.path().to_path_buf(),
            "Visible preview",
            "",
        )];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);
        assert_eq!(
            search_full(&conversations, &index, "first needle", Local::now()),
            vec![0]
        );

        write_codex_jsonl(
            &mut file,
            &[
                r#"{"timestamp":"2026-05-21T20:00:00Z","type":"session_meta","payload":{"id":"session-id","cwd":"/tmp/directory"}}"#,
                r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Visible preview"}}"#,
                r#"{"timestamp":"2026-05-21T20:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"Second needle context with more bytes"}}"#,
            ],
        );

        let index = precompute_full_search_index_with_db_path(&conversations, &index_path);

        assert_eq!(
            search_full(&conversations, &index, "second needle", Local::now()),
            vec![0]
        );
        assert!(search_full(&conversations, &index, "first needle", Local::now()).is_empty());
    }

    #[test]
    fn full_search_index_keeps_rows_outside_current_filter_scope() {
        let first = codex_jsonl(&[
            r#"{"timestamp":"2026-05-21T20:00:00Z","type":"session_meta","payload":{"id":"first-session","cwd":"/tmp/directory-a"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Visible first"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"Alpha needle context"}}"#,
        ]);
        let second = codex_jsonl(&[
            r#"{"timestamp":"2026-05-21T20:00:00Z","type":"session_meta","payload":{"id":"second-session","cwd":"/tmp/directory-b"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Visible second"}}"#,
            r#"{"timestamp":"2026-05-21T20:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"Beta needle context"}}"#,
        ]);
        let all_conversations = vec![
            conversation(
                SessionSource::Codex,
                first.path().to_path_buf(),
                "Visible first",
                "",
            ),
            conversation(
                SessionSource::Codex,
                second.path().to_path_buf(),
                "Visible second",
                "",
            ),
        ];
        let filtered_conversations = vec![all_conversations[0].clone()];
        let cache_dir = tempdir().unwrap();
        let index_path = cache_dir.path().join("search-index.sqlite");

        precompute_full_search_index_with_db_path(&all_conversations, &index_path);
        precompute_full_search_index_with_db_path(&filtered_conversations, &index_path);

        let conn = Connection::open(&index_path).unwrap();
        let meta = read_sqlite_meta(&conn).unwrap();
        assert!(meta.contains_key(&first.path().to_string_lossy().to_string()));
        assert!(meta.contains_key(&second.path().to_string_lossy().to_string()));
    }

    fn message_ids(db_path: &Path) -> Vec<i64> {
        let conn = Connection::open(db_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM message_meta ORDER BY message_index")
            .unwrap();
        let ids = stmt.query_map([], |row| row.get(0)).unwrap();
        ids.collect::<rusqlite::Result<_>>().unwrap()
    }

    fn tool_output_line(output: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-05-21T20:00:03Z","type":"response_item","payload":{{"type":"function_call_output","output":"{output}"}}}}"#
        )
    }

    const USER_LINE: &str = r#"{"timestamp":"2026-05-21T20:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Visible transcript"}}"#;

    #[test]
    fn index_does_not_store_tool_output_text() {
        let output = tool_output_line("secretneedle -> done");
        let file = codex_jsonl(&[USER_LINE, &output]);
        let conversations = vec![conversation(
            SessionSource::Codex,
            file.path().to_path_buf(),
            "Visible transcript",
            "",
        )];
        let cache_dir = tempdir().unwrap();
        let db_path = cache_dir.path().join("search-index.sqlite");
        let index = precompute_full_search_index_with_db_path(&conversations, &db_path);

        let conn = Connection::open(&db_path).unwrap();
        let stored: Vec<Option<String>> = conn
            .prepare("SELECT body FROM message_text ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(stored, vec![Some("visible transcript".to_string()), None]);

        // The snippet comes from the session file; symbols still match.
        for query in ["secretneedle", "->", "secretneedle ->"] {
            let hits = search_message_hits(
                &conversations,
                &index,
                query,
                SearchScope::Tools,
                false,
                usize::MAX,
                Local::now(),
            );
            assert_eq!(hits.len(), 1, "{query}");
            assert!(hits[0].snippet.contains("secretneedle"), "{query}");
        }
    }

    #[test]
    fn append_keeps_the_indexed_messages() {
        let first = tool_output_line("alpha");
        let second = tool_output_line("beta");
        let changed = tool_output_line("gamma");
        let mut file = codex_jsonl(&[USER_LINE, &first]);
        let conversations = vec![conversation(
            SessionSource::Codex,
            file.path().to_path_buf(),
            "Visible transcript",
            "",
        )];
        let cache_dir = tempdir().unwrap();
        let db_path = cache_dir.path().join("search-index.sqlite");
        let count = |index: &FullSearchIndex, query: &str| {
            search_message_hits(
                &conversations,
                index,
                query,
                SearchScope::All,
                false,
                usize::MAX,
                Local::now(),
            )
            .len()
        };

        precompute_full_search_index_with_db_path(&conversations, &db_path);
        let before = message_ids(&db_path);

        write_codex_jsonl(&mut file, &[USER_LINE, &first, &second]);
        let index = precompute_full_search_index_with_db_path(&conversations, &db_path);
        let after = message_ids(&db_path);
        assert_eq!(after.len(), 3);
        assert_eq!(after[..2], before[..]);
        assert_eq!(count(&index, "beta"), 1);

        // A shorter, different file removes the rows that no longer apply.
        write_codex_jsonl(&mut file, &[USER_LINE, &changed]);
        let index = precompute_full_search_index_with_db_path(&conversations, &db_path);
        assert_eq!(message_ids(&db_path).len(), 2);
        assert_eq!(count(&index, "alpha"), 0);
        assert_eq!(count(&index, "beta"), 0);
        assert_eq!(count(&index, "gamma"), 1);
    }

    #[test]
    fn deleted_session_files_leave_the_index_and_free_the_disk() {
        let words: Vec<String> = (0..400_000).map(|n| format!("word{n}")).collect();
        let lines: Vec<String> = words
            .chunks(5_000)
            .map(|c| tool_output_line(&c.join(" ")))
            .collect();
        let large = codex_jsonl(&lines.iter().map(String::as_str).collect::<Vec<_>>());
        let small = codex_jsonl(&[USER_LINE]);
        let conversations: Vec<Conversation> = [&large, &small]
            .map(|file| {
                conversation(
                    SessionSource::Codex,
                    file.path().to_path_buf(),
                    "Visible transcript",
                    "",
                )
            })
            .into();
        let cache_dir = tempdir().unwrap();
        let db_path = cache_dir.path().join("search-index.sqlite");
        precompute_full_search_index_with_db_path(&conversations, &db_path);
        let full_size = fs::metadata(&db_path).unwrap().len();

        // The deleted session is not in the list that the app passes.
        large.close().unwrap();
        precompute_full_search_index_with_db_path(&conversations[1..], &db_path);

        assert_eq!(message_ids(&db_path).len(), 1);
        let size = fs::metadata(&db_path).unwrap().len();
        assert!(size < full_size / 4, "{size} of {full_size}");
    }

    #[test]
    fn upgrade_removes_only_the_legacy_indexes() {
        let cache_dir = tempdir().unwrap();
        let path = |name: &str| cache_dir.path().join(name);
        for name in [
            "search-index-v4.sqlite",
            "search-index-v4.sqlite-wal",
            "startup-index.sqlite",
        ] {
            fs::write(path(name), "").unwrap();
        }

        precompute_full_search_index_with_db_path(&[], &path(SEARCH_INDEX_FILE));

        assert!(!path("search-index-v4.sqlite").exists());
        assert!(!path("search-index-v4.sqlite-wal").exists());
        assert!(path("startup-index.sqlite").exists());
        assert!(path(SEARCH_INDEX_FILE).exists());
    }

    #[test]
    fn symbol_runs_are_distinct_and_have_no_nul() {
        assert_eq!(symbol_runs("a -> b->c \0=> d_e"), "-> => _");
        assert_eq!(symbol_runs("only words"), "");
    }

    #[test]
    fn batches_are_bounded_but_never_empty() {
        let limit = INDEX_BATCH_BYTES as i64;
        assert_eq!(batch_len([limit * 4, 1].into_iter()), 1);
        assert_eq!(batch_len([limit / 2, limit / 2, 1].into_iter()), 2);
        assert_eq!(batch_len([1, 2, 3].into_iter()), 3);
    }

    #[test]
    fn snippet_marks_matches_and_stays_short() {
        let words = snippet_words("Needle");
        assert_eq!(
            highlighted_snippet("a b c d e f needles, x", &words, false),
            "...c d e f [needles], x"
        );
        assert_eq!(highlighted_snippet("needles x", &words, true), "needles x");
        let long = format!("{} שלום needle", "x".repeat(5_000));
        assert_eq!(
            highlighted_snippet(&long, &words, false),
            "...שלום [needle]"
        );
        assert_eq!(highlighted_snippet("", &words, false), "");
        assert_eq!(highlighted_snippet("->", &[], false), "->");
    }
}
