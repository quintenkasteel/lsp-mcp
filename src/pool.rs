//! LSP client pool.
//!
//! Manages one `LspClient` per language server configuration. Clients are started
//! lazily on first use and kept alive for the duration of the process.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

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
    config: Config,
    workspace_root: PathBuf,
}

impl LspPool {
    pub fn new(config: Config, workspace_root: PathBuf) -> Self {
        LspPool {
            inner: Arc::new(Mutex::new(PoolInner {
                clients: HashMap::new(),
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
    /// Returns the client and the `languageId` string to use with `textDocument/didOpen`.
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
                        "No LSP server configured for extension '{ext}'. Add a [[servers]] entry to lsp-mcp.toml"
                    )
                })?
                .clone();
            let lang_id = cfg.language_id_for_ext(&ext);
            (cfg, lang_id)
        };

        let client = self.get_or_start(&server_cfg).await?;
        Ok((client, language_id))
    }

    /// Get the running client for a server, starting it if necessary.
    async fn get_or_start(&self, cfg: &ServerConfig) -> Result<Arc<Mutex<LspClient>>> {
        let mut inner = self.inner.lock().await;

        if let Some(client) = inner.clients.get(&cfg.name) {
            return Ok(Arc::clone(client));
        }

        tracing::info!("Starting LSP server: {}", cfg.name);
        let workspace = inner.workspace_root.clone();
        let client = LspClient::start(cfg, &workspace)
            .await
            .with_context(|| format!("Failed to start LSP server '{}'", cfg.name))?;

        let arc = Arc::new(Mutex::new(client));
        inner.clients.insert(cfg.name.clone(), Arc::clone(&arc));
        Ok(arc)
    }

    /// List all configured server names (used by workspace_symbols).
    #[allow(dead_code)]
    pub async fn configured_servers(&self) -> Vec<String> {
        let inner = self.inner.lock().await;
        inner.config.servers.iter().map(|s| s.name.clone()).collect()
    }
}
