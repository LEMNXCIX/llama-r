//! Hot reload of agent and MCP connection manifests.
//!
//! `watch()` filters notify events down to a channel of relevant-change
//! markers; `run_reload_loop` owns the debounce and single-flight contract.
//! Keeping the loop separate makes its timing testable without depending on
//! the OS watcher's event scheduling.

use crate::services::agent_registry::AgentRegistry;
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::sleep;

/// Quiet period between the last relevant change in a burst and one reload.
pub const RELOAD_DEBOUNCE: Duration = Duration::from_millis(150);

/// Reads the *live* MCP server IDs. The watcher holds a closure over
/// `AppState`, so a reload sees IDs the MCP callback just published rather
/// than the boot-time list captured when the reloader was created.
pub type McpIdsFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
pub type McpReloadFn = Arc<dyn Fn() + Send + Sync>;
/// Performs the agent reload with the IDs resolved for this cycle.
pub type ReloadFn = Arc<dyn Fn(&[String]) + Send + Sync>;

pub struct HotReloader {
    registry: Arc<AgentRegistry>,
    mcp_server_ids: McpIdsFn,
    /// Optional callback to reload MCP server configs at runtime.
    mcp_reload: Option<McpReloadFn>,
}

impl HotReloader {
    pub fn new(registry: Arc<AgentRegistry>, mcp_server_ids: McpIdsFn) -> Self {
        Self {
            registry,
            mcp_server_ids,
            mcp_reload: None,
        }
    }

    /// Attach a callback that reloads MCP server configs.
    pub fn with_mcp_reload(mut self, reload: McpReloadFn) -> Self {
        self.mcp_reload = Some(reload);
        self
    }

    pub fn watch<P: AsRef<Path>>(&self, path: P) -> notify::Result<()> {
        let (raw_tx, mut raw_rx) = mpsc::channel(256);

        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                if let Ok(event) = res {
                    let _ = raw_tx.blocking_send(event);
                }
            },
            Config::default(),
        )?;

        let base_path: PathBuf = path.as_ref().to_path_buf();
        watcher.watch(&base_path, RecursiveMode::Recursive)?;

        let logs_dir = base_path.join("logs");
        let _ = std::fs::create_dir_all(&logs_dir);
        let canonical_logs_dir =
            std::fs::canonicalize(&logs_dir).unwrap_or_else(|_| logs_dir.clone());

        let (event_tx, event_rx) = mpsc::channel(256);
        let registry = self.registry.clone();
        let mcp_server_ids = self.mcp_server_ids.clone();
        let mcp_reload = self.mcp_reload.clone();

        // Event intake: the watcher's lifetime is tied to this task, so the OS
        // watch never outlives the process. Only relevant, non-log changes are
        // turned into reload requests.
        tokio::spawn(async move {
            let _watcher = watcher;

            while let Some(event) = raw_rx.recv().await {
                if !is_relevant(&event) || is_log_event(&event, &canonical_logs_dir) {
                    continue;
                }
                if event_tx.send(()).await.is_err() {
                    break;
                }
            }
        });

        let on_reload: ReloadFn = Arc::new(move |ids| {
            if let Err(err) = registry.reload_all(ids) {
                tracing::error!(error = %err, "Failed to reload agents");
            }
        });
        tokio::spawn(run_reload_loop(
            event_rx,
            mcp_server_ids,
            mcp_reload,
            on_reload,
            RELOAD_DEBOUNCE,
        ));

        Ok(())
    }
}

fn is_relevant(event: &Event) -> bool {
    event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove()
}

fn is_log_event(event: &Event, canonical_logs_dir: &Path) -> bool {
    event.paths.iter().any(|p| {
        if p.to_string_lossy().contains(".log") {
            return true;
        }
        let canonical_path = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        canonical_path.starts_with(canonical_logs_dir)
    })
}

/// Try to own one reload cycle. A caller that finds a cycle already running
/// does not start a competing one; it arms `pending` so the owner runs a
/// follow-up pass after it finishes.
fn request_cycle(reloading: &AtomicBool, pending: &AtomicBool) -> bool {
    if reloading
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        pending.store(true, Ordering::SeqCst);
        false
    } else {
        true
    }
}

/// Debounce/single-flight core of the watcher.
///
/// A burst of changes queued together produces exactly one reload after
/// `debounce`. A change that arrives *while the debounce timer is running* is
/// observed by the `select!` and makes the owner run a second cycle, so it is
/// never silently dropped by the drain. IDs are read from `mcp_server_ids` at
/// reload time, after the MCP callback has published them.
pub async fn run_reload_loop(
    mut events: mpsc::Receiver<()>,
    mcp_server_ids: McpIdsFn,
    mcp_reload: Option<McpReloadFn>,
    on_reload: ReloadFn,
    debounce: Duration,
) {
    let reloading = AtomicBool::new(false);
    let pending = AtomicBool::new(false);

    // Wait for the first relevant change of a burst.
    while events.recv().await.is_some() {
        // Everything already queued belongs to this burst: coalesce it before
        // starting the quiet period so three rapid writes cost one reload.
        while events.try_recv().is_ok() {}

        if !request_cycle(&reloading, &pending) {
            continue;
        }

        // The owner may run more than one cycle when changes arrive while it
        // is working. Each pass has its own debounce window.
        loop {
            let mut timer = Box::pin(sleep(debounce));
            loop {
                tokio::select! {
                    _ = &mut timer => break,
                    maybe = events.recv() => {
                        if maybe.is_none() {
                            // Producer gone: finish this cycle rather than
                            // spinning on a closed channel.
                            break;
                        }
                        request_cycle(&reloading, &pending);
                    }
                }
            }
            // Any events queued between the timer firing and this point are
            // already covered by this cycle and are deliberately discarded.
            while events.try_recv().is_ok() {}

            // Publish the re-read MCP IDs first: resolving them afterwards
            // means even the first cycle after a config change reloads agents
            // against the new set instead of one cycle behind it.
            if let Some(ref reload) = mcp_reload {
                reload();
            }
            let ids = (mcp_server_ids)();
            on_reload(&ids);

            // Cleanup guard: release ownership *before* reading `pending`, so
            // a request arriving in between either wins `reloading` itself or
            // is picked up here. A pending follow-up re-arms this same loop.
            reloading.store(false, Ordering::Release);
            if pending.swap(false, Ordering::AcqRel) && request_cycle(&reloading, &pending) {
                continue;
            }
            break;
        }
    }
}
