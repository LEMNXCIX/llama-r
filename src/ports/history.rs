//! Conversation history and continuous-learning hooks.

use crate::domain::agent::Agent;
use crate::domain::models::ChatMessage;
use crate::domain::scope::AgentScope;
use crate::ports::rag::RagStore;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// Bound used by `get_history` when the caller passes `limit = 0`.
///
/// Zero is the legacy "no limit supplied" spelling, not "load the whole
/// thread": a long conversation must never be materialized in full. Callers
/// that want a different bound pass it explicitly.
pub const HISTORY_DEFAULT_LIMIT: usize = 200;

/// Page size used when a conversation listing omits `page_size`.
pub const CONVERSATIONS_PAGE_SIZE_DEFAULT: usize = 20;

/// Upper bound for a conversation listing's `page_size`.
pub const CONVERSATIONS_PAGE_SIZE_MAX: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationSummary {
    pub conversation_id: String,
    pub agent_qualified_id: String,
    pub summary: String,
    pub turn_count: u32,
}

/// Summary of a single conversation (for listing).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationRecord {
    pub id: String,
    pub agent_qualified_id: String,
    pub project_id: Option<String>,
    pub agent_id: String,
    pub turn_count: u32,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Full export of a conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationExport {
    pub record: ConversationRecord,
    pub messages: Vec<ExportMessage>,
    pub summaries: Vec<ExportSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportMessage {
    pub id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportSummary {
    pub id: String,
    pub turn_range_start: u32,
    pub turn_range_end: u32,
    pub summary_text: String,
    pub indexed_in_rag: bool,
    pub created_at: i64,
}

/// One cache value for the active-context compactor.
///
/// Memory **and** the compacted history must be stored together: on a hit the
/// assembler has to replay the exact suffix the compactor chose, not hand back
/// the original (bounded) history and defeat the token budget. SQLite persists
/// this as a single JSON blob in `summary_text`, so no schema migration is
/// needed; a row holding plain text from before this type existed is a miss.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionCacheEntry {
    pub memory: String,
    pub history: Vec<ChatMessage>,
}

/// Turns a slice of exported messages into a short summary.
///
/// The empty string is a valid, deliberate answer meaning "no summary": a
/// no-op summarizer returns `Ok(String::new())` rather than an error, so the
/// caller can treat "nothing to learn" as a normal outcome. An `Err` means the
/// summarizer itself failed and is logged as a best-effort warning by callers.
#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize(&self, messages: &[ExportMessage]) -> Result<String, String>;

    /// Stable, secret-free label for the concrete strategy.
    ///
    /// Production strategies override this with `ollama`, `chat-completions`,
    /// `opencode` or `noop`; test fakes inherit the `custom` default. It is a
    /// label only — no URL, credential or argument ever reaches it — so boot
    /// code and selection tests can identify a strategy without downcasting.
    fn strategy_name(&self) -> &'static str {
        "custom"
    }

    /// Whether this is the deliberately quiet strategy (no URL/key available).
    ///
    /// Defaults to `false`; only the real `NoopSummarizer` overrides it. Boot
    /// uses this to refuse pairing a no-op summarizer with the real
    /// `SummarizingCompactor`, which would silently drop old turns.
    fn is_noop(&self) -> bool {
        false
    }
}

#[async_trait]
pub trait ConversationStore: Send + Sync {
    async fn append_user(
        &self,
        conversation_id: Option<&str>,
        agent: &Agent,
        content: &str,
    ) -> Result<String, String>;

    async fn append_assistant(
        &self,
        conversation_id: Option<&str>,
        agent: &Agent,
        content: &str,
    ) -> Result<(), String>;

    /// Summarize and index a conversation's latest turns.
    ///
    /// `Some(id)` targets exactly that conversation (the turn that triggered
    /// the summary); `None` keeps the legacy "latest conversation for this
    /// agent" behaviour so older callers and adapters remain valid.
    async fn maybe_summarize_and_index(
        &self,
        conversation_id: Option<&str>,
        agent: &Agent,
        scope: &AgentScope,
        rag: Option<Arc<dyn RagStore>>,
    ) -> Result<Option<ConversationSummary>, String>;

    /// Record that a tool call finished, without the arguments.
    ///
    /// Only the tool name and its success flag are observable: no args are
    /// passed, so no secret can reach the persisted tool-event log.
    async fn append_tool_event(
        &self,
        conversation_id: &str,
        tool_name: &str,
        success: bool,
    ) -> Result<(), String>;

    /// Returns the N most recent messages for a conversation, ordered ASC.
    ///
    /// `limit = 0` means [`HISTORY_DEFAULT_LIMIT`] (a bounded default), never
    /// an unbounded read of the whole thread.
    async fn get_history(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>, String>;

    /// Lists conversations for an agent (latest first), paginated.
    async fn list_conversations(
        &self,
        agent_qualified_id: &str,
        page: usize,
        page_size: usize,
    ) -> Result<Vec<ConversationRecord>, String>;

    /// Gets a single conversation record by id.
    async fn get_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationRecord>, String>;

    /// The conversation's monotonic user-turn counter, if the store has one.
    ///
    /// Kept as a read-only capability; it is **no longer** a compaction cache
    /// coordinate. A counter changes on every turn, so keying the cache by it
    /// never produced a cross-turn hit. The assembler now hashes the bounded
    /// history itself. The default `None` lets lightweight stores and test
    /// fakes keep their old behaviour.
    async fn conversation_turn_count(&self, _conversation_id: &str) -> Result<Option<u32>, String> {
        Ok(None)
    }

    /// Deletes a conversation and all its messages (cascade).
    async fn delete_conversation(&self, conversation_id: &str) -> Result<(), String>;

    /// Export: full messages + summaries for a conversation.
    async fn export_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<ConversationExport, String>;

    /// Purge messages/conversations older than `retention_days`.
    ///
    /// `per_agent_days` overrides the global retention for the listed
    /// `agent_qualified_id`s; conversations not listed (or when the map is
    /// `None`) use the global value.
    async fn purge_old_conversations(
        &self,
        retention_days: u32,
        per_agent_days: Option<&HashMap<String, u32>>,
    ) -> Result<u64, String>;

    /// Cached context-compaction value for one window of a conversation.
    ///
    /// The key is `(conversation_id, budget_key, history_hash)`:
    /// `history_hash` is the deterministic hash of the exact bounded history
    /// the assembler is about to compact, so an identical window hits and a
    /// shifted one misses; `budget_key` prevents a changed context window from
    /// reusing a summary produced under a different budget. The value carries
    /// both the memory text and the *compacted* history, because a hit must
    /// honour the same token budget as a fresh compaction. The default is a
    /// permanent miss — test factories and stores that do not persist a cache
    /// keep their old behaviour without implementing a new method.
    async fn get_compaction_summary(
        &self,
        _conversation_id: &str,
        _history_hash: &str,
        _budget_key: &str,
    ) -> Result<Option<CompactionCacheEntry>, String> {
        Ok(None)
    }

    /// Store (or replace) a context-compaction value for this window.
    ///
    /// This is a different keyspace from `summaries`: those are the
    /// continuous-learning summaries indexed in RAG; these are cheap cache
    /// entries for the active-context compactor. The store is responsible for
    /// pruning these rows when the conversation is deleted or aged out.
    /// Default is a no-op.
    async fn put_compaction_summary(
        &self,
        _conversation_id: &str,
        _history_hash: &str,
        _budget_key: &str,
        _entry: &CompactionCacheEntry,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Fixed-text summarizer that records the messages it was handed.
    struct FakeSummarizer {
        text: String,
        captured: Arc<Mutex<Vec<Vec<ExportMessage>>>>,
    }

    impl FakeSummarizer {
        fn new(text: &str) -> Self {
            Self {
                text: text.to_string(),
                captured: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn captured(&self) -> Vec<Vec<ExportMessage>> {
            self.captured.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Summarizer for FakeSummarizer {
        async fn summarize(&self, messages: &[ExportMessage]) -> Result<String, String> {
            self.captured.lock().unwrap().push(messages.to_vec());
            Ok(self.text.clone())
        }
    }

    /// Deliberately quiet summarizer: an empty string means "no summary".
    struct NoopSummarizer;

    #[async_trait]
    impl Summarizer for NoopSummarizer {
        async fn summarize(&self, _messages: &[ExportMessage]) -> Result<String, String> {
            Ok(String::new())
        }
    }

    fn sample_messages() -> Vec<ExportMessage> {
        vec![
            ExportMessage {
                id: "m1".into(),
                role: "user".into(),
                content: "hello".into(),
                created_at: 1,
            },
            ExportMessage {
                id: "m2".into(),
                role: "assistant".into(),
                content: "hi".into(),
                created_at: 2,
            },
        ]
    }

    #[tokio::test]
    async fn fake_summarizer_returns_fixed_text_and_captures_messages() {
        let summarizer = FakeSummarizer::new("a concise summary");
        let messages = sample_messages();

        let out = summarizer.summarize(&messages).await.expect("summarize");

        assert_eq!(out, "a concise summary");

        let captured = summarizer.captured();
        assert_eq!(captured.len(), 1, "summarize must be called exactly once");
        let as_tuples: Vec<_> = captured[0]
            .iter()
            .map(|m| {
                (
                    m.id.as_str(),
                    m.role.as_str(),
                    m.content.as_str(),
                    m.created_at,
                )
            })
            .collect();
        assert_eq!(
            as_tuples,
            vec![("m1", "user", "hello", 1), ("m2", "assistant", "hi", 2)],
            "the summarizer must receive the exact messages it was handed"
        );
    }

    #[tokio::test]
    async fn noop_summarizer_returns_empty_string() {
        let summarizer = NoopSummarizer;

        let out = summarizer
            .summarize(&sample_messages())
            .await
            .expect("summarize");

        assert_eq!(out, "", "no summary means an empty string, not an error");
    }

    #[test]
    fn summarizer_can_be_held_as_a_trait_object() {
        let summarizer: Arc<dyn Summarizer> = Arc::new(NoopSummarizer);
        let _ = summarizer;
    }

    #[test]
    fn compaction_cache_entry_round_trips_memory_and_compacted_history() {
        let entry = CompactionCacheEntry {
            memory: "dropped old turns".to_string(),
            history: vec![ChatMessage {
                role: "user".to_string(),
                content: "newest question".to_string(),
            }],
        };

        let json = serde_json::to_string(&entry).expect("serialize");
        let decoded: CompactionCacheEntry = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(decoded.memory, entry.memory);
        assert_eq!(decoded.history[0].content, "newest question");
        assert!(
            serde_json::from_str::<CompactionCacheEntry>("plain text memory").is_err(),
            "a legacy plain-text summary must not decode as a cache entry"
        );
    }
}
