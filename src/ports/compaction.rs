//! Compaction of conversation history under a token budget.
//!
//! History is the only thing a compactor may change. Instructions, skills,
//! rules and RAG sections live in `system_prompt` and are never truncated:
//! the caller builds them once and re-injects them byte-for-byte after
//! compaction. This port stays deliberately small — the caller decides
//! whether there is budget pressure, the compactor decides how much of the
//! oldest history to drop and what memory to hand back.

use crate::domain::models::ChatMessage;
use crate::services::redaction::args_hash_hex;
use async_trait::async_trait;

/// Deterministic SHA-256 over the canonical JSON of the bounded history's
/// role/content pairs. This is the compaction cache's history coordinate:
/// two turns that see the same window share a key (and reuse the summary),
/// while any change to the window — a shifted suffix, a different message —
/// misses instead of serving a stale summary. A monotonic turn counter cannot
/// do that: it changes on every turn, so the cache would never hit again.
///
/// `serde_json::Value` orders object keys, so the hash is stable regardless
/// of the struct's field order; the hex form matches the shared `args_hash_hex`
/// used for approval and idempotency bindings.
pub fn history_hash(history: &[ChatMessage]) -> String {
    let canonical = serde_json::to_value(history).expect("ChatMessage always serializes");
    args_hash_hex(&canonical)
}

/// Everything a compactor needs to decide which history to keep.
///
/// `conversation_id` and `history_hash` are the cache coordinates of this
/// compaction: a repeated window must be able to reuse a stored summary
/// instead of asking the summarizer again. `history_hash` is the hash of the
/// exact bounded history handed to the compactor, never a turn counter (which
/// changes on every turn) and never the history length (which saturates).
/// `conversation_id: None` / an empty hash means "no cache coordinate
/// available", the behaviour of every caller that predates the cache.
#[derive(Debug, Clone)]
pub struct CompactRequest {
    pub system_prompt: String,
    pub history: Vec<ChatMessage>,
    pub budget_tokens: u32,
    pub reserved_tokens: u32,
    pub conversation_id: Option<String>,
    pub history_hash: String,
}

/// The compacted history plus an optional summary of what was dropped.
#[derive(Debug, Clone)]
pub struct CompactResult {
    pub memory: Option<String>,
    pub history: Vec<ChatMessage>,
}

#[async_trait]
pub trait ContextCompactor: Send + Sync {
    /// Returns a named `Err` on failure; best-effort degradation is the
    /// caller's decision, not something hidden inside the port.
    async fn compact(&self, req: CompactRequest) -> Result<CompactResult, String>;
}
