#![forbid(unsafe_code)]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod godeye;
pub mod redact;
pub use godeye::*;
pub mod task;
pub mod team;
pub use task::*;
pub use team::*;

pub const PROTOCOL_VERSION: u32 = 1;
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub fn validate_name(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !value.is_empty()
            && value.len() <= 96
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
        "invalid identifier"
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct Scope {
    pub tenant: String,
    pub principal: String,
}
impl Scope {
    pub fn local() -> Self {
        Self {
            tenant: "default".into(),
            principal: "owner".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub provider_data: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub provider_data: Value,
}
impl Message {
    pub fn text(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: None,
            provider_data: Value::Null,
        }
    }
    pub fn tool(call: &ToolCall, result: &Value) -> Self {
        Self {
            role: "tool".into(),
            content: result.to_string(),
            tool_calls: vec![],
            tool_call_id: Some(call.id.clone()),
            provider_data: Value::Null,
        }
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct Usage {
    /// Every input token the provider processed, cached ones included.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Input tokens the provider read from its prompt cache (part of
    /// `input_tokens`), usually billed at a discount.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_read_tokens: u64,
    /// Input tokens the provider wrote to its prompt cache (part of
    /// `input_tokens`), billed at the cache-write price where one applies.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
}
fn is_zero(value: &u64) -> bool {
    *value == 0
}
impl Usage {
    /// Adds another call's usage to this one.
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Completion {
    pub text: String,
    pub calls: Vec<ToolCall>,
    pub usage: Usage,
    pub model: String,
    pub provider_data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Preflight,
    Context,
    Inference,
    Tools,
    AwaitingApproval,
    Finalizing,
    Completed,
    Failed,
    Interrupted,
}
impl TurnState {
    pub fn terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Interrupted)
    }
    pub fn permits(&self, next: &Self) -> bool {
        if self.terminal() {
            return false;
        }
        if matches!(next, Self::Failed | Self::Interrupted) {
            return true;
        }
        matches!(
            (self, next),
            (Self::Preflight, Self::Context)
                | (Self::Context, Self::Inference)
                | (Self::Inference, Self::Tools)
                | (Self::Inference, Self::Finalizing)
                | (Self::Tools, Self::AwaitingApproval)
                | (Self::AwaitingApproval, Self::Tools)
                | (Self::Tools, Self::Context)
                | (Self::Finalizing, Self::Completed)
        )
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Event {
    pub seq: i64,
    pub at: i64,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub kind: String,
    pub data: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Session {
    pub id: String,
    pub principal: String,
    pub workspace: String,
    pub created_at: i64,
}
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    #[default]
    Auto,
    Low,
    Medium,
    High,
    Xhigh,
}
impl EffortLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
    pub fn concrete(self) -> Self {
        if self == Self::Auto {
            Self::Medium
        } else {
            self
        }
    }
}
impl std::fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
impl std::str::FromStr for EffortLevel {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "low" => Self::Low,
            "medium" | "med" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::Xhigh,
            _ => anyhow::bail!("effort must be auto, low, medium, high or xhigh"),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    #[default]
    Normal,
    Illustration,
    /// Investigate and write the plan under `docs/plan/`, then ask for
    /// approval; nothing is built.
    Plan,
}
impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Illustration => "illustration",
            Self::Plan => "plan",
        }
    }
    /// A stored mode; an unknown value reads as normal.
    pub fn parse_stored(value: &str) -> Self {
        match value {
            "illustration" => Self::Illustration,
            "plan" => Self::Plan,
            _ => Self::Normal,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SessionPreferences {
    pub effort: EffortLevel,
    pub bridge: bool,
}
impl Default for SessionPreferences {
    fn default() -> Self {
        Self {
            effort: EffortLevel::Auto,
            bridge: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunRequest {
    pub session_id: Option<String>,
    pub workspace: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: EffortLevel,
    #[serde(default)]
    pub bridge: bool,
    #[serde(default)]
    pub mode: RunMode,
    #[serde(default)]
    pub execution: ExecutionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooperative: Option<CooperativeOptions>,
    /// Most the run may spend in US dollars, child agents included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_usd: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunResult {
    pub session_id: String,
    pub turn_id: String,
    pub text: String,
    pub usage: Usage,
    #[serde(default)]
    pub cost_usd: f64,
    /// Milliseconds spent waiting for the provider across all attempts.
    #[serde(default)]
    pub provider_ms: u64,
    /// Milliseconds spent inside tool execution.
    #[serde(default)]
    pub tool_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlatformEvent {
    pub external_id: String,
    pub platform: String,
    pub channel_id: String,
    pub sender_id: String,
    pub is_bot: bool,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub sha256: String,
    pub bytes: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Evidence {
    pub id: String,
    pub at: i64,
    pub category: String,
    pub source: String,
    pub source_sha256: String,
    pub offset: Option<u64>,
    pub description: String,
    pub previous_hash: String,
    pub hash: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_states_cannot_restart() {
        for state in [
            TurnState::Completed,
            TurnState::Failed,
            TurnState::Interrupted,
        ] {
            assert!(!state.permits(&TurnState::Inference));
        }
    }
    #[test]
    fn path_like_identifiers_rejected() {
        for s in ["../x", "", "/tmp", "a/b", "a\\b", "a.b"] {
            assert!(validate_name(s).is_err());
        }
    }
}
