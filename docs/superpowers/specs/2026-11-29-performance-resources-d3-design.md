# Diseño: rendimiento y recursos (Fase 10-D3)

- **Fecha:** 2026-11-29
- **Estado:** Diseño aprobado en brainstorming; pendiente de revisión del spec
- **Tipo:** Arquitectural — cambia presupuesto de contexto, consultas SQL, concurrencia de turns, límites gRPC, I/O de archivos y SSE
- **Parte:** 3 de 4 del plan de mejoras (D1 ✅ → D2 ✅ → D3 → D4)

## 1. Contexto y problemas

Tras D1/D2, una auditoría encontró seis gaps de rendimiento/recursos con evidencia en código:

1. **Compaction re-resume el mismo prefijo cada turno.** `ModelCapabilities.max_context_tokens` es `None` para **todas** las entradas del catálogo (`capabilities.rs:25,41,317` — assert lo confirma), así que `budget()` (`context_assembler.rs:238`) siempre cae en el default del agente `max_context_tokens` (~4096, `agent.rs:122`), muy por debajo de ventanas reales. `agent_runtime.rs:300,408` recarga las últimas 20 filas cada turno y `SummarizingCompactor` resume el prefijo descartado otra vez; el resultado nunca se vuelve a escribir. Existe una tabla `summaries` con `turn_range_end` y checkeo idempotente (`sqlite.rs:126-138,621-630`) que puede servir de caché.
2. **Lecturas de historial ilimitadas y paginación sin clamp.** `get_messages` (`sqlite.rs:302`) hace `SELECT role, content FROM messages WHERE conversation_id=?1 ORDER BY created_at ASC` y trunca después (el `limit=20` de `agent_runtime` se aplica en memoria). `history_api.rs:14-18` usa `page_size: Option<usize>` sin techo; `sqlite.rs:338` calcula `page * limit` sin `saturating_mul`. Un `?page_size=18446744073709551615` puede desbordar.
3. **Spawn sin límite de concurrencia.** `webhook_api.rs:149` y `handlers.rs:426` hacen `tokio::spawn` sin semáforo; no hay ninguna primitiva global en `AppState`. Un flood de webhooks firmados o turns con aprobación puede lanzar turns ilimitados.
4. **gRPC sin límite de mensaje.** `runtime.rs:1959-1961` construye `TonicServer::builder().add_service(...).serve_with_shutdown(...)` sin `max_decoding_message_size`, mientras HTTP tiene `DefaultBodyLimit::max(2MiB)` (`runtime.rs:485`).
5. **I/O de archivos bloqueante en async.** `rag_ingest.rs:251` (`std::fs::metadata`) y `:275` (`std::fs::read`) se ejecutan dentro de una `async fn`, bloqueando el worker de tokio.
6. **SSE sin keep-alive y errores como `data:` 200.** `handlers.rs:397` usa `Sse::new(sse_stream)` sin keep-alive (a diferencia del faro `/api/mcp` en `runtime.rs:429`), y los errores del stream se serializan como `data: Error: …` con status 200 — proxies pueden cerrar una aprobación larga y el cliente no distingue fallo.

Objetivo: reducir trabajo repetido, acotar recursos bajo carga y hacer el streaming operable, sin cambiar contratos HTTP ni añadir variables de entorno (salvo justificación explícita).

## 2. Decisiones

| # | Decisión | Justificación |
|---|---|---|
| D1 | Poblar `max_context_tokens` en `ModelCapabilities` para los prefijos conocidos (Ollama 128k, OpenAI/Gemini/Anthropic/OpenRouter 128k–200k según catalog razonable), y actualizar el test `capabilities.rs:317` que hoy exige `None`. | El catalog hoy es conservador *por diseño*; el default del agente (4096) es el que causa compactación prematura. Valores son límites aproximados y documentados, no precios. |
| D2 | **Decisión del usuario: añadir caché real de compactación.** `CompactRequest` gana `conversation_id: Option<String>` y `turn_range_end: u32` (aditivos, con default `None`/`0` en los constructores de test); `ConversationStore` gana `get_compaction_summary`/`put_compaction_summary` con **métodos default** (noop) para no romper los 14+ factories de test; SQLite usa un espacio de clave **separado** de la tabla `summaries` (tabla `compaction_summaries` aditiva `IF NOT EXISTS`, key `(conversation_id, turn_range_end)`), sin tocar `index_summaries`/RAG. Invalidar cuando cambian `budget_tokens`/reserved/prompt. | Evita re-resumir el mismo prefijo cada turno (el auditor confirma que hoy se rehace con coste de LLM). La tabla `summaries` existente es de *continuous learning* y no se mezcla. El default-trait-method mantiene compilando los tests. |
| D3 | `get_history(cid, limit)` empuja `LIMIT ?` en SQL (`... ORDER BY created_at DESC LIMIT ?` y luego reverse), en vez de cargar todo. Clamp `page_size` a `[1,200]` y `page.saturating_mul(size)`. | Elimina materializar hilos largos y desbordes. |
| D4 | `Arc<Semaphore>` en `AppState` con `MAX_CONCURRENT_TURNS = 64` constante (en `src/config.rs` junto a los otros defaults), adquirido **antes** de `tokio::spawn` en los 2 sitios; el task suelta el permiso al terminar. **Decisión del usuario: mantener el permiso hasta la decisión humana** — un turno parqueado (`APPROVAL_PARK=true`) conserva su permiso; N parqueados ocupan N permisos (backpressure honesto, documentado como tal en AGENTS.md). | Acota turns en vuelo sin env var nueva; evita que un flood de aprobaciones exceda el límite real. El efecto (nuevos turns esperan si hay 64 parqueados) se documenta explícitamente. |
| D5 | gRPC: en tonic 0.14.9 `Server::builder()` **no** expone `max_decoding_message_size`; el método está en el **servicio generado**: `LlamaGatewayServer::new(grpc_service).max_decoding_message_size(2*1024*1024)` (default 4 MiB). Añadir también `max_encoding_message_size` si se quiere acotar respuestas grandes. Afecta a `ConnectMcp` (frames JSON-RPC grandes pasarían a `ResourceExhausted`) — documentar. | Alinear con HTTP (2 MiB) y con `MAX_BODY_BYTES` de webhooks. |
| D6 | `rag_ingest`: envolver `metadata`+`read` en `tokio::task::spawn_blocking(move || ...)`, preservando los errores `AppError::Validation` y el `skipped[]`. | No bloquear workers de tokio. |
| D7 | SSE: `Sse::new(...).keep_alive(KeepAlive::new().interval(...).text("keep-alive"))` y emitir `Event::default().event("error").data(...)` para errores del stream. El status HTTP sigue 200 (el stream ya empezó) — documentar. `src/api/sse.rs` deja de ser placeholder: mover el helper de construcción del stream ahí. | Proxies no cierran parks largos; el cliente distingue `event: error` de un token. |
| D8 | Sin env vars nuevas; constantes nombradas para todos los límites. | Coherente con el perfil LAN y evita documentar 6 knobs nuevos. |

RFC 2119: **MUST**, **SHALL**, **SHOULD**, **MAY**, **MUST NOT**.

## 3. Implementación por área

### 3.1 Catálogo de context windows

En `src/providers/capabilities.rs`, añadir `max_context_tokens: Some(N)` a las entradas de cada prefijo. Valores propuestos (documentar como aproximados): Ollama `128_000`, OpenAI-compatible `128_000`, Anthropic `200_000`, Gemini `1_000_000`, OpenRouter `128_000`, OpenCode conservador (None). Actualizar el test `capabilities::tests` que hoy asevera `None` para un prefijo con ventana conocida. `budget()` sigue `min(catalog, agent)` sin cambios.

### 3.2 SQL de historial

`get_history(cid, limit)`: `SELECT ... ORDER BY created_at DESC LIMIT ?` + reverse en Rust para devolver cronológico. `list_conversations`: `let size = params.page_size.unwrap_or(20).clamp(1, 200); let offset = params.page.unwrap_or(0).saturating_mul(size);` y pasar `?` params. `history_api.rs` usa los mismos valores. Tests: hilo de 100 mensajes ⇒ `get_history(cid, 5)` devuelve los 5 últimos en orden; `?page_size=999999` ⇒ 200; `?page=usize::MAX` ⇒ sin panic.

### 3.3 Semáforo

`AppState.turn_permits: Arc<Semaphore>` (campo nuevo, actualizar 6 literales y 2 constructores como en D2). En `webhook_api.rs:149` y `handlers.rs:426`: `let permit = state.turn_permits.clone().acquire_owned().await.map_err(...) ?;` antes del `tokio::spawn`, y `let _permit = permit;` dentro del task (se suelta al terminar). Constante `MAX_CONCURRENT_TURNS: usize = 32` en `src/api/handlers.rs` o `runtime.rs`. Test: 64 webhooks concurrentes con fake lento ⇒ como máximo 32 turns en vuelo (medido con un AtomicUsize).

### 3.4 gRPC límite

`TonicServer::builder()` con `.max_decoding_message_size(2*1024*1024)` (verificar method existe en tonic 0.14.9; si solo existe en el service builder, añadir allí también). Test: mensaje > 2 MiB ⇒ `Status::resource_exhausted` / `Code::ResourceExhausted` en vez de procesarse.

### 3.5 spawn_blocking

En `rag_ingest.rs`, extraer `fn read_file_meta_and_bytes(path: PathBuf) -> Result<(Metadata, Vec<u8>), AppError>` y llamarla con `tokio::task::spawn_blocking(move || read_file_meta_and_bytes(path.clone())).await.map_err(...)?`. Preservar `skipped` y warnings. Tests existentes de `rag_ingest` siguen verdes (usan `std::fs` en setup, no en producción).

### 3.6 SSE keep-alive + event: error

En `handlers.rs`, importar `axum::response::sse::KeepAlive` y construir `Sse::new(sse_stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keep-alive"))`. En el `match res { Err(error) => ... }`, cambiar `Event::default().data(format!("Error: {}", error))` por `Event::default().event("error").data(error.to_string())` (AppError::Display ya evita secretos). Mover el helper de mapeo `ChatStreamEvent -> Event` a `src/api/sse.rs` con una función `pub fn chat_stream_to_sse(...)` y test unitario (token => data sin `event`, error => `event: error`). Documentar que el status HTTP no puede cambiar una vez iniciado el stream.

## 4. Seguridad

- Los límites (2 MiB, 32 turns, page_size 200) son constants públicos, no secretos.
- `event: error` usa `AppError::Display` (mismo mensaje que HTTP), sin keys.
- `spawn_blocking` no cambia la validación de rutas (`canonicalize` + base dir) — se ejecuta idéntica, solo en otro hilo.

## 5. Testing

### 5.1 Unit / integración

Un test por área: capability budget, SQL limit/clamp, semaphore cap, gRPC size, rag spawn_blocking (equivalencia de resultados), SSE event mapping.

### 5.2 Regresión

`cargo test --target-dir target-tests` (1071+), fmt, clippy, gates B, `cargo check --no-default-features`. Tests de compaction (`context_pipeline_tests.rs`) pueden necesitar ajuste por el catalog `max_context_tokens` nuevo — **no debilitar aserciones**, actualizar el budget esperado.

## 6. Riesgos

| Riesgo | Mitigación |
|---|---|
| Cambiar `max_context_tokens` en el catálogo cambie el budget de tests existentes | Ajustar expectativas con el modelo real; ningún prompt se trunca de forma distinta a la ya documentada. |
| Semáforo provoque latencia bajo carga | 32 permisos es generoso para LAN; backpressure preferible a OOM. |
| `spawn_blocking` cambie el orden de `skipped[]` | Ordenar por ruta antes de devolver, o preservar el orden de entrada. |
| `event: error` rompa clientes que esperaban `data: Error:` | Campo nuevo en `event`, el `data` sigue legible; documentar en CHANGELOG. |

## 7. Fuera de alcance

D4 (docs/limpieza), caché real de resúmenes de compactación en tabla (semántica distinta), env vars nuevas, cambio de status HTTP en SSE iniciado.

## 8. Orden y plan de implementación (siguiente paso)

Orden recomendado por el auditor (menor → mayor riesgo, el único que toca un puerto es el último):

1. Paginación SQL (`get_history` LIMIT + clamp + saturating_mul) + tests.
2. gRPC message limit en el servicio generado + wire test.
3. `rag_ingest` `spawn_blocking` + test de equivalencia (patrón ya usado en `file_store.rs`).
4. SSE keep-alive + `event: error` + helper en `sse.rs` + tests.
5. Semáforo en AppState + 2 spawn sites + decisión de parked permits + test de cap.
6. **Compaction** (catálogo + clave en `CompactRequest` + método default en `ConversationStore` + schema aditivo + plumbing) + tests multi-turn.

Tras resolverse las dos decisiones abiertas (§9), invocar `writing-plans`. Criterio de aceptación: hilos largos no se materializan enteros, gRPC rechaza >2 MiB, RAG no bloquea workers, SSE mantiene viva la conexión y marca errores, turns concurrentes acotados, y el resumen de compactación no se recalcula cada turno.

## 9. Decisiones del usuario (resueltas)

1. **Semáforo**: mantener el permiso hasta la decisión humana (D4). Documentar el backpressure en AGENTS.md.
2. **Caché de compactación**: sí, caché aditiva en `ConversationStore` con tabla separada (D2). `capabilities.rs` también se puebla (D1) — ambas se hacen.
