//! Task 5: a bounded number of concurrently spawned agent turns.
//!
//! Both fire-and-forget surfaces — async webhook channels and the park-and-
//! acknowledge chat path — acquire an owned permit from the shared semaphore
//! BEFORE `tokio::spawn` and hold it until the turn finishes. A parked turn
//! therefore keeps its permit while a human decides; the limit is honest
//! backpressure, not a count of "running" turns that ignores waiters.
//!
//! These tests drive the real `webhook` handler through a real `Router` with a
//! fake engine on the sacred `AgentEngine` port. The engine is the only fake:
//! the semaphore, the handler and the spawn sites are the shipped ones.

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use llama_r::adapters::context::{CurrentModelSelector, NoopCompactor};
use llama_r::adapters::execution::NoOpExecutionStore;
use llama_r::adapters::mcp::StaticMcpRegistry;
use llama_r::adapters::telemetry::NoopExporter;
use llama_r::api::handlers::AppState;
use llama_r::api::observability::AppObservability;
use llama_r::api::webhook_api::webhook;
use llama_r::config::{Config, ProviderKind, MAX_CONCURRENT_TURNS};
use llama_r::context::analyzer::ContextEnricher;
use llama_r::context::store::ContextStore;
use llama_r::domain::agent::{Agent, AgentConfig};
use llama_r::domain::models::{ChatRequest, ChatResponse, ChatStreamEvent, ModelInfo};
use llama_r::optimizer::metrics::TokenMetrics;
use llama_r::ports::channel::ChannelSignatureVerifier;
use llama_r::ports::engine::{AgentEngine, AgentRunRequest, AgentRunResult};
use llama_r::providers::registry::ProviderRegistry;
use llama_r::providers::LLMProvider;
use llama_r::services::agent_registry::AgentRegistry;
use llama_r::services::agent_runtime::AgentRuntime;
use llama_r::services::approval::{args_hash, ApprovalDecision, ApprovalGate};
use llama_r::services::provider_stack::ProviderStack;
use llama_r::services::router_config::RouterConfig;
use llama_r::services::scope_builder::ScopeBuilder;
use llama_r::services::skill_manager::SkillManager;
use serde_json::json;
use std::collections::VecDeque;
use std::error::Error as StdError;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, RwLock as TokioRwLock, Semaphore};
use tower::ServiceExt;

/// The documented cap. Kept local in the red phase so the tests fail on
/// behaviour (unbounded spawning) rather than on a missing symbol; a later
/// test pins `config::MAX_CONCURRENT_TURNS` to this same number.
const LIMIT: usize = 64;

const SECRET_ENV: &str = "TURN_CONCURRENCY_TEST_SECRET";
const CHANNEL_TOML: &str = r#"
[[channels]]
id = "flood"
agent_id = "billing"
project_id = "proj"
mode = "async"
signature_header = "X-Signature"
auth_env = "TURN_CONCURRENCY_TEST_SECRET"
enabled = true
"#;

/// Process-wide env vars are touched by these tests: serialise them inside this
/// binary and restore the previous values on drop so no sentinel leaks.
static ENV_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

struct EnvGuard {
    previous: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set(entries: &[(&'static str, &str)]) -> Self {
        let previous = entries
            .iter()
            .map(|(name, _)| (*name, std::env::var(name).ok()))
            .collect();
        for (name, value) in entries {
            std::env::set_var(name, value);
        }
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.previous {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

/// Signature checking is orthogonal to concurrency and already has its own
/// published-vector tests; this verifier keeps the flood focused on the gate.
struct AcceptAllVerifier;

impl ChannelSignatureVerifier for AcceptAllVerifier {
    fn verify(&self, _body: &[u8], _header: &str, _secret: &str) -> bool {
        true
    }
}

struct StubProvider;

#[async_trait]
impl LLMProvider for StubProvider {
    fn get_base_url(&self) -> String {
        "http://stub".into()
    }
    async fn health_check(&self) -> Result<(), Box<dyn StdError + Send + Sync>> {
        Ok(())
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>, Box<dyn StdError + Send + Sync>> {
        Ok(Vec::new())
    }
    async fn chat(
        &self,
        _req: ChatRequest,
    ) -> Result<ChatResponse, Box<dyn StdError + Send + Sync>> {
        Err("stub provider is not used on the engine path".into())
    }
    async fn chat_stream(
        &self,
        _req: ChatRequest,
    ) -> Result<
        Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = Result<ChatStreamEvent, Box<dyn StdError + Send + Sync>>,
                    > + Send,
            >,
        >,
        Box<dyn StdError + Send + Sync>,
    > {
        Err("stub provider is not used on the engine path".into())
    }
}

#[derive(Clone, Copy)]
enum Mode {
    /// Sleep briefly so overlapping turns are observable.
    Slow(Duration),
    /// Register one pending approval and wait for a human, like a tool bridge.
    Park,
}

struct FakeEngine {
    mode: Mode,
    gate: Arc<ApprovalGate>,
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    parked: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
}

#[async_trait]
impl AgentEngine for FakeEngine {
    async fn run(&self, req: AgentRunRequest) -> Result<AgentRunResult, String> {
        let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(current, Ordering::SeqCst);
        let result = match self.mode {
            Mode::Slow(delay) => {
                tokio::time::sleep(delay).await;
                Ok(AgentRunResult {
                    text: "slow answer".into(),
                    tool_calls: 0,
                    iterations: 1,
                    model: req.model,
                })
            }
            Mode::Park => {
                let args = json!({"table": "users"});
                let (_id, rx) = self
                    .gate
                    .request_for(Some(req.execution_id), "fake__tool", &args);
                self.parked.fetch_add(1, Ordering::SeqCst);
                match rx.await {
                    Ok(ApprovalDecision::Approved) => Ok(AgentRunResult {
                        text: "approved after parking".into(),
                        tool_calls: 1,
                        iterations: 1,
                        model: req.model,
                    }),
                    Ok(ApprovalDecision::Denied { reason }) => Err(format!("denied: {reason}")),
                    Err(_) => Err("approval sender dropped".into()),
                }
            }
        };
        self.finished.fetch_add(1, Ordering::SeqCst);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }

    async fn run_stream(
        &self,
        _req: AgentRunRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<llama_r::ports::engine::AgentRunEvent>, String> {
        Err("streaming not used by these tests".into())
    }
}

struct World {
    _temp: tempfile::TempDir,
    _guard: EnvGuard,
    app: Router,
    gate: Arc<ApprovalGate>,
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    parked: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
}

fn register_agent(registry: &AgentRegistry) {
    let agent = Agent {
        id: "billing".into(),
        project_id: Some("proj".into()),
        config: AgentConfig {
            name: "billing".into(),
            model: "model-a".into(),
            system_prompt: "you are billing".into(),
            ..Default::default()
        },
    };
    let scope = ScopeBuilder::build(&agent).expect("manifest builds a scope");
    registry.register(agent, scope);
}

async fn world(mode: Mode) -> World {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("channels.toml"), CHANNEL_TOML).unwrap();
    let guard = EnvGuard::set(&[
        ("LLAMA_R_DIR", temp.path().to_str().unwrap()),
        (SECRET_ENV, "test-secret"),
    ]);

    let gate = Arc::new(ApprovalGate::parked());
    let registry = Arc::new(AgentRegistry::new());
    register_agent(&registry);
    let enricher = Arc::new(ContextEnricher::new(
        Arc::new(ContextStore::new()),
        Arc::new(SkillManager::new()),
        "model-a".into(),
        Arc::new(ProviderRegistry::builtins()),
        ProviderKind::Ollama,
    ));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let parked = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let engine = Arc::new(FakeEngine {
        mode,
        gate: gate.clone(),
        in_flight: in_flight.clone(),
        peak: peak.clone(),
        parked: parked.clone(),
        finished: finished.clone(),
    });

    let mut stack = ProviderStack::new(Arc::new(StubProvider), "model-a");
    stack.provider_name = "ollama".into();
    stack.agent_runtime = Some(Arc::new(AgentRuntime {
        registry: registry.clone(),
        engine,
        history: None,
        rag: None,
        enricher: enricher.clone(),
        compactor: Arc::new(NoopCompactor),
        selector: Arc::new(CurrentModelSelector),
    }));

    let state = Arc::new(AppState {
        config: RwLock::new(Config::default()),
        services: Arc::new(TokioRwLock::new(Arc::new(stack))),
        agent_registry: registry,
        skill_manager: Arc::new(SkillManager::new()),
        context_store: Arc::new(ContextStore::new()),
        context_enricher: Mutex::new(enricher),
        metrics: Arc::new(TokenMetrics::new()),
        observability: Arc::new(AppObservability::new()),
        api_running: false.into(),
        grpc_running: false.into(),
        logs: Arc::new(Mutex::new(VecDeque::new())),
        known_mcp_servers: RwLock::new(Vec::new()),
        mcp_registry: Arc::new(StaticMcpRegistry::new()),
        provider_registry: Arc::new(ProviderRegistry::default()),
        history_store: None,
        router_config: RwLock::new(Arc::new(RouterConfig::default())),
        router_healthy: false.into(),
        approval_gate: gate.clone(),
        auto_decider: RwLock::new(None),
        compactor: Arc::new(NoopCompactor),
        selector: RwLock::new(Arc::new(CurrentModelSelector)),
        execution_store: Arc::new(NoOpExecutionStore),
        delegator: OnceLock::new(),
        channel_verifier: Arc::new(AcceptAllVerifier),
        exporter: Arc::new(NoopExporter),
        turn_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TURNS)),
    });
    let app = Router::new()
        .route("/api/webhooks/:channel", post(webhook))
        .with_state(state);

    World {
        _temp: temp,
        _guard: guard,
        app,
        gate,
        in_flight,
        peak,
        parked,
        finished,
    }
}

async fn fire(app: Router, n: usize) -> StatusCode {
    let body = format!(r#"{{"n":{n}}}"#);
    let request = Request::builder()
        .method("POST")
        .uri("/api/webhooks/flood")
        .header("content-type", "application/json")
        .header("x-signature", "any")
        .body(Body::from(body))
        .unwrap();
    app.oneshot(request).await.unwrap().status()
}

async fn wait_until<F: Fn() -> usize>(condition: F, target: usize, budget: Duration) {
    tokio::time::timeout(budget, async {
        loop {
            if condition() >= target {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition reached before the deadline");
}

#[test]
fn the_configured_cap_matches_the_documented_limit() {
    assert_eq!(MAX_CONCURRENT_TURNS, LIMIT);
}

#[tokio::test]
async fn a_flood_of_webhooks_never_exceeds_the_cap() {
    let _lock = ENV_LOCK.lock().await;
    let w = world(Mode::Slow(Duration::from_millis(60))).await;
    let count = LIMIT * 2;

    let statuses = tokio::time::timeout(
        Duration::from_secs(20),
        futures::future::join_all((0..count).map(|n| fire(w.app.clone(), n))),
    )
    .await
    .expect("every webhook is eventually admitted");
    assert!(
        statuses
            .iter()
            .all(|status| *status == StatusCode::ACCEPTED),
        "all signed async webhooks must be acknowledged"
    );
    // The 202 is sent as soon as the turn is spawned, so wait for the tasks to
    // actually enter the engine before reading the observed peak.
    wait_until(
        || w.finished.load(Ordering::SeqCst),
        count,
        Duration::from_secs(20),
    )
    .await;

    let peak = w.peak.load(Ordering::SeqCst);
    assert!(
        peak <= LIMIT,
        "at most {LIMIT} turns may be in flight, observed peak was {peak}"
    );
    assert!(peak > 1, "the test is vacuous if turns never overlap");
    assert_eq!(w.finished.load(Ordering::SeqCst), count);
    assert_eq!(w.in_flight.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_parked_turn_holds_its_permit_until_a_human_decides() {
    let _lock = ENV_LOCK.lock().await;
    let w = world(Mode::Park).await;
    let count = LIMIT;

    let first: Vec<_> = (0..count)
        .map(|n| tokio::spawn(fire(w.app.clone(), n)))
        .collect();
    wait_until(
        || w.parked.load(Ordering::SeqCst),
        count,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(w.in_flight.load(Ordering::SeqCst), count);

    // Every permit is held by a turn waiting on its oneshot. The next request
    // must block in the handler, so no 202 is sent yet.
    let mut extra = tokio::spawn(fire(w.app.clone(), count));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut extra)
            .await
            .is_err(),
        "the {}-th turn must wait while {} turns are parked",
        count + 1,
        count
    );

    let args = json!({"table": "users"});
    let hash = args_hash(&args);
    let pending = w.gate.list_pending();
    assert_eq!(pending.len(), count, "every admitted turn is parked");
    w.gate.decide(pending[0].id, true, hash).unwrap();

    let status = tokio::time::timeout(Duration::from_secs(5), &mut extra)
        .await
        .expect("a released permit admits the waiting turn")
        .unwrap();
    assert_eq!(status, StatusCode::ACCEPTED);
    wait_until(
        || w.parked.load(Ordering::SeqCst),
        count + 1,
        Duration::from_secs(10),
    )
    .await;

    // Unblock every remaining turn so no task outlives this test.
    for pending in w.gate.list_pending() {
        let _ = w.gate.decide(pending.id, true, hash);
    }
    let statuses = tokio::time::timeout(Duration::from_secs(10), futures::future::join_all(first))
        .await
        .expect("all parked turns finish once decided");
    assert!(statuses
        .into_iter()
        .all(|status| status.unwrap() == StatusCode::ACCEPTED));
    // A 202 is sent at spawn time, so joining the request tasks is not proof
    // that the turns themselves ended — wait for the engine's completion count.
    wait_until(
        || w.finished.load(Ordering::SeqCst),
        count + 1,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(w.in_flight.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn permits_are_released_when_turns_finish() {
    let _lock = ENV_LOCK.lock().await;
    let w = world(Mode::Slow(Duration::from_millis(50))).await;

    let first = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join_all((0..LIMIT).map(|n| fire(w.app.clone(), n))),
    )
    .await
    .expect("first batch admitted");
    assert!(first.iter().all(|status| *status == StatusCode::ACCEPTED));
    wait_until(
        || w.finished.load(Ordering::SeqCst),
        LIMIT,
        Duration::from_secs(10),
    )
    .await;

    // A second full batch must be admitted from scratch; if the first batch
    // leaked permits this times out instead of reaching the engine.
    w.peak.store(0, Ordering::SeqCst);
    let second = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join_all((LIMIT..LIMIT * 2).map(|n| fire(w.app.clone(), n))),
    )
    .await
    .expect("permits were returned after the first batch finished");
    assert!(second.iter().all(|status| *status == StatusCode::ACCEPTED));
    wait_until(
        || w.finished.load(Ordering::SeqCst),
        LIMIT * 2,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(w.peak.load(Ordering::SeqCst), LIMIT);
}
