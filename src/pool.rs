//! LSP client pool.
//!
//! Manages one `LspClient` per language server configuration. Clients are started
//! lazily on first use and kept alive for the duration of the process.
//!
//! Resilience: if a client's background tasks have all exited (detected via the
//! per-client `CancellationToken`), the pool removes the dead client and restarts
//! the server with exponential backoff. After 5 consecutive restart failures the
//! pool returns an error to the caller rather than looping indefinitely.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, ServerConfig};
use crate::lsp::LspClient;

/// Shared LSP client pool, cheap to clone.
#[derive(Clone)]
pub struct LspPool {
    inner: Arc<Mutex<PoolInner>>,
}

struct PoolInner {
    /// Running clients, keyed by server name.
    clients: HashMap<String, Arc<Mutex<LspClient>>>,
    /// Per-server cancellation tokens, stored separately so we can check
    /// liveness without acquiring the heavyweight client mutex.
    cancel_tokens: HashMap<String, CancellationToken>,
    /// Number of consecutive restart attempts per server.
    /// Reset to 0 on a successful start.
    restart_counts: HashMap<String, u32>,
    config: Config,
    workspace_root: PathBuf,
}

impl LspPool {
    pub fn new(config: Config, workspace_root: PathBuf) -> Self {
        LspPool {
            inner: Arc::new(Mutex::new(PoolInner {
                clients: HashMap::new(),
                cancel_tokens: HashMap::new(),
                restart_counts: HashMap::new(),
                config,
                workspace_root,
            })),
        }
    }

    /// Find the server config for a file extension.
    pub async fn server_for_ext(&self, ext: &str) -> Option<ServerConfig> {
        let inner = self.inner.lock().await;
        inner.config.server_for_ext(ext).cloned()
    }

    /// Get (or lazily start) the LSP client for the given file path.
    ///
    /// If the current client for the matching server has died, it is removed and
    /// the server is restarted with exponential backoff.
    pub async fn get_for_file(
        &self,
        path: &Path,
    ) -> Result<(Arc<Mutex<LspClient>>, String)> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();

        let (server_cfg, language_id) = {
            let inner = self.inner.lock().await;
            let cfg = inner
                .config
                .server_for_ext(&ext)
                .with_context(|| {
                    format!(
                        "No LSP server configured for extension '{ext}'. \
                         Add a [[servers]] entry to lsp-mcp.toml"
                    )
                })?
                .clone();
            let lang_id = cfg.language_id_for_ext(&ext);
            (cfg, lang_id)
        };

        let client = self.get_or_start(&server_cfg).await?;
        Ok((client, language_id))
    }

    /// Get the running client for a server, starting (or restarting) it if needed.
    ///
    /// Checks the per-server `CancellationToken` to detect dead clients without
    /// acquiring the heavyweight client mutex. Dead clients are removed and
    /// restarted with exponential backoff (100 ms → 200 ms → 400 ms → 800 ms →
    /// 1600 ms). After 5 consecutive failures the method returns an error.
    async fn get_or_start(&self, cfg: &ServerConfig) -> Result<Arc<Mutex<LspClient>>> {
        // Fast path: live client already exists.
        {
            let inner = self.inner.lock().await;
            if let Some(token) = inner.cancel_tokens.get(&cfg.name) {
                if !token.is_cancelled() {
                    return Ok(Arc::clone(inner.clients.get(&cfg.name).unwrap()));
                }
                tracing::warn!(server = %cfg.name, "LSP client detected dead, will restart");
            }
        }

        // Slow path: dead or absent — remove stale entry and restart.
        let restart_count = {
            let mut inner = self.inner.lock().await;
            inner.clients.remove(&cfg.name);
            inner.cancel_tokens.remove(&cfg.name);
            let count = inner.restart_counts.entry(cfg.name.clone()).or_insert(0);
            *count += 1;
            *count
        };

        if restart_count > 5 {
            anyhow::bail!(
                "LSP server '{}' has crashed {} consecutive time(s). \
                 Refusing to restart. Fix the server configuration and restart lsp-mcp.",
                cfg.name,
                restart_count
            );
        }

        // Exponential backoff: 100ms × 2^(attempt-1), capped at ~25 s.
        if restart_count > 1 {
            let backoff_ms = 100u64 * 2u64.pow((restart_count - 2).min(8));
            tracing::info!(
                server = %cfg.name,
                "Waiting {backoff_ms}ms before restart (attempt {restart_count})"
            );
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }

        let workspace = {
            let inner = self.inner.lock().await;
            inner.workspace_root.clone()
        };

        tracing::info!(server = %cfg.name, "Starting LSP server");
        let client = LspClient::start(cfg, &workspace)
            .await
            .with_context(|| format!("Failed to start LSP server '{}'", cfg.name))?;

        let cancel = client.cancel_token();
        let arc = Arc::new(Mutex::new(client));

        {
            let mut inner = self.inner.lock().await;
            inner.clients.insert(cfg.name.clone(), Arc::clone(&arc));
            inner.cancel_tokens.insert(cfg.name.clone(), cancel);
            // Reset consecutive failure count after a successful start.
            inner.restart_counts.insert(cfg.name.clone(), 0);
        }

        Ok(arc)
    }

    /// Gracefully shut down all running LSP servers.
    ///
    /// For each live client: sends `shutdown` + `exit`, waits up to 5 seconds
    /// for the child to exit, then force-kills it if needed.
    pub async fn shutdown(&self) {
        let names: Vec<String> = {
            let inner = self.inner.lock().await;
            inner.clients.keys().cloned().collect()
        };

        for name in names {
            let client_arc = {
                let mut inner = self.inner.lock().await;
                inner.cancel_tokens.remove(&name);
                inner.clients.remove(&name)
            };
            if let Some(arc) = client_arc {
                let mut client = arc.lock().await;
                if client.is_alive() {
                    tracing::info!(server = %name, "Sending graceful shutdown");
                    client.graceful_shutdown().await;
                } else {
                    tracing::debug!(server = %name, "Client already dead, skipping graceful shutdown");
                }
            }
        }
    }

    /// List all configured server names (used by workspace_symbols).
    #[allow(dead_code)]
    pub async fn configured_servers(&self) -> Vec<String> {
        let inner = self.inner.lock().await;
        inner.config.servers.iter().map(|s| s.name.clone()).collect()
    }
}
