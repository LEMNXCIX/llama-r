//! SQLite adapter for conversation history and continuous learning.

use super::summarizer::{NoopSummarizer, OllamaSummarizer};
use crate::domain::agent::Agent;
use crate::domain::models::ChatMessage;
use crate::domain::scope::AgentScope;
use crate::ports::history::{
    CompactionCacheEntry, ConversationExport, ConversationRecord, ConversationStore,
    ConversationSummary, ExportMessage, ExportSummary, Summarizer, CONVERSATIONS_PAGE_SIZE_MAX,
    HISTORY_DEFAULT_LIMIT,
};
use crate::ports::rag::{RagStore, RagUpsert};
use async_trait::async_trait;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Schema of the additive active-context compaction cache. The whole cache
/// coordinate is the primary key: conversation, budget and the hash of the
/// bounded history. There is deliberately no FK to `conversations` (a cache
/// write must not fail because a conversation row is missing), so deletes and
/// retention purges prune this table explicitly.
const COMPACTION_SUMMARIES_DDL: &str = "
    CREATE TABLE IF NOT EXISTS compaction_summaries (
        conversation_id TEXT NOT NULL,
        budget_key      TEXT NOT NULL,
        history_hash    TEXT NOT NULL,
        summary_text    TEXT NOT NULL,
        created_at      INTEGER NOT NULL,
        PRIMARY KEY (conversation_id, budget_key, history_hash)
    );
";

pub struct SqliteConversationStore {
    // Gap-8 decision: one `std::sync::Mutex<Connection>` in WAL mode is the
    // whole concurrency story. Every store method does short, synchronous
    // SQLite work and the guard is always dropped before an `.await` (the async
    // `fn`s here have no await points at all), so a single lock cannot deadlock
    // a current-thread runtime and WAL lets readers coexist with the writer.
    // Deliberately no `tokio::sync::Mutex`, no `spawn_blocking`, no async
    // refactor: `concurrent_appends_keep_both_rows` pins that two independent
    // callers both land their rows.
    conn: Mutex<Connection>,
    /// Injected summary strategy. A `NoopSummarizer` is used when no provider
    /// speaks the Ollama wire format: conversations still persist, summaries
    /// are best-effort and simply skipped (empty string) in that case.
    summarizer: Arc<dyn Summarizer>,
}

impl SqliteConversationStore {
    /// Primary constructor: inject any summarizer strategy.
    pub fn with_summarizer(
        path: impl AsRef<Path>,
        summarizer: Arc<dyn Summarizer>,
    ) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("failed to open history db: {e}"))?;

        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .map_err(|e| format!("sqlite pragma error: {e}"))?;

        let store = Self {
            conn: Mutex::new(conn),
            summarizer,
        };

        store.run_migrations()?;
        Ok(store)
    }

    /// Open with an Ollama-wire summarizer. Kept for existing callers/tests.
    pub fn open(
        path: impl AsRef<Path>,
        ollama_url: impl Into<String>,
        summarizer_model: impl Into<String>,
    ) -> Result<Self, String> {
        Self::with_summarizer(
            path,
            Arc::new(OllamaSummarizer::new(ollama_url, summarizer_model)),
        )
    }

    /// Open with an optional summarizer endpoint, kept as a wrapper for the
    /// existing boot caller. `None` maps to the quiet `NoopSummarizer` rather
    /// than POSTing to a wrong/empty URL.
    pub fn open_with_summarizer(
        path: impl AsRef<Path>,
        summarizer: Option<(String, String)>,
    ) -> Result<Self, String> {
        let strategy: Arc<dyn Summarizer> = match summarizer {
            Some((url, model)) => Arc::new(OllamaSummarizer::new(url, model)),
            None => {
                tracing::warn!(
                    "history summaries disabled: no provider serves the Ollama summarizer endpoint; conversations still persist"
                );
                Arc::new(NoopSummarizer)
            }
        };
        Self::with_summarizer(path, strategy)
    }

    fn run_migrations(&self) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS conversations (
                id                TEXT PRIMARY KEY,
                agent_qualified_id TEXT NOT NULL,
                project_id        TEXT,
                agent_id          TEXT NOT NULL,
                turn_count        INTEGER NOT NULL DEFAULT 0,
                created_at        INTEGER NOT NULL,
                updated_at        INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id              TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                role            TEXT NOT NULL CHECK(role IN ('user', 'assistant', 'system')),
                content         TEXT NOT NULL,
                created_at      INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_messages_conv_created
                ON messages(conversation_id, created_at ASC);

            CREATE TABLE IF NOT EXISTS tool_events (
                id              TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                message_id      TEXT NOT NULL,
                tool_name       TEXT NOT NULL,
                tool_input      TEXT,
                tool_output     TEXT,
                success         INTEGER NOT NULL DEFAULT 1,
                created_at      INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS summaries (
                id              TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                agent_qualified_id TEXT NOT NULL,
                turn_range_start INTEGER NOT NULL,
                turn_range_end   INTEGER NOT NULL,
                summary_text    TEXT NOT NULL,
                indexed_in_rag  INTEGER NOT NULL DEFAULT 0,
                created_at      INTEGER NOT NULL
            );

            "#,
        )
        .map_err(|e| format!("migration error: {e}"))?;

        // The cache used to be keyed by a monotonic turn counter, which never
        // hit across turns. A database created before this fix still has that
        // table: rebuild it into the hash-keyed schema. Cache rows are
        // disposable and the old ones carry no history hash, so dropping them
        // is exactly "treat old rows as a miss" — no stale summary can be
        // served from a legacy row.
        let columns: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(compaction_summaries)")
                .map_err(|e| format!("migration pragma error: {e}"))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| format!("migration pragma query error: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("migration pragma row error: {e}"))?
        };
        let rebuild = !columns.is_empty() && !columns.iter().any(|name| name == "history_hash");
        if rebuild {
            conn.execute_batch(
                "ALTER TABLE compaction_summaries RENAME TO compaction_summaries_legacy;",
            )
            .map_err(|e| format!("migration rename error: {e}"))?;
        }
        conn.execute_batch(COMPACTION_SUMMARIES_DDL)
            .map_err(|e| format!("migration error: {e}"))?;
        if rebuild {
            conn.execute_batch("DROP TABLE compaction_summaries_legacy;")
                .map_err(|e| format!("migration cleanup error: {e}"))?;
        }

        Ok(())
    }

    fn ensure_conversation(
        &self,
        conversation_id: Option<&str>,
        agent: &Agent,
    ) -> Result<String, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;
        let now = chrono::Utc::now().timestamp();
        let agent_qid = agent.qualified_id();

        if let Some(cid) = conversation_id {
            if !cid.trim().is_empty() {
                let mut stmt = conn
                    .prepare("SELECT id FROM conversations WHERE id = ?1")
                    .map_err(|e| format!("db prepare error: {e}"))?;
                let exists = stmt
                    .exists(params![cid])
                    .map_err(|e| format!("db query error: {e}"))?;

                if exists {
                    return Ok(cid.to_string());
                }

                conn.execute(
                    "INSERT INTO conversations (id, agent_qualified_id, project_id, agent_id, turn_count, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
                    params![cid, agent_qid, agent.config.context_project.as_deref(), agent.id, now, now],
                )
                .map_err(|e| format!("db insert conversation error: {e}"))?;

                return Ok(cid.to_string());
            }
        }

        let new_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO conversations (id, agent_qualified_id, project_id, agent_id, turn_count, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
            params![new_id, agent_qid, agent.config.context_project.as_deref(), agent.id, now, now],
        )
        .map_err(|e| format!("db insert conversation error: {e}"))?;

        Ok(new_id)
    }

    /// Fetch the last `limit` messages of a conversation, oldest first, with
    /// their ids/timestamps intact so they can be handed to a `Summarizer` as
    /// `ExportMessage`s rather than re-derived from the `ChatMessage` view.
    fn recent_export_messages(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<ExportMessage>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT id, role, content, created_at FROM messages \
                 WHERE conversation_id = ?1 ORDER BY created_at ASC, rowid ASC",
            )
            .map_err(|e| format!("db prepare error: {e}"))?;
        let rows = stmt
            .query_map(params![conversation_id], |row| {
                Ok(ExportMessage {
                    id: row.get(0)?,
                    role: row.get(1)?,
                    content: row.get(2)?,
                    created_at: row.get(3)?,
                })
            })
            .map_err(|e| format!("db query map error: {e}"))?;

        let mut messages = Vec::new();
        for row in rows {
            messages.push(row.map_err(|e| format!("db row read error: {e}"))?);
        }
        if limit > 0 && messages.len() > limit {
            let start = messages.len() - limit;
            messages = messages.split_off(start);
        }
        Ok(messages)
    }
}

#[async_trait]
impl ConversationStore for SqliteConversationStore {
    async fn append_user(
        &self,
        conversation_id: Option<&str>,
        agent: &Agent,
        content: &str,
    ) -> Result<String, String> {
        let conv_id = self.ensure_conversation(conversation_id, agent)?;
        let msg_id = Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp();

        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, created_at) VALUES (?1, ?2, 'user', ?3, ?4)",
            params![msg_id, conv_id, content, now],
        )
        .map_err(|e| format!("db append user message error: {e}"))?;

        conn.execute(
            "UPDATE conversations SET turn_count = turn_count + 1, updated_at = ?1 WHERE id = ?2",
            params![now, conv_id],
        )
        .map_err(|e| format!("db update turn count error: {e}"))?;

        Ok(conv_id)
    }

    async fn append_assistant(
        &self,
        conversation_id: Option<&str>,
        agent: &Agent,
        content: &str,
    ) -> Result<(), String> {
        let conv_id = self.ensure_conversation(conversation_id, agent)?;
        let msg_id = Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp();

        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, created_at) VALUES (?1, ?2, 'assistant', ?3, ?4)",
            params![msg_id, conv_id, content, now],
        )
        .map_err(|e| format!("db append assistant message error: {e}"))?;

        conn.execute(
            "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
            params![now, conv_id],
        )
        .map_err(|e| format!("db update conversation time error: {e}"))?;

        Ok(())
    }

    async fn get_history(
        &self,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        // `0` is the legacy "no bound supplied" spelling; it must not turn
        // into an unbounded read of a long thread. `rowid` breaks timestamp
        // ties so the reversed rows stay in insertion order.
        let effective_limit = if limit == 0 {
            HISTORY_DEFAULT_LIMIT
        } else {
            limit.max(1)
        };
        let sql_limit = i64::try_from(effective_limit).unwrap_or(i64::MAX);

        let mut stmt = conn
            .prepare(
                "SELECT role, content FROM messages WHERE conversation_id = ?1 \
                 ORDER BY created_at DESC, rowid DESC LIMIT ?2",
            )
            .map_err(|e| format!("db prepare error: {e}"))?;

        let rows = stmt
            .query_map(params![conversation_id, sql_limit], |row| {
                Ok(ChatMessage {
                    role: row.get(0)?,
                    content: row.get(1)?,
                })
            })
            .map_err(|e| format!("db query map error: {e}"))?;

        let mut msgs = Vec::new();
        for r in rows {
            msgs.push(r.map_err(|e| format!("db row read error: {e}"))?);
        }

        // SQL returned newest-first; callers expect chronological order.
        msgs.reverse();

        Ok(msgs)
    }

    async fn list_conversations(
        &self,
        agent_qualified_id: &str,
        page: usize,
        page_size: usize,
    ) -> Result<Vec<ConversationRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        let size = page_size.clamp(1, CONVERSATIONS_PAGE_SIZE_MAX);
        let offset = page.saturating_mul(size);
        // A hostile `page` must not wrap in `usize` or overflow the i64 param.
        let sql_size = i64::try_from(size).unwrap_or(i64::MAX);
        let sql_offset = i64::try_from(offset).unwrap_or(i64::MAX);

        let mut stmt = conn
            .prepare(
                "SELECT id, agent_qualified_id, project_id, agent_id, turn_count, created_at, updated_at \
                 FROM conversations WHERE agent_qualified_id = ?1 ORDER BY updated_at DESC LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| format!("db prepare error: {e}"))?;

        let rows = stmt
            .query_map(params![agent_qualified_id, sql_size, sql_offset], |row| {
                Ok(ConversationRecord {
                    id: row.get(0)?,
                    agent_qualified_id: row.get(1)?,
                    project_id: row.get(2)?,
                    agent_id: row.get(3)?,
                    turn_count: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            })
            .map_err(|e| format!("db query map error: {e}"))?;

        let mut records = Vec::new();
        for r in rows {
            records.push(r.map_err(|e| format!("db row read error: {e}"))?);
        }

        Ok(records)
    }

    async fn get_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        let mut stmt = conn
            .prepare(
                "SELECT id, agent_qualified_id, project_id, agent_id, turn_count, created_at, updated_at \
                 FROM conversations WHERE id = ?1",
            )
            .map_err(|e| format!("db prepare error: {e}"))?;

        let mut rows = stmt
            .query_map(params![conversation_id], |row| {
                Ok(ConversationRecord {
                    id: row.get(0)?,
                    agent_qualified_id: row.get(1)?,
                    project_id: row.get(2)?,
                    agent_id: row.get(3)?,
                    turn_count: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            })
            .map_err(|e| format!("db query map error: {e}"))?;

        if let Some(r) = rows.next() {
            let record = r.map_err(|e| format!("db row read error: {e}"))?;
            Ok(Some(record))
        } else {
            Ok(None)
        }
    }

    async fn conversation_turn_count(&self, conversation_id: &str) -> Result<Option<u32>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare("SELECT turn_count FROM conversations WHERE id = ?1")
            .map_err(|e| format!("db prepare error: {e}"))?;
        match stmt.query_row(params![conversation_id], |row| row.get::<_, u32>(0)) {
            Ok(turns) => Ok(Some(turns)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(format!("db query error: {e}")),
        }
    }

    async fn delete_conversation(&self, conversation_id: &str) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        // The cache has no FK (a cache write must not depend on a conversation
        // row), so it cannot cascade: prune its rows explicitly or every
        // deleted conversation would leave orphaned JSON blobs behind.
        conn.execute(
            "DELETE FROM compaction_summaries WHERE conversation_id = ?1",
            params![conversation_id],
        )
        .map_err(|e| format!("db compaction cache delete error: {e}"))?;

        conn.execute(
            "DELETE FROM conversations WHERE id = ?1",
            params![conversation_id],
        )
        .map_err(|e| format!("db delete error: {e}"))?;

        Ok(())
    }

    async fn export_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<ConversationExport, String> {
        let record = self
            .get_conversation(conversation_id)
            .await?
            .ok_or_else(|| format!("conversation '{conversation_id}' not found"))?;

        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        let mut msg_stmt = conn
            .prepare("SELECT id, role, content, created_at FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC")
            .map_err(|e| format!("db prepare msg error: {e}"))?;

        let msg_rows = msg_stmt
            .query_map(params![conversation_id], |row| {
                Ok(ExportMessage {
                    id: row.get(0)?,
                    role: row.get(1)?,
                    content: row.get(2)?,
                    created_at: row.get(3)?,
                })
            })
            .map_err(|e| format!("db query msg error: {e}"))?;

        let mut messages = Vec::new();
        for r in msg_rows {
            messages.push(r.map_err(|e| format!("msg read error: {e}"))?);
        }

        let mut sum_stmt = conn
            .prepare("SELECT id, turn_range_start, turn_range_end, summary_text, indexed_in_rag, created_at FROM summaries WHERE conversation_id = ?1 ORDER BY created_at ASC")
            .map_err(|e| format!("db prepare sum error: {e}"))?;

        let sum_rows = sum_stmt
            .query_map(params![conversation_id], |row| {
                let indexed: i64 = row.get(4)?;
                Ok(ExportSummary {
                    id: row.get(0)?,
                    turn_range_start: row.get(1)?,
                    turn_range_end: row.get(2)?,
                    summary_text: row.get(3)?,
                    indexed_in_rag: indexed != 0,
                    created_at: row.get(5)?,
                })
            })
            .map_err(|e| format!("db query sum error: {e}"))?;

        let mut summaries = Vec::new();
        for r in sum_rows {
            summaries.push(r.map_err(|e| format!("sum read error: {e}"))?);
        }

        Ok(ConversationExport {
            record,
            messages,
            summaries,
        })
    }

    async fn purge_old_conversations(
        &self,
        retention_days: u32,
        per_agent_days: Option<&HashMap<String, u32>>,
    ) -> Result<u64, String> {
        // `HISTORY_RETENTION_DAYS=0` is an absolute kill-switch: purging is
        // disabled entirely, and per-agent overrides cannot re-enable it.
        if retention_days == 0 {
            return Ok(0);
        }

        let now = chrono::Utc::now().timestamp();
        // One lock across the read → delete pass keeps this atomic with respect
        // to other store operations: a concurrent append cannot refresh a row's
        // `updated_at` after it was selected for deletion.
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;

        // Resolve an effective retention per conversation: the per-agent map
        // keyed by `agent_qualified_id` wins, the global value is the default.
        // A 0 means "never purge" for that conversation.
        let to_delete: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT id, agent_qualified_id, updated_at FROM conversations")
                .map_err(|e| format!("db prepare error: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    let id: String = row.get(0)?;
                    let agent_qid: String = row.get(1)?;
                    let updated_at: i64 = row.get(2)?;
                    Ok((id, agent_qid, updated_at))
                })
                .map_err(|e| format!("db query map error: {e}"))?;

            let mut expired = Vec::new();
            for row in rows {
                let (id, agent_qid, updated_at) =
                    row.map_err(|e| format!("db row read error: {e}"))?;
                let days = per_agent_days
                    .and_then(|m| m.get(&agent_qid).copied())
                    .unwrap_or(retention_days);
                if days == 0 {
                    continue;
                }
                let cutoff = now - (days as i64 * 86_400);
                if updated_at < cutoff {
                    expired.push(id);
                }
            }
            expired
        };

        // `stmt` was dropped at the end of the block above; deleting with FKs
        // ON cascades to messages, summaries and tool_events for the same turn.
        // `compaction_summaries` has no FK by design, so its rows are pruned
        // explicitly here as well — otherwise retention never bounds them.
        let mut deleted = 0u64;
        for id in to_delete {
            conn.execute(
                "DELETE FROM compaction_summaries WHERE conversation_id = ?1",
                params![id],
            )
            .map_err(|e| format!("purge compaction cache error: {e}"))?;
            deleted += conn
                .execute("DELETE FROM conversations WHERE id = ?1", params![id])
                .map_err(|e| format!("purge db error: {e}"))? as u64;
        }
        Ok(deleted)
    }

    async fn maybe_summarize_and_index(
        &self,
        conversation_id: Option<&str>,
        agent: &Agent,
        scope: &AgentScope,
        rag: Option<Arc<dyn RagStore>>,
    ) -> Result<Option<ConversationSummary>, String> {
        if !agent.config.memory.index_summaries {
            return Ok(None);
        }

        let qid = agent.qualified_id();
        let interval = agent.config.memory.summarize_every_n_turns.max(1);

        // `Some(id)` targets exactly the turn's conversation; `None` keeps the
        // legacy "latest conversation for this agent" behaviour for older
        // callers/adapters.
        let (conv_id, turn_count) = {
            let conn = self
                .conn
                .lock()
                .map_err(|e| format!("lock poisoned: {e}"))?;
            if let Some(cid) = conversation_id.filter(|id| !id.trim().is_empty()) {
                let mut stmt = conn
                    .prepare("SELECT id, turn_count FROM conversations WHERE id = ?1")
                    .map_err(|e| format!("db prepare error: {e}"))?;
                match stmt.query_row(params![cid], |row| {
                    let id: String = row.get(0)?;
                    let turns: u32 = row.get(1)?;
                    Ok((id, turns))
                }) {
                    Ok(row) => row,
                    Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                    Err(e) => return Err(format!("query error: {e}")),
                }
            } else {
                let mut stmt = conn
                    .prepare("SELECT id, turn_count FROM conversations WHERE agent_qualified_id = ?1 ORDER BY updated_at DESC LIMIT 1")
                    .map_err(|e| format!("db prepare error: {e}"))?;
                let mut rows = stmt
                    .query_map(params![qid], |row| {
                        let id: String = row.get(0)?;
                        let turns: u32 = row.get(1)?;
                        Ok((id, turns))
                    })
                    .map_err(|e| format!("query error: {e}"))?;
                if let Some(r) = rows.next() {
                    r.map_err(|e| format!("row read error: {e}"))?
                } else {
                    return Ok(None);
                }
            }
        };

        if turn_count == 0 || turn_count % interval != 0 {
            return Ok(None);
        }

        let turn_start = turn_count.saturating_sub(interval);
        let turn_end = turn_count;

        {
            let conn = self
                .conn
                .lock()
                .map_err(|e| format!("lock poisoned: {e}"))?;
            let mut stmt = conn
                .prepare("SELECT COUNT(*) FROM summaries WHERE conversation_id = ?1 AND turn_range_end = ?2")
                .map_err(|e| format!("db prepare check error: {e}"))?;
            let count: i64 = stmt
                .query_row(params![conv_id, turn_end], |r| r.get(0))
                .unwrap_or(0);
            if count > 0 {
                return Ok(None);
            }
        }

        let recent_msgs = self.recent_export_messages(&conv_id, (interval * 2) as usize)?;
        if recent_msgs.is_empty() {
            return Ok(None);
        }

        let summary_text = self.summarizer.summarize(&recent_msgs).await?;
        if summary_text.trim().is_empty() {
            return Ok(None);
        }
        let summary_text = summary_text.trim().to_string();

        let summary_id = Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp();
        let target_source_id = agent
            .config
            .memory
            .summary_collection
            .clone()
            .unwrap_or_else(|| agent.memory_source_id());

        let mut indexed = false;
        if let Some(rag_store) = &rag {
            if scope.allows_rag_write(&target_source_id) {
                let doc = RagUpsert {
                    source_id: target_source_id.clone(),
                    id: format!("summary-{}", summary_id),
                    text: summary_text.clone(),
                    metadata: serde_json::json!({
                        "conversation_id": conv_id,
                        "turn_start": turn_start,
                        "turn_end": turn_end,
                        "agent_qualified_id": qid,
                    }),
                };

                if rag_store.upsert_scoped(scope, vec![doc]).await.is_ok() {
                    indexed = true;
                }
            }
        }

        {
            let conn = self
                .conn
                .lock()
                .map_err(|e| format!("lock poisoned: {e}"))?;
            conn.execute(
                "INSERT INTO summaries (id, conversation_id, agent_qualified_id, turn_range_start, turn_range_end, summary_text, indexed_in_rag, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![summary_id, conv_id, qid, turn_start, turn_end, summary_text, if indexed { 1 } else { 0 }, now],
            )
            .map_err(|e| format!("db insert summary error: {e}"))?;
        }

        Ok(Some(ConversationSummary {
            conversation_id: conv_id,
            agent_qualified_id: qid,
            summary: summary_text,
            turn_count,
        }))
    }

    async fn append_tool_event(
        &self,
        conversation_id: &str,
        tool_name: &str,
        success: bool,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;
        let id = Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp();
        // Deliberately no args: the port carries only a name + success flag, so
        // no tool input/output (and therefore no secret) can reach this table.
        conn.execute(
            "INSERT INTO tool_events (id, conversation_id, message_id, tool_name, tool_input, tool_output, success, created_at) \
             VALUES (?1, ?2, '', ?3, NULL, NULL, ?4, ?5)",
            params![id, conversation_id, tool_name, if success { 1 } else { 0 }, now],
        )
        .map_err(|e| format!("db insert tool event error: {e}"))?;
        Ok(())
    }

    async fn get_compaction_summary(
        &self,
        conversation_id: &str,
        history_hash: &str,
        budget_key: &str,
    ) -> Result<Option<CompactionCacheEntry>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT summary_text FROM compaction_summaries \
                 WHERE conversation_id = ?1 AND budget_key = ?2 AND history_hash = ?3",
            )
            .map_err(|e| format!("db prepare error: {e}"))?;
        let mut rows = stmt
            .query(params![conversation_id, budget_key, history_hash])
            .map_err(|e| format!("db query error: {e}"))?;
        let raw: Option<String> =
            match rows.next().map_err(|e| format!("db row read error: {e}"))? {
                Some(row) => Some(row.get(0).map_err(|e| format!("db row read error: {e}"))?),
                None => None,
            };
        let Some(raw) = raw else {
            return Ok(None);
        };
        // A row holding plain memory text (or one from the pre-hash schema)
        // has no compacted history; serving it would replay the old "original
        // history + cached memory" bug. Treat it as a miss — the next
        // successful compaction overwrites it with the new JSON value.
        match serde_json::from_str::<CompactionCacheEntry>(&raw) {
            Ok(entry) => Ok(Some(entry)),
            Err(err) => {
                tracing::debug!(error = %err, "ignoring a legacy compaction cache row");
                Ok(None)
            }
        }
    }

    async fn put_compaction_summary(
        &self,
        conversation_id: &str,
        history_hash: &str,
        budget_key: &str,
        entry: &CompactionCacheEntry,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("lock poisoned: {e}"))?;
        let now = chrono::Utc::now().timestamp();
        let value = serde_json::to_string(entry)
            .map_err(|e| format!("db serialize compaction summary error: {e}"))?;
        // Upsert on the whole key. Re-compacting an identical window replaces
        // its entry; a different budget or history is a different row.
        conn.execute(
            "INSERT INTO compaction_summaries (conversation_id, budget_key, history_hash, summary_text, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(conversation_id, budget_key, history_hash) DO UPDATE SET \
                 summary_text = excluded.summary_text, \
                 created_at = excluded.created_at",
            params![conversation_id, budget_key, history_hash, value, now],
        )
        .map_err(|e| format!("db insert compaction summary error: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::agent::AgentConfig;
    use tempfile::tempdir;

    fn make_test_agent(name: &str, project: Option<&str>) -> Agent {
        Agent {
            id: name.to_string(),
            project_id: project.map(|s| s.to_string()),
            config: AgentConfig {
                name: name.to_string(),
                model: "llama3.2".to_string(),
                system_prompt: "test".to_string(),
                context_project: project.map(|s| s.to_string()),
                ..AgentConfig::default()
            },
        }
    }

    #[tokio::test]
    async fn purge_with_zero_retention_keeps_history() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("retention_zero.db");
        let store = SqliteConversationStore::open(&db_path, "http://localhost:11434", "llama3.2")
            .expect("Failed to open db");
        let agent = make_test_agent("agent1", Some("projA"));

        let conv = store
            .append_user(None, &agent, "hello")
            .await
            .expect("append");
        store
            .append_assistant(Some(&conv), &agent, "hi")
            .await
            .expect("append");

        // Age the row by 100 days so "never purge" is actually exercised:
        // a zero-retention purge must not touch it.
        let old_time = chrono::Utc::now().timestamp() - (100 * 86_400);
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
                params![old_time, conv],
            )
            .unwrap();
        }

        // retention_days = 0 must mean "never purge", not "delete everything".
        let deleted = store.purge_old_conversations(0, None).await.expect("purge");
        assert_eq!(deleted, 0, "retention 0 must not delete any conversation");

        let after = store.get_conversation(&conv).await.expect("get");
        assert!(
            after.is_some(),
            "conversation must survive a zero-retention purge"
        );
    }

    #[tokio::test]
    async fn purge_with_positive_retention_still_deletes_old() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("retention_positive.db");
        let store = SqliteConversationStore::open(&db_path, "http://localhost:11434", "llama3.2")
            .expect("Failed to open db");
        let agent = make_test_agent("agent1", Some("projA"));

        let old = store
            .append_user(None, &agent, "hello")
            .await
            .expect("append");

        // Age the row by 2 days so it is genuinely older than the 1-day cutoff.
        let old_time = chrono::Utc::now().timestamp() - (2 * 86_400);
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
                params![old_time, old],
            )
            .unwrap();
        }

        let deleted = store.purge_old_conversations(1, None).await.expect("purge");
        assert_eq!(deleted, 1, "a conversation older than 1 day must be purged");
        assert!(store.get_conversation(&old).await.expect("get").is_none());
    }

    #[tokio::test]
    async fn test_sqlite_conversation_store_crud_and_isolation() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_history.db");

        let store = SqliteConversationStore::open(&db_path, "http://localhost:11434", "llama3.2")
            .expect("Failed to open db");

        let agent1 = make_test_agent("agent1", Some("projA"));
        let agent2 = make_test_agent("agent2", Some("projA"));

        // 1. Append messages for agent 1
        let conv_id1 = store
            .append_user(None, &agent1, "Hello from user 1")
            .await
            .unwrap();
        store
            .append_assistant(Some(&conv_id1), &agent1, "Hello back from assistant 1")
            .await
            .unwrap();

        // 2. Append messages for agent 2
        let conv_id2 = store
            .append_user(None, &agent2, "Hello from user 2")
            .await
            .unwrap();
        store
            .append_assistant(Some(&conv_id2), &agent2, "Hello back from assistant 2")
            .await
            .unwrap();

        // 3. Verify history for agent 1
        let history1 = store.get_history(&conv_id1, 10).await.unwrap();
        assert_eq!(history1.len(), 2);
        assert_eq!(history1[0].role, "user");
        assert_eq!(history1[0].content, "Hello from user 1");
        assert_eq!(history1[1].role, "assistant");
        assert_eq!(history1[1].content, "Hello back from assistant 1");

        // 4. Verify isolation: list_conversations for agent 1 should only return conv_id1
        let list1 = store
            .list_conversations(&agent1.qualified_id(), 0, 10)
            .await
            .unwrap();
        assert_eq!(list1.len(), 1);
        assert_eq!(list1[0].id, conv_id1);

        let list2 = store
            .list_conversations(&agent2.qualified_id(), 0, 10)
            .await
            .unwrap();
        assert_eq!(list2.len(), 1);
        assert_eq!(list2[0].id, conv_id2);

        // 5. Export test
        let export1 = store.export_conversation(&conv_id1).await.unwrap();
        assert_eq!(export1.record.id, conv_id1);
        assert_eq!(export1.messages.len(), 2);

        // 6. Delete test
        store.delete_conversation(&conv_id1).await.unwrap();
        let get_deleted = store.get_conversation(&conv_id1).await.unwrap();
        assert!(get_deleted.is_none());
    }

    #[tokio::test]
    async fn test_sqlite_purge_old_conversations() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_purge.db");

        let store = SqliteConversationStore::open(&db_path, "http://localhost:11434", "llama3.2")
            .expect("Failed to open db");

        let agent = make_test_agent("agent1", None);
        let conv_id = store
            .append_user(None, &agent, "Old conversation message")
            .await
            .unwrap();

        // Artificially update created_at and updated_at to 100 days ago
        let old_time = chrono::Utc::now().timestamp() - (100 * 86_400);
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
                params![old_time, conv_id],
            )
            .unwrap();
        }

        let purged_count = store.purge_old_conversations(90, None).await.unwrap();
        assert_eq!(purged_count, 1);

        let record = store.get_conversation(&conv_id).await.unwrap();
        assert!(record.is_none());
    }
}
