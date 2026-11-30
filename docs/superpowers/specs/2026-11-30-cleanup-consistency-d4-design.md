# Diseño: coherencia y limpieza (Fase 10-D4)

- **Fecha:** 2026-11-30
- **Estado:** Diseño aprobado en brainstorming; pendiente de revisión del spec
- **Tipo:** Mejora de consistencia — docs, constantes, constructores, tipos y artifacts; sin cambios de contrato
- **Parte:** 4 de 4 del plan de mejoras posteriores a la serie 10 (D1 ✅ → D2 ✅ → D3 ✅ → D4) — cierre del plan

## 1. Contexto y problemas

Tras D1-D3, quedan ocho ítems de limpieza confirmados en código (todos verificados contra HEAD `a95c157`):

1. **Docs stale: historial "público"** — `AGENTS.md:672`, `README.md:290`, `README.md:658` dicen que los endpoints de historial no tienen admin token. Falso desde Fase 10-A: `/api/conversations*` está bajo `require_admin` en `src/runtime.rs`. Un operador que lea esas líneas recibe 401 inesperados.
2. **MCP reporta versión 0.1.0** — `src/api/mcp_api.rs:49` hardcodea `"version": "0.1.0"` mientras `Cargo.toml` dice `0.2.0`.
3. **Anthropic/Gemini sin timeout configurable** — `src/providers/anthropic.rs:43-45` y `gemini.rs:40-42` usan `timeout(60s)` hardcodeado con `unwrap_or_else(|_| Client::new())` como fallback (ese fallback **no tiene timeout**). Los otros 3 providers usan `net::http_client(config.http_timeout_ms)`.
4. **`ProviderRegistry::load()` 5 veces en boot** — `runtime.rs:109` (enricher), `:1029-1030` (helper), con callers en `:1241` (cada `build_provider_stack`: probe + stack real), `:1510` (`build_summarizer`), y Apply en `:1876`. Recarga `providers.toml` repetidamente; D2 ya pasó un registry compartido en el Apply parcial, boot aún no.
5. **4 `EventKind` nunca emitidos** — `ModelRequested`, `WaitingApproval`, `ApprovalGranted`, `Interrupted` (definidos en `execution.rs`, 0 sitios de emisión en `src/`). `AGENTS.md:474` ya lo documenta honestamente.
6. **Test flaky** — `tests/tool_capability_tests.rs:240` (`the_warning_names_agent_model_and_capability`) usa `tracing::subscriber::with_default` (thread-local); apareció 1 vez en corridas paralelas de D3. No hay `set_global_default` en tests, así que el flake viene de la suite paralela/orden.
7. **Puerto router 8080 en README** — `README.md:206,233` dicen `8080`/`:8080`, mientras `AGENTS.md:59` y `src/adapters/router/fixtures/README.md:9` indican que llama.cpp reciente usa `9931`.
8. **`error.json` artifact** — `git ls-files` incluye `error.json` (288 KB), generado, sin referencias en código/docs.
9. **2 findings nuevos del auditor**: (a) `README.md:440` dice "El timeout por defecto es 120 s" para aprobaciones — falso, el default es `APPROVAL_PARK=true` (espera sin deadline); corregir a "sin deadline salvo `APPROVAL_PARK=false` (entonces `APPROVAL_TIMEOUT_SECS`, 120 s)". (b) Los `clientInfo` de los MCP **client** (`src/adapters/mcp/http.rs:269`, `streaming.rs:246`, `stdio.rs:62,249`) también envían `"version": "0.1.0"` a servidores upstream — actualizar a `env!("CARGO_PKG_VERSION")` igual que `mcp_api.rs`.

Objetivo: dejar docs y constantes coherentes con el código real, sin cambiar contratos ni comportamiento observable (salvo los timeouts de Anthropic/Gemini, que pasan a ser configurables — mejora).

## 2. Decisiones

| # | Decisión | Justificación |
|---|---|---|
| D1 | Corregir las 3 líneas de docs (AGENTS:672, README:290, README:658): historial **sí** está bajo `X-Admin-Token`. | Un línea cada una; evita 401 inesperados a operadores. |
| D2 | `mcp_api.rs:49` y los `clientInfo` de `src/adapters/mcp/{http.rs:269,streaming.rs:246,stdio.rs:62,249}` usan `env!("CARGO_PKG_VERSION")`. | Una sola fuente de verdad de versión, tanto en el servidor MCP como en los clientes hacia upstream. |
| D3 | Anthropic/Gemini: añadir `with_timeout(base_url, api_key, model, timeout: Duration)` y que `new(...)` sea wrapper con `Duration::from_secs(60)` (compatibilidad); `build_provider_stack` pasa `config.http_timeout_ms` desde `Config` (D2 ya lo tiene disponible). Eliminar `unwrap_or_else(Client::new)` — `net::http_client` ya devuelve `Result`, manejar con expect de mensaje sin secreto. | Alinear los 6 providers; timeout configurable y sin fallback peligroso. |
| D4 | Compartir un `Arc<ProviderRegistry>` construido una vez en boot (`:623-705`) y pasarlo a `build_provider_stack` (`:1241`), `build_context_enricher` (`:109`), `build_summarizer` (`:1510`) y los paths de Apply (`:1876`) — 5 cargas hoy. Mantener `load_provider_registry()` como helper para tests/constructores sin registry. | Una sola lectura de `providers.toml` por boot; D2 ya estableció el patrón para Apply. |
| D5 | **Decisión revisada (auditor): MANTENER los 4 eventos en el enum**, solo documentados como "never emitted" (ya lo están en `AGENTS.md:474`). No emitirlos ni eliminarlos. Razón: el enum se persiste como JSON texto en `execution_events`; quitar variantes rompería la deserialización de rows antiguas (`serde` no tolera variantes desconocidas sin `#[serde(other)]`, que no aplica aquí). `ToolCallRequested`/`CheckpointCreated`/`ToolCallCompleted` ya cubren la observabilidad real. | Evita una migración de datos destructiva para un beneficio cosmético; la documentación ya es honesta. |
| D6 | Test flaky: serializar con un `static tracing_test_lock: Mutex<()>` en `tool_capability_tests.rs`, adquirido antes de `with_default`. Si el flake persiste, marcar con `#[serial]` equivalente (guard en el test). | El flake se debe a que `with_default` es thread-local pero el subscriber global de la suite puede interferir. |
| D7 | README: `8080` → `9931` en `:206` y `:233`, con nota de verificar la línea `listening on` del servidor. | Coherente con AGENTS.md y fixtures. |
| D8 | Eliminar `error.json` del repo (`git rm`) si no hay referencias. Verificar con grep antes. | Artifact generado de 288 KB sin uso. |

RFC 2119: **MUST**, **SHALL**, **SHOULD**, **MAY**, **MUST NOT**.

## 3. Seguridad

- D3 elimina el fallback `Client::new()` sin timeout — mejora de resiliencia, no expone secretos.
- D5 quita variantes de enum — no afecta redacción (no había payloads).
- D8 quita un artifact que podría contener payloads de errores pasados — revisar grep antes de borrar.

## 4. Testing

### 4.1 Unit / integración

- D2: test de que `initialize.serverInfo.version == env!("CARGO_PKG_VERSION")`.
- D3: test de que `AnthropicProvider::with_timeout(..., Duration::from_millis(200))` contra servidor lento ⇒ error en ~timeout; tests existentes de `provider_startup_tests` siguen verdes.
- D4: test de que un `providers.toml` modificado tras el boot no se recarga (registry compartido) — o simplemente that boot loads once (spy file mtime/counter). Tests existentes de hot-reload (D2) cubren el Apply.
- D5: `execution_store_tests.rs` actualizado (sin las 4 variantes); serde round-trip de las restantes sigue verde.
- D6: correr `tool_capability_tests` 10 veces ⇒ 10/10 verdes.
- Regresión: `cargo test --target-dir target-tests` (1101+), fmt, clippy, gates B, `cargo check --no-default-features`.

### 4.2 E2E

No se requiere E2E nuevo — los cambios son de docs/constantes/internos. Verificar que `/api/health` y `/models` siguen respondiendo tras el cambio de registry compartido (smoke rápido opcional).

## 5. Riesgos

| Riesgo | Mitigación |
|---|---|
| Quitar variantes del enum rompa serde de rows antiguas que las contengan | SQLite guarda `EventKind` como JSON texto; un row Antiguo con `"ModelRequested"` deserializaría a variant desconocida ⇒ error. **Mitigación:** en vez de quitarlas, marcarlas `#[serde(other)]` no aplica a enum. Alternativa: **mantener el enum pero documentar que no se emiten** (ya está en AGENTS.md:474) — decisión D5 revisada: si hay riesgo de rows antiguas, NO eliminar; solo dejar documentado. Verificar con el reviewer. |
| Cambiar Anthropic/Gemini timeout rompa tests que asumen 60s | Ajustar expectativas; `new()` mantiene 60s por compatibilidad. |
| Registry compartido cambie hot-reload | D2 ya comparte en Apply; boot usar el mismo Arc es consistente. |
| `error.json` referenciado por tooling externo | grep antes de borrar; si hay duda, dejarlo con un comentario. |

## 6. Fuera de alcance

Cambios de contrato HTTP/gRPC, nuevo endpoint, nueva env var, y cualquier cosa de D1-D3.

## 7. Plan de implementación (siguiente paso)

Tras revisión, invocar `writing-plans`:

1. Lote de una línea: docs (D1: AGENTS:672, README:290/658; D7: README:206/233; finding 9a: README:440), versión MCP servidor + clients (D2/finding 9b), y `git rm error.json` (D8). Corregir también la cita `AGENTS.md:57` → `:59` en la propia spec.
2. Timeouts Anthropic/Gemini (D3) + test de slow-server; call sites `runtime.rs:1105,1107,1350,1363`.
3. Registry compartido (D4) — 5 cargas → 1 — + test.
4. D5: **no cambiar el enum** (serde), solo verificar documentación; D6: `Mutex<()>` en `tool_capability_tests.rs:240`; regresión final (10× el test flaky + suite completa + fmt/clippy/no-default-features).

Criterio de aceptación: docs coherentes (historial admin, puerto 9931, aprobación sin deadline), versión MCP = Cargo.toml en 5 sitios, 6 providers con timeout configurable, registry leído una vez, enum de eventos intacto y documentado, test flaky estable, `error.json` fuera del repo.
