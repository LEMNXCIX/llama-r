//! AppState exposes its config and router config as replaceable snapshots.
//!
//! The settings Apply rotates the admin token and the router thresholds in
//! one swap; readers must take a snapshot so no `RwLock` guard is held across
//! an `.await`. These tests pin both halves of that contract against a real
//! `AppState` built by the production constructor.

use async_trait::async_trait;
use llama_r::adapters::mcp::StaticMcpRegistry;
use llama_r::api::handlers::AppState;
use llama_r::context::store::ContextStore;
use llama_r::domain::models::{ChatRequest, ChatResponse, ChatStreamEvent, ModelInfo};
use llama_r::ports::mcp::McpServerRegistry;
use llama_r::providers::LLMProvider;
use llama_r::runtime::build_app_state;
use llama_r::services::agent_registry::AgentRegistry;
use llama_r::services::provider_stack::ProviderStack;
use llama_r::services::skill_manager::SkillManager;
use std::collections::VecDeque;
use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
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
        Vec::new(),
        Arc::new(StaticMcpRegistry::new()) as Arc<dyn McpServerRegistry>,
        None,
    )
}

#[test]
fn config_snapshot_is_an_independent_clone() {
    let state = test_state();
    let mut snapshot = state.config_snapshot();
    snapshot.admin_token = Some("other".into());
    snapshot.park_grace_ms = 9999;

    let current = state.config_snapshot();
    assert_ne!(current.admin_token.as_deref(), Some("other"));
    assert_ne!(current.park_grace_ms, 9999);
}

#[test]
fn router_config_snapshot_is_an_independent_arc() {
    let state = test_state();
    let mut snapshot = (*state.router_config_snapshot()).clone();
    snapshot.min_confidence = 0.77;

    assert!((state.router_config_snapshot().min_confidence - 0.77).abs() > f32::EPSILON);
}

#[test]
fn apply_config_rotates_token_thresholds_and_timings() {
    let state = test_state();
    let mut config = state.config_snapshot();
    config.admin_token = Some("new-token".into());
    config.park_grace_ms = 42;
    let mut router = (*state.router_config_snapshot()).clone();
    router.min_confidence = 0.9;
    router.enabled = true;

    state.apply_config(config, Arc::new(router));

    assert_eq!(
        state.config_snapshot().admin_token.as_deref(),
        Some("new-token")
    );
    assert_eq!(state.config_snapshot().park_grace_ms, 42);
    let rotated = state.router_config_snapshot();
    assert!((rotated.min_confidence - 0.9).abs() < f32::EPSILON);
    assert!(rotated.enabled);
}
