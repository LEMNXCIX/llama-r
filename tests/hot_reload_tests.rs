//! Hot-reload coalesces watcher events and reloads with the IDs published by
//! the MCP callback, not with the boot-time list.
//!
//! The debounce core is exercised through a plain channel rather than the OS
//! watcher: notify's event timing varies across platforms, while the contract
//! under test is the loop's own timing and single-flight behaviour. The last
//! test drives the real `AppState` publish helper used by the watch callback.

use async_trait::async_trait;
use llama_r::adapters::mcp::StaticMcpRegistry;
use llama_r::api::handlers::AppState;
use llama_r::context::store::ContextStore;
use llama_r::core::hot_reload::{
    run_reload_loop, McpIdsFn, McpReloadFn, ReloadFn, RELOAD_DEBOUNCE,
};
use llama_r::domain::models::{ChatRequest, ChatResponse, ChatStreamEvent, ModelInfo};
use llama_r::ports::mcp::McpServerRegistry;
use llama_r::providers::LLMProvider;
use llama_r::runtime::{build_app_state, mcp_reload_callback};
use llama_r::services::agent_registry::AgentRegistry;
use llama_r::services::provider_stack::ProviderStack;
use llama_r::services::skill_manager::SkillManager;
use std::collections::VecDeque;
use std::error::Error;
use std::fs;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_stream::Stream;

/// No endpoint under test reaches the provider; this only satisfies the trait.
struct InertProvider;

#[async_trait]
impl LLMProvider for InertProvider {
    fn get_base_url(&self) -> String {
        "http://inert".to_string()
    }
    async fn health_check(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        Ok(())
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
    async fn chat(
        &self,
        _request: ChatRequest,
    ) -> Result<ChatResponse, Box<dyn Error + Send + Sync>> {
        Err("not reached".into())
    }
    async fn chat_stream(
        &self,
        _request: ChatRequest,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<ChatStreamEvent, Box<dyn Error + Send + Sync>>> + Send>>,
        Box<dyn Error + Send + Sync>,
    > {
        Err("not reached".into())
    }
}

fn test_state() -> Arc<AppState> {
    build_app_state(
        ProviderStack::new(Arc::new(InertProvider), "fallback-model"),
        Arc::new(AgentRegistry::new()),
        Arc::new(SkillManager::new()),
        Arc::new(ContextStore::new()),
        Arc::new(Mutex::new(VecDeque::new())),
        vec!["boot-id".into()],
        Arc::new(StaticMcpRegistry::new()) as Arc<dyn McpServerRegistry>,
        None,
    )
}

/// Spawn the real debounce loop with a counted reload hook and no MCP callback.
/// Returning the join handle lets every test drop the sender and await the task
/// before finishing, so no watcher or task is left behind.
fn spawn_loop(
    ids: McpIdsFn,
    mcp_reload: Option<McpReloadFn>,
    on_reload: ReloadFn,
) -> (mpsc::Sender<()>, JoinHandle<()>, Arc<AtomicUsize>) {
    let (tx, rx) = mpsc::channel(64);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let hook: ReloadFn = Arc::new(move |ids| {
        counter.fetch_add(1, Ordering::SeqCst);
        on_reload(ids);
    });
    let handle = tokio::spawn(run_reload_loop(rx, ids, mcp_reload, hook, RELOAD_DEBOUNCE));
    (tx, handle, calls)
}

/// Close the event channel and wait for the loop to finish: the debounce timer
/// must be allowed to complete before the process ends, but a hung loop must
/// fail the test instead of leaking a task.
async fn finish(tx: mpsc::Sender<()>, handle: JoinHandle<()>) {
    drop(tx);
    timeout(Duration::from_secs(3), handle)
        .await
        .expect("reload loop did not finish")
        .expect("reload loop panicked");
}

#[tokio::test]
async fn three_rapid_events_cause_exactly_one_debounced_reload() {
    let first_reload = Arc::new(Mutex::new(None::<Instant>));
    let at = first_reload.clone();
    let (tx, handle, calls) = spawn_loop(
        Arc::new(Vec::new),
        None,
        Arc::new(move |_| {
            let mut guard = at.lock().unwrap();
            if guard.is_none() {
                *guard = Some(Instant::now());
            }
        }),
    );

    let started = Instant::now();
    for _ in 0..3 {
        tx.send(()).await.unwrap();
    }
    sleep(RELOAD_DEBOUNCE * 4).await;
    finish(tx, handle).await;

    assert_eq!(calls.load(Ordering::SeqCst), 1, "burst must coalesce");
    let first = first_reload.lock().unwrap().unwrap();
    assert!(
        first.duration_since(started) >= RELOAD_DEBOUNCE,
        "reload ran before the debounce elapsed"
    );
}

#[tokio::test]
async fn an_event_during_the_debounce_gets_a_follow_up_cycle() {
    let (tx, handle, calls) = spawn_loop(Arc::new(Vec::new), None, Arc::new(|_| {}));

    tx.send(()).await.unwrap();
    // Inside the 150 ms quiet window, after the burst has been drained.
    sleep(Duration::from_millis(40)).await;
    tx.send(()).await.unwrap();
    sleep(RELOAD_DEBOUNCE * 5).await;
    finish(tx, handle).await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the event seen during the sleep must not be lost"
    );
}

#[tokio::test]
async fn reload_all_receives_ids_published_by_the_mcp_callback() {
    let live_ids = Arc::new(Mutex::new(vec!["boot-id".to_string()]));
    let ids_for_closure = live_ids.clone();
    let ids: McpIdsFn = Arc::new(move || ids_for_closure.lock().unwrap().clone());

    // The watch callback publishes the new IDs on AppState; the reload loop's
    // closure reads them back. A boot-time copy could never observe this.
    let ids_for_callback = live_ids.clone();
    let mcp_reload: McpReloadFn = Arc::new(move || {
        *ids_for_callback.lock().unwrap() = vec!["new-id".to_string()];
    });

    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen_by_hook = seen.clone();
    let (tx, handle, calls) = spawn_loop(
        ids,
        Some(mcp_reload),
        Arc::new(move |ids| seen_by_hook.lock().unwrap().push(ids.to_vec())),
    );

    tx.send(()).await.unwrap();
    sleep(RELOAD_DEBOUNCE * 4).await;
    finish(tx, handle).await;

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![vec!["new-id".to_string()]],
        "reload_all must see the live IDs, not the boot list"
    );
}

#[test]
fn mcp_reload_publishes_reread_ids_on_live_state() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("mcp-servers");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("new-server.toml"),
        "id = \"new-id\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1\"\nauth = \"none\"\n",
    )
    .unwrap();

    let state = test_state();
    let registry = Arc::new(StaticMcpRegistry::new());
    assert_eq!(state.mcp_server_ids(), vec!["boot-id".to_string()]);

    // Invoke the same callback `build_runtime` hands to `HotReloader`.
    let callback = mcp_reload_callback(registry, dir, state.clone());
    callback();

    assert_eq!(state.mcp_server_ids(), vec!["new-id".to_string()]);
}
