//! Document state cache.
//!
//! Tracks which files have been opened and synced with each LSP server by storing
//! a SHA-256 hash of the content last sent. A hash mismatch triggers a re-sync.
//!
//! Designed for minimal lock contention: the mutex is held only for the
//! microsecond required to read or write a single hash, never across I/O or
//! channel operations.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Shared document state cache — cheap to clone.
#[derive(Clone, Default)]
pub struct DocumentCache {
    /// (server_name, file_uri) → SHA-256 hex hash of last-synced content.
    inner: Arc<Mutex<HashMap<(String, String), String>>>,
}

impl DocumentCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the last-synced content hash for a (server, uri) pair,
    /// or `None` if the file has never been opened with this server.
    pub async fn get(&self, server: &str, uri: &str) -> Option<String> {
        let map = self.inner.lock().await;
        map.get(&(server.to_string(), uri.to_string())).cloned()
    }

    /// Record the content hash for a (server, uri) pair after a successful sync.
    pub async fn set(&self, server: &str, uri: String, hash: String) {
        let mut map = self.inner.lock().await;
        map.insert((server.to_string(), uri), hash);
    }
}
