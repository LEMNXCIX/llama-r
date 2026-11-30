# Coherencia y limpieza (Fase 10-D4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Dejar docs/constantes/versiones coherentes con el código, dar timeout configurable a los 6 providers, compartir un solo `ProviderRegistry` en boot, y estabilizar el test flaky — sin cambiar contratos.

**Architecture:** D4 es el cierre del plan de mejoras. Un lote de cambios de una línea, dos refactors localizados (timeouts y registry), y un guard de serialización para el test flaky. El enum de `EventKind` queda intacto (riesgo serde).

**Tech Stack:** Rust 1.97, reqwest vía `net::http_client`, `std::sync::Mutex`, tokio.

**Spec:** `docs/superpowers/specs/2026-11-30-cleanup-consistency-d4-design.md`

## Global Constraints

- `EventKind` NO se toca (4 variantes "never emitted" documentadas; serde de rows antiguas).
- Versión MCP: `env!("CARGO_PKG_VERSION")` en `mcp_api.rs:49` + 4 clientInfo sites (`mcp/http.rs:269`, `streaming.rs:246`, `stdio.rs:62,249`).
- Anthropic/Gemini: `with_timeout(base_url, api_key, model, Duration)` + `new()` wrapper 60s; `net::http_client`, sin fallback `Client::new()`; `config.http_timeout_ms`/`profile.timeout_ms` en los 4 call sites.
- Registry: 5 cargas → 1 `Arc<ProviderRegistry>` compartido; `load_provider_registry()` queda para tests.
- Docs: historial bajo admin, puerto 9931 con nota, aprobación sin deadline por defecto.
- `cargo test --target-dir target-tests` MUST pasar (1101 tests); fmt/clippy/no-default-features verdes.

## Review Focus

- `env!("CARGO_PKG_VERSION")` devuelve 0.2.0 en servidor Y clients MCP. Task 1.
- Anthropic/Gemini con servidor lento ⇒ error en ~timeout configurado, no 60s fijo. Task 2.
- `providers.toml` se lee UNA vez por boot (probe + stack + summarizer + enricher + Apply). Task 3.
- `tool_capability_tests` 10/10 corridas verdes con el guard. Task 4.
- Ninguna doc sigue diciendo "historial público" / "timeout 120s por defecto". Task 1.

---

### Task 1: Lote de una línea (docs, versión, artifact)

**Files:**
- Modify: `AGENTS.md:672`, `README.md:290,658,206,233,440`
- Modify: `src/api/mcp_api.rs:49`, `src/adapters/mcp/http.rs:269`, `streaming.rs:246`, `stdio.rs:62,249`
- Delete: `error.json`
- Test: `tests/release_metadata_tests.rs` (ampliar)

**Interfaces:** `env!("CARGO_PKG_VERSION")` (ya usado en `cli/commands.rs:7` vía clap).

- [ ] **Step 1: Write the failing test**

En `release_metadata_tests.rs`: (a) el JSON de `initialize` de MCP tiene `serverInfo.version == env!("CARGO_PKG_VERSION")` — testear vía el helper de `mcp_api.rs` si es público, o assert de que el código no contiene el literal `"0.1.0"` en esos 5 archivos; (b) grep de docs: ninguna línea dice "stay public"/"siguen públicos" referida a historial, ni "timeout por defecto es 120 s" sin la condición `APPROVAL_PARK=false`.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test release_metadata_tests`
Expected: FAIL.

- [ ] **Step 3: Implement**

- `AGENTS.md:672`: quitar "no admin token on the conversation-history endpoints (they stay public…)" → "/api/conversations* está bajo X-Admin-Token (Fase 10-A)".
- `README.md:290,658`: equivalente en español.
- `README.md:206,233`: `8080` → nota "el default del código sigue siendo 8080, pero llama.cpp reciente usa 9931 — ver línea `listening on`".
- `README.md:440`: "timeout por defecto 120 s" → "sin deadline salvo `APPROVAL_PARK=false` (entonces `APPROVAL_TIMEOUT_SECS`, 120 s)".
- 5 sites de versión → `env!("CARGO_PKG_VERSION")`.
- `git rm error.json` (verificado sin referencias).
- En la spec D4, corregir cita `AGENTS.md:57` → `:59`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test release_metadata_tests && cargo test --target-dir target-tests`
Expected: PASS; suite verde.

- [ ] **Step 5: Commit**

```bash
git add AGENTS.md README.md src/api/mcp_api.rs src/adapters/mcp/ tests/release_metadata_tests.rs docs/superpowers/specs/2026-11-30-cleanup-consistency-d4-design.md
git rm error.json
git commit -m "chore: align docs, MCP version and remove generated artifact"
```

---

### Task 2: Timeouts configurables en Anthropic/Gemini

**Files:**
- Modify: `src/providers/anthropic.rs:41-45`, `src/providers/gemini.rs:38-42`
- Modify: `src/runtime.rs:1105,1107,1350,1363` (call sites)
- Test: `tests/provider_startup_tests.rs` o nuevo `tests/provider_timeout_tests.rs`

**Interfaces:** `net::http_client(timeout: Duration) -> Result<Client, AppError>`; `config.http_timeout_ms`; `profile.timeout_ms`.

- [ ] **Step 1: Write the failing tests**

Con un fake servidor lento: `AnthropicProvider::with_timeout(url, key, model, Duration::from_millis(200))` ⇒ request falla en ~200ms; lo mismo para Gemini. `new(...)` sigue con 60s (test de compatibilidad: constructor existe y compila). Tests de `provider_startup_tests` siguen verdes.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test provider_timeout_tests`
Expected: FAIL — `with_timeout` no existe.

- [ ] **Step 3: Implement**

En ambos providers: `pub fn with_timeout(base_url, api_key, model, timeout: Duration) -> Self` que usa `net::http_client(timeout).expect("validated timeout")` (o manejo sin secreto); `pub fn new(base_url, api_key, model) -> Self` delega a `with_timeout(..., Duration::from_secs(60))`. En `runtime.rs`, los 4 call sites pasan `Duration::from_millis(config.http_timeout_ms)` (o `profile.timeout_ms` en la ruta de fallback `:1105,1107`). Eliminar `unwrap_or_else(|_| Client::new())`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test provider_timeout_tests && cargo test --target-dir target-tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/providers/anthropic.rs src/providers/gemini.rs src/runtime.rs tests/provider_timeout_tests.rs
git commit -m "fix(providers): make Anthropic and Gemini timeouts configurable"
```

---

### Task 3: Registry compartido (5 cargas → 1)

**Files:**
- Modify: `src/runtime.rs:109,623-705,1029-1037,1241,1510,1876`
- Test: `tests/provider_profile_tests.rs` o nuevo test de boot

**Interfaces:** `Arc<ProviderRegistry>` (tipo existing en `build_context_enricher(registry, ...)`).

- [ ] **Step 1: Write the failing test**

Con un `providers.toml` temporal: boot con registry compartido ⇒ `ProviderRegistry::load()` se llama una sola vez (spy via archivo modificado entre loads: si se leyera de nuevo, el perfil cambiaría; con el Arc compartido, no). Alternativa simple: test de que `build_provider_stack(..., registry)` acepta el registry inyectado y no recarga. Tests existentes de hot-reload (D2) siguen verdes.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test provider_profile_tests`
Expected: FAIL — firma no acepta registry / recarga.

- [ ] **Step 3: Implement**

Construir `let registry: Arc<ProviderRegistry> = Arc::new(load_provider_registry());` una vez en el boot (`:623-705`) y pasarlo por parámetro a: `build_provider_stack(&config, &registry)` (`:1241`, quitar la llamada interna a `load_provider_registry()`), `build_context_enricher(..., registry.clone(), ...)` (`:109`), `build_summarizer(..., registry.clone(), ...)` (`:1510`) y el path de Apply (`finish_apply` en `app.rs:1876` vía `build_companions_for_state`). Mantener `load_provider_registry()` como helper público para tests y constructores standalone. Actualizar todos los callers de las firmas cambiadas.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test provider_profile_tests && cargo test --target-dir target-tests && cargo check --no-default-features`
Expected: PASS; suite verde; light build compila.

- [ ] **Step 5: Commit**

```bash
git add src/runtime.rs src/tui/app.rs tests/provider_profile_tests.rs
git commit -m "refactor(runtime): share one provider registry across boot paths"
```

---

### Task 4: Test flaky + verificación final

**Files:**
- Modify: `tests/tool_capability_tests.rs:240`
- Test: el propio test + suite completa

**Interfaces:** `static tracing_test_lock: Mutex<()>` local al archivo de test.

- [ ] **Step 1: Write the failing test**

No hay test nuevo — el propio `the_warning_names_agent_model_and_capability` es el que hay que estabilizar. Reproducir: correr el target 10 veces seguidas; si falla alguna, el guard falta.

- [ ] **Step 2: Run to verify it fails**

Run: `for i in $(seq 1 10); do cargo test --target-dir target-tests --test tool_capability_tests the_warning_names_agent_model_and_capability || break; done`
Expected: fallo intermitente (o verde si no se reproduce — documentar).

- [ ] **Step 3: Implement**

Añadir `static tracing_test_lock: Mutex<()> = Mutex::new(());` en `tool_capability_tests.rs` y adquirirlo al inicio del test antes de `with_default` (`:245`). No tocar `EventKind` (D5 revisado: serde risk). Verificar que `AGENTS.md:474` sigue describiendo los 4 eventos como no emitidos.

- [ ] **Step 4: Run full regression**

Run: `for i in $(seq 1 10); do cargo test --target-dir target-tests --test tool_capability_tests || exit 1; done && cargo test --target-dir target-tests && cargo fmt --check && cargo clippy --all-targets -- -D warnings && bash tests/ci_config_tests.sh && cargo check --no-default-features`
Expected: 10/10 verde; suite 1101+; gates verdes.

- [ ] **Step 5: Commit**

```bash
git add tests/tool_capability_tests.rs
git commit -m "test: serialize tracing capture in tool capability test"
```

Cierre del plan de mejoras D1-D4. Criterio final: docs coherentes, versión única, 6 providers con timeout configurable, registry leído una vez, enum intacto, test estable, artifact fuera del repo.
