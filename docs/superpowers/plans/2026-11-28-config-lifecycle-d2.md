# Coherencia de config en Apply y hot-reload (Fase 10-D2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Hacer que un Settings Apply deje `AppState.config`/`router_config` coherentes con el stack nuevo, y que el watcher agrupe eventos y use IDs MCP vivos.

**Architecture:** `AppState.config`/`router_config` pasan a `RwLock` con accessors snapshot; `finish_apply` se reordena a un swap atómico; el watcher usa single-flight + debounce de 150 ms y un closure de IDs que el callback MCP publica vía `set_mcp_server_ids`.

**Tech Stack:** Rust 1.97, std RwLock, tokio time, notify 8.2, axum state.

**Spec:** `docs/superpowers/specs/2026-11-28-config-lifecycle-d2-design.md`

## Global Constraints

- `AppState.config: RwLock<Config>` + `config_snapshot() -> Config`; `router_config: RwLock<Arc<RouterConfig>>` + `router_config_snapshot()`.
- **3 lectores de config** (`admin_auth.rs:41-45`, `handlers.rs:340-343`, `runtime.rs:375-377`) y **4 de router_config** (`route_resolution.rs:192,203`, `route_api.rs:175,189`, `health.rs:66,99,113-115`, `runtime.rs:750-763`) migrados.
- **6 literales** AppState + 2 constructores (`build_app_state*` :165/:215) actualizados. Guard nunca a través de `.await`.
- `finish_apply`: save ANTES de build; una sola `RouterConfig::load()`; router attachado en TODOS los providers; `auto_decider`/`selector` rebuildeados; `apply_config` DESPUÉS del swap de servicios.
- Hot-reload: `is_reloading` + `pending` reales, `sleep(150ms)`, guard de limpieza; IDs vía closure sobre `known_mcp_servers`; **callback MCP llama `set_mcp_server_ids`** (hoy 0 callers).
- CORS no rota en caliente (documentado). Sin cambio a AgentEngine, sin nuevo endpoint, sin rebuild del router HTTP.
- `cargo test --target-dir target-tests` MUST pasar (1060 tests); fmt/clippy limpios.

## Review Focus

- Admin token rota en vivo: Apply con token nuevo ⇒ viejo 401, nuevo 200. Task 2.
- Ningún lector ve config nueva con stack viejo (orden del swap). Task 2.
- Apply a provider con `router=None` (Ollama) ⇒ `/health` no reporta router enabled sin router real. Task 2.
- 3 eventos de watcher ⇒ **1** `reload_all`; evento durante el sleep ⇒ se procesa, no se pierde. Task 3.
- IDs MCP nuevos ⇒ `reload_all` recibe la lista nueva y `set_mcp_server_ids` se llama. Task 3.

---

### Task 1: AppState config/router_config como snapshots

**Files:**
- Modify: `src/api/handlers.rs` (campos + accessors + 6 literales en src/tests)
- Modify: `src/runtime.rs` (2 constructores), `src/api/health.rs:204`, `src/api/chat_core/tests.rs:280`
- Modify: `tests/webhook_tests.rs:568`, `tests/subagent_tests.rs:540`, `tests/history_integration_tests.rs:829`
- Modify: 7 lectores de config/router (listados en Global Constraints)
- Test: `tests/config_snapshot_tests.rs` (nuevo)

**Interfaces:**
- Consumes: `Config` (Clone), `RouterConfig` (Clone), disciplina de `services_snapshot()`/`context_enricher_snapshot()` (`handlers.rs:135-168`).
- Produces: `config_snapshot()`, `router_config_snapshot()`, `apply_config(config, router)`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn config_snapshot_is_an_independent_clone() {
    let state = /* helper */;
    let mut c = state.config_snapshot();
    c.admin_token = Some("other".into());
    assert_ne!(state.config_snapshot().admin_token, Some("other".into()));
}

#[test]
fn apply_config_rotates_token_and_router_thresholds() {
    let state = /* helper */;
    let mut c = state.config_snapshot();
    c.admin_token = Some("new".into());
    let mut r = (*state.router_config_snapshot()).clone();
    r.min_confidence = 0.9;
    state.apply_config(c, Arc::new(r));
    assert_eq!(state.config_snapshot().admin_token.as_deref(), Some("new"));
    assert!((state.router_config_snapshot().min_confidence - 0.9).abs() < f64::EPSILON);
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test config_snapshot_tests`
Expected: FAIL — métodos no existen.

- [ ] **Step 3: Implement**

En `AppState` cambiar `config: Config` → `RwLock<Config>` y `router_config: Arc<RouterConfig>` → `RwLock<Arc<RouterConfig>>`. Añadir accessors con guard suelto antes de devolver (clone). `apply_config` escribe config y router en dos critical sections cortas (sin `.await` dentro). Migrar los 7 lectores a snapshots (buscar `state.config` / `state.router_config` y reemplazar). Actualizar 6 literales y 2 constructores con `RwLock::new(...)`. CORS (`runtime.rs:377`) usa `config_snapshot().cors_origins` (sigue siendo boot-only en la práctica).

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test config_snapshot_tests && cargo test --target-dir target-tests`
Expected: PASS; suite verde (todos los literales compilan).

- [ ] **Step 5: Commit**

```bash
git add src/api/handlers.rs src/runtime.rs src/api/health.rs src/api/admin_auth.rs src/api/route_resolution.rs src/api/route_api.rs src/api/chat_core/tests.rs tests/
git commit -m "refactor(state): expose config and router config as snapshots"
```

---

### Task 2: finish_apply coherente

**Files:**
- Modify: `src/tui/app.rs:1661-1674` (`finish_apply`), `src/tui/views/settings.rs:106-129`
- Modify: `src/runtime.rs` (`build_provider_stack` firma/router attach, `build_companions_for_state`)
- Test: `src/tui/app/tests.rs` (ampliar), `tests/admin_auth_tests.rs`

**Interfaces:**
- Consumes: `AppState::apply_config` (Task 1).
- Produces: un Apply atómico.

- [ ] **Step 1: Write the failing tests**

En `src/tui/app/tests.rs`: (a) Apply cambia admin token ⇒ `/api/agents` con token viejo 401 y con nuevo 200 (llamada al middleware con el estado); (b) `state.config_snapshot() == config aplicada` y `router_config_snapshot()` == la que usó el stack; (c) Apply a Ollama (`router=None` en el stack) con `router_config.enabled=true` ⇒ `/health` no reporta router habilitado sin router real — o se attacha un router acorde; (d) `auto_decider`/`selector` nuevos (Arc identity distinta).

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests config_snapshot` (o el nombre de los tests nuevos)
Expected: FAIL — Apply no rota config.

- [ ] **Step 3: Implement**

`finish_apply` nueva secuencia:
1. `validated_config()` (documentar re-read de env).
2. `config.save_to_env()` **antes** de build.
3. `let router_config = Arc::new(RouterConfig::load().unwrap_or_default())` — una sola carga; pasar `&router_config` a `build_provider_stack`.
4. En `build_provider_stack`, asegurar router attachado en los brazos que hoy dejan `stack.router=None` (Ollama/OpenAI-compatible/Anthropic/Gemini): construir `LlamaCppRouter` cuando `router_config.enabled` y URL válida, igual que en el boot (`runtime.rs:269-285`). Extraer helper compartido boot/Apply.
5. `build_companions_for_state` (que ya recibe config) debe reconstruir `auto_decider`/`selector` con la config nueva, no reusar los del boot.
6. `install_state_enricher`, `state.replace_services(stack).await`, y **al final** `state.apply_config(config, router_config)`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test admin_auth_tests && cargo test --target-dir target-tests`
Expected: PASS; `settings_apply_swaps_the_provider...` y `apply_rebuilds_companions...` siguen verdes.

- [ ] **Step 5: Commit**

```bash
git add src/tui/app.rs src/tui/views/settings.rs src/runtime.rs src/tui/app/tests.rs tests/admin_auth_tests.rs
git commit -m "fix(tui): make settings apply swap config, router and stack atomically"
```

---

### Task 3: Hot-reload con debounce e IDs vivos

**Files:**
- Modify: `src/core/hot_reload.rs` (todo el watch loop)
- Modify: `src/runtime.rs:490-521` (callback MCP + constructor del reloader)
- Test: `tests/hot_reload_tests.rs` (nuevo, temp dir)

**Interfaces:**
- Consumes: `AppState::mcp_server_ids()`/`set_mcp_server_ids()` (`handlers.rs:181-192`); `reload_from_configs`.
- Produces: `HotReloader::new(registry, mcp_server_ids: Arc<dyn Fn() -> Vec<String> + Send + Sync>)`.

- [ ] **Step 1: Write the failing tests**

Con un directorio temporal y un `AgentRegistry` fake que cuenta `reload_all`:
1. Emitir 3 eventos seguidos ⇒ `reload_all` llamado **una** vez (`>=150ms` de debounce).
2. Un evento durante el sleep ⇒ se procesa en un segundo ciclo, no se pierde.
3. Un `mcp_server_ids` closure que devuelve `["new-id"]` ⇒ `reload_all` recibe `["new-id"]`, no la lista del boot.
4. Test de integración: el callback MCP llama `set_mcp_server_ids` ⇒ `state.mcp_server_ids()` contiene el ID nuevo.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --target-dir target-tests --test hot_reload_tests`
Expected: FAIL — `HotReloader::new` firma antigua / sin debounce.

- [ ] **Step 3: Implement**

En `hot_reload.rs`: `HotReloader::new(registry, mcp_server_ids: Arc<dyn Fn() -> Vec<String> + Send + Sync>)`. En `watch()`, reemplazar `is_reloading` muerto por `compare_exchange(false→true)`: si ya cargando, `pending.store(true)` y `continue`; si ganó, `tokio::time::sleep(150ms).await`, drenar `rx.try_recv()` descartando, `let ids = (mcp_server_ids)()`, `mcp_reload()`, `registry.reload_all(&ids)`, y limpiar flags con un `ReloadGuard` con `Drop` que, si `pending` estaba true, reprograma una pasada (o bucle `while pending.swap(false)`). En `runtime.rs`: el closure MCP tras `reload_from_configs` extrae los IDs de `configs` y llama `state.set_mcp_server_ids(&ids)` (necesita `Arc<AppState>` en el closure — passerla); `HotReloader::new(agent_registry, Arc::new(move || state.mcp_server_ids()))`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --target-dir target-tests --test hot_reload_tests && cargo test --target-dir target-tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/core/hot_reload.rs src/runtime.rs tests/hot_reload_tests.rs
git commit -m "fix(hot-reload): debounce events and use live MCP ids"
```

---

### Task 4: Docs y regresión final

**Files:**
- Modify: `AGENTS.md`, `README.md`

- [ ] **Step 1: Update docs**

Documentar: Apply rota admin token, park grace y umbrales de routing (con aviso de que el token viejo deja de funcionar); CORS y puerto requieren reinicio; el watcher agrupa eventos (150 ms). Corregir cualquier comentario que diga "boot configuration" de `AppState.config`. No tocar D3/D4.

- [ ] **Step 2: Full regression**

Run: `cargo test --target-dir target-tests && cargo fmt --check && cargo clippy --all-targets -- -D warnings && bash tests/ci_config_tests.sh && cargo check --no-default-features`
Expected: verde; 1060+ tests; sin servidores vivos.

- [ ] **Step 3: Commit**

```bash
git add AGENTS.md README.md
git commit -m "docs: describe live config rotation and CORS restart limitation"
```
