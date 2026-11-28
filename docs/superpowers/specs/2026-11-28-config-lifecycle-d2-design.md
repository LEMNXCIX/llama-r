# Diseño: coherencia de config en Apply y hot-reload (Fase 10-D2)

- **Fecha:** 2026-11-28
- **Estado:** Diseño aprobado en brainstorming; pendiente de revisión del spec
- **Tipo:** Arquitectural — cambia cómo `AppState` publica `Config`/`RouterConfig` y cómo el watcher decide recargar
- **Parte:** 2 de 4 del plan de mejoras (D1 contrato ✅ → D2 config/ciclo → D3 rendimiento → D4 limpieza)

## 1. Contexto y problema

**Split-brain en Settings Apply.** `finish_apply` (`src/tui/app.rs:1661-1672`) construye un `ProviderStack` nuevo con `build_provider_stack(&config)` y un `RouterConfig::load()` fresco (vía `runtime.rs:1208`), pero solo reemplaza `state.services` y el enricher (`replace_services` en `handlers.rs:154-157`). `AppState.config` (valor plano, `handlers.rs:52`) y `AppState.router_config` (`Arc<RouterConfig>`, `:79`) **quedan con los del boot**. Resultado tras un Apply:

- Umbrales/enable de routing: del boot (`route_resolution.rs:192,203`; `route_api.rs:175,189`).
- URL/modelo del router: del archivo editado (por el stack nuevo).
- Admin token (`admin_auth.rs:42`), `park_grace_ms` (`handlers.rs:341`), timeouts, CORS (`runtime.rs:377`): del boot, aunque la doc dice queApply los recarga.

**Hot-reload sin debounce ni IDs vivos.** `hot_reload.rs:51` crea `is_reloading`, `:80` lo pone a `true`, y **nadie lo lee**: cada evento del watcher dispara `mcp_reload()` + `registry.reload_all(&known_servers)`. Un guardado de editor emite 2-3 eventos ⇒ recargas redundantes. Además `:49` clona `known_mcp_servers` del boot, así que después de que el callback (`runtime.rs:490-518`) instale servidores nuevos, `reload_all` sigue avisando "mcp_source references unknown MCP server" (`agent_registry.rs:156`). `AppState.known_mcp_servers` (`handlers.rs:73`, `RwLock<Vec<String>>`) ya es la fuente viva.

Objetivo: que un Apply deje al estado **totalmente coherente** con la config aplicada, y que el watcher agrupe eventos y use los IDs MCP corrientes, sin cambiar el contrato HTTP ni los puertos.

## 2. Decisiones

| # | Decisión | Justificación |
|---|---|---|
| D1 | `AppState.config` pasa de valor plano a `RwLock<Config>` con un accessor `config_snapshot() -> Config` (clone, guard suelto antes de cualquier `.await`), igual disciplina que `services`/`context_enricher`. | Los ~9 lectores (`admin_auth.rs:42`, `handlers.rs:341`, `runtime.rs:377`, health, settings) obtienen un snapshot; ninguno mantiene el guard a través de `.await`. |
| D2 | `finish_apply` instala la config nueva en `state.set_config(config.clone())` **y** el `RouterConfig` recién cargado en `state.set_router_config(...)`, en el mismo swap que `replace_services`. | Cierra el split-brain: umbrales, token y timeouts rotan con el provider. Aceptar que el token viejo deja de funcionar inmediatamente es el comportamiento correcto y documentado. |
| D3 | `AppState.router_config` pasa a `RwLock<Arc<RouterConfig>>` + snapshot, y en el Apply se reemplaza junto con `auto_decider` y `selector` (rebuild con la config nueva), además del `stack.router`. | Los lectores clonan el Arc; un swap atómico basta. Sin el rebuild de decider/selector, sus umbrales (`min_confidence`) quedarían del boot aunque `router_config` rote. |
| D4 | **CORS no rota en caliente**: `cors_layer` se construye una vez en `build_router` (`runtime.rs:377`). Documentar que cambiar `CORS_ORIGINS` requiere reinicio, igual que ya se documenta para el puerto. | Reconstruir el router en vivo cambiaría el listener y es fuera de alcance. |
| D5 | Hot-reload: sustituir el flag muerto por un **debounce real**: al evento, si `is_reloading` ya es `true`, marcar `pending = true` y salir; si no, marcar `is_reloading=true`, `sleep(150ms)` (constante), drenar `pending`, ejecutar MCP reload + `registry.reload_all(&ids)`, limpiar flags en un `scopeguard`-style struct (o `finally` manual). | Agrupa los 2-3 eventos de un guardado en una sola recarga; evita reentrada. |
| D6 | El watcher recibe un `Arc<dyn Fn() -> Vec<String>>` (`mcp_server_ids`) que lee `AppState.known_mcp_servers` en lugar del `Vec<String>` capturado. En boot se pasa un closure sobre el mismo `Arc<RwLock<Vec<String>>>` que ya tiene AppState. **Además**, el callback `mcp_reload` (`runtime.rs:490-519`) debe llamar a `state.set_mcp_server_ids(&ids)` tras `reload_from_configs` — hoy ese setter existe (`handlers.rs:188-192`) pero tiene **0 callers**, así que la lista nunca se actualiza. | Elimina el snapshot stale y el warning falso en los dos lados: el watcher ve los IDs corrientes y el callback los publica. |
| D7 | Sin cambio a `AgentEngine`, sin nuevo endpoint, sin rebuild del router HTTP. | Alcance acotado. |

RFC 2119: **MUST**, **SHALL**, **SHOULD**, **MAY**, **MUST NOT**.

## 3. Implementación

### 3.1 AppState config snapshot

```rust
pub config: RwLock<Config>,
pub router_config: RwLock<Arc<RouterConfig>>,

pub fn config_snapshot(&self) -> Config { self.config.read().unwrap_or_else(|p| p.into_inner()).clone() }
pub fn router_config_snapshot(&self) -> Arc<RouterConfig> { self.router_config.read().unwrap_or_else(|p| p.into_inner()).clone() }
pub async fn apply_config(&self, config: Config, router: Arc<RouterConfig>) {
    // un solo critical section ordenado: config primero, router después
    *self.config.write().unwrap_or_else(|p| p.into_inner()) = config;
    *self.router_config.write().unwrap_or_else(|p| p.into_inner()) = router;
}
```

Migrar los **3 lectores de `config`** (`admin_auth.rs:41-45`, `handlers.rs:340-343`, `runtime.rs:375-377`) y los **4 lectores de `router_config`** (`route_resolution.rs:192,203`, `route_api.rs:175,189`, `health.rs:66,99,113-115`, `runtime.rs:750-763`) a los snapshots. Los **6 literales** `AppState { ... }` (`runtime.rs:337`, `api/health.rs:204`, `api/chat_core/tests.rs:280`, `tests/webhook_tests.rs:568`, `tests/subagent_tests.rs:540`, `tests/history_integration_tests.rs:829`) y los 2 constructores (`build_app_state*` :165/:215) se actualizan con `RwLock::new(...)`. `replace_services` ya es async; `apply_config` puede ser sync — decisión del implementador, documentar.

### 3.2 finish_apply

Secuencia nueva (el orden actual es build→companions→save→enricher→services, auditado en `app.rs:1662-1672`):
1. `let config = validated_config(...)` — ojo: re-reads env (`settings.rs:107`), así que una edición externa de `.env` entre boot y Apply se recoge y se re-persiste; documentar.
2. `config.save_to_env()` — mover ANTES de `build_provider_stack` (hoy es el tercer paso) para que el stack vea los valores persistidos.
3. `let router_config = Arc::new(RouterConfig::load().unwrap_or_default())` — una sola carga (hoy `build_provider_stack` la recarga en `runtime.rs:1208`).
4. `build_provider_stack(&config)` pasando `&router_config` al stack, y **asegurar que el router queda attachado** incluso en los brazos que hoy dejan `stack.router = None` (Ollama/OpenAI-compatible/Anthropic/Gemini) — si no, Apply a esos providers deja `state.router_config.enabled=true` con `services.router=None` y el routing calla hasta reinicio.
5. `build_companions_for_state`, `install_state_enricher`, `state.replace_services(stack).await`.
6. `state.apply_config(config, router_config)` — **después** del swap de servicios, para que ningún lector vea config nueva con stack viejo. Rebuild/rebind de `auto_decider` y `selector` si sus umbrales deben seguir la config nueva (decisión: **sí**, incluirlos en el swap; son los que consumen `min_confidence`).

### 3.3 Hot-reload debounce

`HotReloader::new(registry, mcp_server_ids: Arc<dyn Fn() -> Vec<String> + Send + Sync>)`, con `is_reloading: Arc<AtomicBool>` y `pending: Arc<AtomicBool>` en el closure del watcher. Helper local `struct ReloadGuard` con `Drop` que limpia ambos flags (evita olvidar limpiar en early-return). `const DEBOUNCE_MS: u64 = 150;`. En `runtime.rs`, el closure lee `state.known_mcp_servers.read()` y devuelve el clon — el mismo `Arc` que AppState.

## 4. Seguridad

- Rotar `admin_token` en vivo: un cliente con el token viejo recibe 401 a partir del Apply. Es correcto; documentar en AGENTS.md.
- Ningún valor de config se loguea (solo nombres de proveedor/URLs no secretas, como hoy).
- El debounce no puede perder el último evento: `pending` se consume en el bucle tras el sleep.

## 5. Testing

### 5.1 Unit / integración

- `config_snapshot()` devuelve un clon independiente (mutar el snapshot no afecta al estado).
- `apply_config` cambia admin token, `park_grace_ms` y `router_config` en una sola llamada; los lectores (`admin_auth`, `route_resolution`) ven los nuevos valores sin reinicio.
- `finish_apply` (test de TUI): config aplicada == config en estado, router_config del estado == el usado por el stack.
- Hot-reload: enviar 3 eventos seguidos ⇒ `reload_all` llamado **una** vez; un evento durante el sleep ⇒ se procesa en el mismo ciclo; IDs MCP nuevos ⇒ `reload_all` recibe la lista nueva (no la del boot).
- Regresión: los ~7 constructores de `AppState` compilan; tests de CORS/admin siguen verdes.

### 5.2 E2E

Arrancar con `ADMIN_TOKEN=a`, Apply desde TUI (o llamar `apply_config` en test de integración) con `ADMIN_TOKEN=b` ⇒ `/api/agents` con `a` da 401, con `b` da 200; `/api/route` usa los umbrales nuevos. Sin servidor de prueba vivo al final.

### 5.3 Regresión

`cargo test --target-dir target-tests` (1060+), fmt, clippy, `bash tests/ci_config_tests.sh`, `cargo check --no-default-features`.

## 6. Riesgos

| Riesgo | Mitigación |
|---|---|
| Un lector mantenga el guard del RwLock a través de `.await` | accessor con guard suelto; tests de compilación + revisión de los 9 sitios. |
| `save_to_env` antes del stack cambie el orden y rompa tests | Actualizar tests que asumían orden; el comportamiento nuevo es el correcto. |
| Debounce pierda un evento de cambio real | `pending` + guard de limpieza; test con 3 eventos. |
| CORS no rote y el usuario esperé que sí | Documentar explícitamente (D4). |

## 7. Fuera de alcance

D3 (compaction/caché/paginación/semáforos/límites gRPC), D4 (docs/limpieza), rebuild del router HTTP, cambio de puerto, nuevo endpoint.

## 8. Plan de implementación (siguiente paso)

Tras revisión, invocar `writing-plans`:

1. `AppState.config`/`router_config` a RwLock + accessors + migrar 9 lectores y 7 constructores.
2. `finish_apply` secuencia coherente + `apply_config` + test de rotación de token.
3. Hot-reload debounce + closure de IDs vivos + tests de agrupación.
4. Docs (AGENTS/README: Apply rota token/umbrales; CORS requiere reinicio) + regresión.

Criterio de aceptación: tras Apply, admin token y umbrales del router reflejan la config nueva; 3 eventos de watcher ⇒ 1 recarga con IDs actuales; sin regresión.
