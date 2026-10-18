use serde::Deserialize;

/// Top-level line in a Codex JSONL file.
///
/// The payload stays a `RawValue`: rollout lines carrying multi-megabyte tool
/// outputs are only structurally scanned unless a consumer actually
/// deserializes the payload for that line type.
#[derive(Debug, Deserialize)]
pub struct CodexLine {
    pub timestamp: String,
    #[serde(rename = "type")]
    pub line_type: String,
    pub payload: Box<serde_json::value::RawValue>,
}

#[derive(Debug, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub cli_version: Option<String>,
    #[serde(default)]
    pub git: Option<GitInfo>,
    #[serde(default)]
    #[allow(dead_code)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub source: Option<serde_json::Value>,
    #[serde(default)]
    pub thread_source: Option<String>,
    #[serde(default)]
    pub agent_nickname: Option<String>,
    #[serde(default)]
    pub agent_role: Option<String>,
    #[serde(default)]
    pub agent_path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GitInfo {
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub commit_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TurnContext {
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EventMsg {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub info: Option<TokenInfo>,
}

#[derive(Debug, Deserialize)]
pub struct TokenInfo {
    #[serde(default)]
    pub total_token_usage: Option<TokenUsage>,
}

#[derive(Debug, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    #[allow(dead_code)]
    pub input_tokens: u64,
    #[serde(default)]
    #[allow(dead_code)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Debug, Deserialize)]
pub struct ResponseItem {
    #[serde(rename = "type")]
    pub item_type: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Option<Vec<ContentPart>>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub arguments: Option<String>,
    #[serde(default)]
    pub output: Option<serde_json::Value>,
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default)]
    pub action: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    pub call_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ContentPart {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    pub part_type: String,
    #[serde(default)]
    pub text: Option<String>,
}
