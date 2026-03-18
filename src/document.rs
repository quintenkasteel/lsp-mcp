//! Document state cache.
//!
//! Tracks which files have been opened and synced with each LSP server by
//! storing a SHA-256 hash and monotonic version number of the last-synced
//! content. The version is incremented on every `textDocument/didChange` so
//! the LSP server can detect out-of-order notifications.
//!
//! Designed for minimal lock contention: the mutex is held only for the
//! microsecond required to read or write a single entry, never across I/O.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// State for a single document opened with a specific LSP server.
#[derive(Clone)]
pub struct DocEntry {
    /// SHA-256 hex hash of the last-synced content.
    pub hash: String,
    /// LSP document version number, starting at 1, incremented on each change.
    pub version: i32,
}

/// Shared document state cache — cheap to clone (Arc-backed).
#[derive(Clone, Default)]
pub struct DocumentCache {
    /// (server_name, file_uri) → last-synced entry.
    inner: Arc<Mutex<HashMap<(String, String), DocEntry>>>,
}

impl DocumentCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the last-synced entry for a (server, uri) pair,
    /// or `None` if the file has never been opened with this server.
    pub async fn get(&self, server: &str, uri: &str) -> Option<DocEntry> {
        let map = self.inner.lock().await;
        map.get(&(server.to_string(), uri.to_string())).cloned()
    }

    /// Record a new entry for a (server, uri) pair after a successful sync.
    pub async fn set(&self, server: &str, uri: String, entry: DocEntry) {
        let mut map = self.inner.lock().await;
        map.insert((server.to_string(), uri), entry);
    }
}
