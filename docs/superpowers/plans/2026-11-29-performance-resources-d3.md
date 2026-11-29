# Rendimiento y recursos (Fase 10-D3) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Acotar consultas de historial, concurrencia de turns, mensajes gRPC e I/O de archivos, mantener viva la SSE, y evitar el re-resumen de compactación entre turnos.

**Architecture:** Seis cambios independientes en orden de riesgo: paginación SQL → límite gRPC → spawn_blocking → SSE → semáforo → compactación (la única que toca un puerto). Sin env vars nuevas; constantes y catálogo.

**Tech Stack:** Rust 1.97, rusqlite, tokio spawn_blocking/Semaphore, tonic 0.14.9 (método en servicio generado), axum SSE KeepAlive.

**Spec:** `docs/superpowers/specs/2026-11-29-performance-resources-d3-design.md`

## Global Constraints

- Sin env vars nuevas: `MAX_CONCURRENT_TURNS = 64` (config.rs), `page_size` clamp `[1,200]`, gRPC 2 MiB, SSE keep-alive 15 s.
- Semáforo: permiso **retenido hasta la decisión humana** (APPROVAL_PARK=true) — documentar backpressure en AGENTS.md.
- Compactación: `CompactRequest` gana `conversation_id: Option<String>` + `turn_range_end: u32`; `ConversationStore` gana `get/put_compaction_summary` con **métodos default** (noop) para no romper 14+ test factories; tabla `compaction_summaries` aditiva `IF NOT EXISTS`, separada de `summaries` (index_summaries/RAG intactos); invalidar si cambia budget/reserved/prompt.
- Catálogo: poblar `max_context_tokens` por prefijo (Ollama 128k, OpenAI 128k, Anthropic 200k, Gemini 1M, OpenRouter 128k; OpenCode conservador None); actualizar test que hoy exige `None`.
- `cargo test --target-dir target-tests` MUST pasar (1071 tests); fmt/clippy verdes; `cargo check --no-default-features`.

## Review Focus

- `get_history(cid, 5)` con 100 filas ⇒ exactamente 5, en orden cronológico. Task 1.
- `?page_size=999999` ⇒ 200; `?page=usize::MAX` ⇒ sin overflow. Task 1.
- gRPC: mensaje >2 MiB ⇒ `Code::ResourceExhausted` (método en servicio generado, NO `Server::builder()`). Task 2.
- RAG: reactor no se bloquea durante lectura de archivos; `skipped[]` y orden intactos. Task 3.
- SSE: `event: error` con `code`/mensaje sin secretos; keep-alive en streams inactivos; clientes viejos siguen parseando `data:`. Task 4.
- Semáforo: N+1 turns concurrentes ⇒ máximo 64 en vuelo; permiso de turno parqueado retenido (decisión usuario). Task 5.
- Compactación: turno N+1 reutiliza resumen cacheado (summarizer llamado una vez); tabla separada de `summaries`. Task 6.

---

### Task 1: Paginación y clamp de historial

**Files:**
- Modify: `src/adapters/history/sqlite.rs:291-371` (`get_history`, `list_conversations`)
- Modify: `src/api/history_api.rs:14-19,58-65` (DTO/llamadas)
- Test: `tests/history_integration_tests.rs` (ampliar)

**Interfaces:**
- Consumes: trait `ConversationStore::get_history(&self, cid, limit)` (firma sin cambio).
- Produces: SQL con `LIMIT`, clamp de paginación.

- [ ] **Step 1: Write the failing tests**

Con SQLite real: (a) 100 mensajes ⇒ `get_history(id, 5)` devuelve exactamente los 5 últimos **en orden cronológico**; (b) `list_conversations(page_size=10_000)` ⇒ 200; (c) `page=usize::MAX` no hace panic. `GET /api/conversations/:id/messages` sigue devolviendo JSON acotado.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test history_integration_tests`
Expected: FAIL — hoy carga todo / sin clamp.

- [ ] **Step 3: Implement**

`get_history`: `SELECT role, content FROM messages WHERE conversation_id=?1 ORDER BY created_at DESC LIMIT ?2` (con `?2 = limit.max(1)`; si el caller pasa 0 para "todos", usar un default acotado documentado p. ej. 200), luego `msgs.reverse()`. Quitar el `split_off` en memoria. `list_conversations`: `let size = page_size.unwrap_or(20).clamp(1,200); let offset = page.unwrap_or(0).saturating_mul(size); let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);` y pasar como params.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test history_integration_tests && cargo test --target-dir target-tests`
Expected: PASS; suite verde.

- [ ] **Step 5: Commit**

```bash
git add src/adapters/history/sqlite.rs src/api/history_api.rs tests/history_integration_tests.rs
git commit -m "perf(history): push LIMIT into SQL and clamp pagination"
```

---

### Task 2: Límite de mensaje gRPC

**Files:**
- Modify: `src/runtime.rs:1953-1968` (`start_grpc_server`)
- Test: `tests/grpc_wire_tests.rs`

**Interfaces:** tonic 0.14.9 — `LlamaGatewayServer::new(svc).max_decoding_message_size(2*1024*1024)` (método en servicio generado, `out/llamar.rs:295-302`).

- [ ] **Step 1: Write the failing test**

En `grpc_wire_tests.rs`, usar el `Server::builder()` del test existente con el servicio **limitado** y enviar un `ChatRequest` con `model` > 2 MiB ⇒ `Status::code() == Code::ResourceExhausted`. Round trip normal sigue verde.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test grpc_wire_tests`
Expected: FAIL — hoy acepta el mensaje grande.

- [ ] **Step 3: Implement**

En `start_grpc_server`: `.add_service(LlamaGatewayServer::new(grpc_service).max_decoding_message_size(2*1024*1024).max_encoding_message_size(2*1024*1024))`. Documentar que `ConnectMcp` comparte el límite (frames JSON-RPC grandes ⇒ ResourceExhausted).

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test grpc_wire_tests && cargo test --target-dir target-tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/runtime.rs tests/grpc_wire_tests.rs
git commit -m "perf(grpc): cap decoded and encoded message size at 2 MiB"
```

---

### Task 3: RAG ingest sin I/O bloqueante

**Files:**
- Modify: `src/services/rag_ingest.rs:228-307` (`ingest_files`)

**Interfaces:** patrón existente en `src/adapters/rag/file_store.rs:105,140` (`tokio::task::spawn_blocking`).

- [ ] **Step 1: Write the failing tests**

Test de "reactor no bloqueado": mientras `ingest_files` lee un archivo grande (fake lento vía flag de test o archivo en tmp), un `tokio::time::interval` sigue haciendo tick; o test de equivalencia de resultados (skipped/orden) antes y después. Tests existentes `ingest_files_reports_skipped_files` y `..._outside_base` siguen verdes.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests rag_ingest`
Expected: FAIL si el test mide bloqueo.

- [ ] **Step 3: Implement**

Extraer `fn prepare_files(paths: Vec<PathBuf>, base_allow: Option<PathBuf>, max_bytes: usize) -> Vec<Result<IngestDocument, SkipOrError>>` que haga `is_path_under_base` (canonicalize), `std::fs::metadata`, `std::fs::read`, `looks_binary`, `file_id_hint`. Llamar con `tokio::task::spawn_blocking(move || prepare_files(...)).await.map_err(...)?`. Mantener `validate_source_id` y el `.await` en `self.ingest(...)` fuera del bloque. Preservar orden de `skipped[]`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests rag_ingest && cargo test --target-dir target-tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/services/rag_ingest.rs
git commit -m "perf(rag): move file reads to spawn_blocking"
```

---

### Task 4: SSE keep-alive y event: error

**Files:**
- Modify: `src/api/sse.rs` (de placeholder a helper)
- Modify: `src/api/handlers.rs:380-397`
- Test: `tests/sse_tool_tests.rs`

**Interfaces:** `axum::response::sse::{Sse, KeepAlive, Event}` (axum 0.7.9); `AppError::code()`/`Display`.

- [ ] **Step 1: Write the failing tests**

`chat_stream_to_sse` helper: (a) `Ok(ChatStreamEvent)` ⇒ `data:` sin `event:`; (b) `Err(AppError::Validation("x"))` ⇒ `event: error` con JSON `{"code":"validation_error","message":"..."}`, sin argumentos crudos; (c) `Sse::keep_alive` configurado a 15 s (assert en test de construcción o documentado).

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test sse_tool_tests`
Expected: FAIL — helper no existe.

- [ ] **Step 3: Implement**

En `sse.rs`: `pub fn chat_stream_to_sse(stream: AppChatStream) -> Sse<...>` que mapea `Ok(event)` a `Event::default().data(serde_json::to_string(...))` y `Err(error)` a `Event::default().event("error").data(json!({"code": error.code(), "message": error.to_string()}).to_string())`, con `.keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))`. En `handlers.rs`, reemplazar el bloque inline por `chat_stream_to_sse(result.stream)`. Documentar que el status HTTP no puede cambiar tras el primer frame (200 inherente).

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test sse_tool_tests && cargo test --target-dir target-tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/api/sse.rs src/api/handlers.rs tests/sse_tool_tests.rs
git commit -m "feat(sse): keep connections alive and signal errors as events"
```

---

### Task 5: Semáforo de concurrencia de turns

**Files:**
- Modify: `src/config.rs:18-29` (const), `src/api/handlers.rs` (campo + 6 literales), `src/runtime.rs` (2 constructores)
- Modify: `src/api/webhook_api.rs:142-167`, `src/api/handlers.rs:~420-440` (2 spawn sites)
- Test: `tests/approval_parking_tests.rs` o nuevo `tests/turn_concurrency_tests.rs`

**Interfaces:** `Arc<tokio::sync::Semaphore>`; `OwnedSemaphorePermit`.

- [ ] **Step 1: Write the failing tests**

Con un fake de turn lento y `AtomicUsize` de en vuelo: 128 webhooks concurrentes ⇒ pico ≤ 64; un turn parqueado mantiene su permiso (decisión usuario) ⇒ con 64 parqueados, el turno 65 espera; el permiso se libera al completar.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test turn_concurrency_tests`
Expected: FAIL — hoy ilimitado.

- [ ] **Step 3: Implement**

`pub const MAX_CONCURRENT_TURNS: usize = 64;` en config.rs. `AppState.turn_semaphore: Arc<Semaphore>` sembrado en ambos constructores (actualizar 6 literales). En los 2 spawn sites: `let permit = state.turn_semaphore.clone().acquire_owned().await.map_err(...)?;` **antes** del `tokio::spawn`; dentro del task `let _permit = permit;` (se suelta al terminar, incluido el park — retenido hasta decisión, por decisión del usuario). AGENTS.md: documentar que 64 turns parqueados bloquean nuevos turns (backpressure).

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test turn_concurrency_tests && cargo test --target-dir target-tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/config.rs src/api/handlers.rs src/runtime.rs src/api/webhook_api.rs tests/turn_concurrency_tests.rs
git commit -m "perf(turns): cap concurrent spawned turns with a semaphore"
```

---

### Task 6: Compactación con ventanas reales y caché aditiva

**Files:**
- Modify: `src/providers/capabilities.rs` (ventanas + test), `src/ports/compaction.rs` (`CompactRequest` keys)
- Modify: `src/ports/history.rs` (2 métodos default), `src/adapters/history/sqlite.rs` (tabla + impl)
- Modify: `src/services/context_assembler.rs` (usar caché), `src/services/agent_runtime.rs` (pasar conversation_id/turn_range_end)
- Test: `tests/context_pipeline_tests.rs`, `tests/compaction_wiring_tests.rs`, `tests/history_integration_tests.rs`

**Interfaces:** `CompactRequest { system_prompt, history, budget_tokens, reserved_tokens, conversation_id: Option<String>, turn_range_end: u32 }`; `ConversationStore::{get_compaction_summary, put_compaction_summary}` con default noop.

- [ ] **Step 1: Write the failing tests**

(a) `capabilities_for(ProviderKind::Ollama, "llama3.2").max_context_tokens == Some(128_000)` (y gemini 1M, anthropic 200k...); (b)SQLite: `put_compaction_summary(cid, 5, "resumen")` ⇒ `get_compaction_summary(cid, 5) == Some("resumen")`, y `(cid, 6)` ⇒ None; (c) multi-turn: dos llamadas al compactor con la misma clave ⇒ summarizer llamado **una** vez (test con fake contador); (d) los tests existentes de `context_pipeline_tests.rs` siguen verdes con el budget nuevo (actualizar expectativas, no debilitar).

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test context_pipeline_tests`
Expected: FAIL — campos/métodos/ventanas no existen.

- [ ] **Step 3: Implement**

En `capabilities.rs`, añadir `max_context_tokens: Some(N)` a cada prefijo y actualizar el test `:314-320`. En `CompactRequest`, añadir los 2 campos (los literales de test usan `..Default::default()` o se actualizan). En `ConversationStore`, añadir los 2 métodos con default `Ok(None)`/`Ok(())`. En SQLite: `CREATE TABLE IF NOT EXISTS compaction_summaries (conversation_id, turn_range_end, summary_text, budget_key, created_at, PRIMARY KEY(conversation_id, turn_range_end))` + impl de los métodos (upsert). En `agent_runtime.rs`, pasar `req.conversation_id.clone()` y `turn_end` derivado del historial (p. ej. `history.len()`) al `CompactRequest`; en `context_assembler.rs`, antes de compactar, `get_compaction_summary` con la clave (incluyendo `budget_key = format!("{budget}:{reserved}")`), si hit ⇒ usar ese memory y no llamar al compactor; si miss ⇒ compactar y `put`. Invalidar si `budget_key` cambia.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test context_pipeline_tests && cargo test --target-dir target-tests`
Expected: PASS; suite verde.

- [ ] **Step 5: Commit + docs**

```bash
git add src/providers/capabilities.rs src/ports/compaction.rs src/ports/history.rs src/adapters/history/sqlite.rs src/services/context_assembler.rs src/services/agent_runtime.rs tests/ AGENTS.md README.md
git commit -m "perf(context): real model windows and cached compaction summaries"
```

Documentar en AGENTS.md/README.md: ventanas del catálogo, caché de compactación por `(conversation_id, turn_range_end)` con invalidación por budget, y que la tabla `summaries` (continuous learning) es distinta.
