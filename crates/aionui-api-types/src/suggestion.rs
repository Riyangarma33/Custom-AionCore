//! Disposable recommendation transport. Never stored as conversation artifacts/messages.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionOutcome {
    Ready,
    None,
    Failed,
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionProvenance {
    Model,
    Fallback,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationSuggestionResponse {
    pub conversation_id: String,
    /// Process identity prevents accepting an event from a previous server process.
    pub epoch: String,
    pub source_message_id: Option<String>,
    pub source_revision: Option<String>,
    pub generation: u64,
    pub outcome: SuggestionOutcome,
    pub provenance: SuggestionProvenance,
    pub choices: Vec<String>,
    pub eligible: bool,
    pub cache_miss: bool,
    pub refreshing: bool,
    pub retry: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshConversationSuggestionsRequest {
    pub epoch: String,
    pub source_message_id: String,
    pub source_revision: String,
    pub generation: u64,
}
