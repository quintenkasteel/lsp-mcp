//! Document state cache.
//!
//! Tracks which files have been opened/synced with each LSP server.
//! Each entry maps a file URI to the SHA-256 hash of the content last
//! sent to the server, so we can detect changes without re-reading files
//! on every call.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Shared document state cache, cheap to clone.
#[derive(Clone, Default)]
pub struct DocumentCache {
    /// (server_name, file_uri) → content_hash
    inner: Arc<Mutex<HashMap<(String, String), String>>>,
}

impl DocumentCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Get the mutable document state map for a specific server.
    ///
    /// The returned guard gives access to a `HashMap<file_uri, content_hash>`
    /// scoped to that server. Pass this into `LspClient::ensure_open`.
    pub async fn server_state(&self, server_name: &str) -> ServerState<'_> {
        ServerState {
            cache: self.inner.lock().await,
            server_name: server_name.to_string(),
        }
    }
}

/// A scoped view of the document cache for a single server.
/// Implements `DerefMut` into a `HashMap<String, String>` over the lifetime
/// of the lock guard, but filters by server name transparently.
pub struct ServerState<'a> {
    cache: tokio::sync::MutexGuard<'a, HashMap<(String, String), String>>,
    server_name: String,
}

impl ServerState<'_> {
    /// Build a temporary HashMap<uri, hash> for this server, mutate it,
    /// then flush changes back. Used by `LspClient::ensure_open`.
    pub fn get_doc_map(&mut self) -> HashMap<String, String> {
        self.cache
            .iter()
            .filter_map(|((sn, uri), hash)| {
                if sn == &self.server_name {
                    Some((uri.clone(), hash.clone()))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Write an updated doc map back into the shared cache.
    pub fn put_doc_map(&mut self, map: HashMap<String, String>) {
        // Remove stale entries for this server.
        self.cache
            .retain(|(sn, _), _| sn != &self.server_name);
        // Insert updated entries.
        for (uri, hash) in map {
            self.cache.insert((self.server_name.clone(), uri), hash);
        }
    }
}
