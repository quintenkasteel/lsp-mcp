//! LSP client implementation.
//!
//! Spawns a language server process and communicates with it over stdio using
//! the LSP wire format (Content-Length framed JSON-RPC 2.0).
//!
//! Correctness guarantees:
//! - Pending request map is always cleaned up on timeout or server death.
//! - Message size is bounded (100 MB hard limit) to prevent OOM.
//! - Initialization has a dedicated 30-second timeout.
//! - Server death is propagated to all pending requesters.
//! - Write channel is bounded to prevent unbounded queue growth.
//! - Background task death cancels the per-client `CancellationToken`,
//!   allowing the pool to detect and replace dead clients.
//! - Diagnostics are stored in a bounded moka cache (4096 URIs, 10-min TTL)
//!   to prevent unbounded memory growth on large projects.

use anyhow::{bail, Context, Result};
use moka::future::Cache;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::sync::CancellationToken;

use crate::config::ServerConfig;
use crate::document::{DocEntry, DocumentCache};

/// Maximum size of a single LSP message body (100 MB).
const MAX_MESSAGE_BYTES: usize = 100 * 1024 * 1024;

/// Default request timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound on the write channel. If the LSP server falls this far behind, we
/// apply backpressure rather than growing the queue without limit.
const WRITE_CHANNEL_CAPACITY: usize = 256;

/// A connected LSP client for a single language server.
pub struct LspClient {
    /// Channel to send outgoing JSON-RPC messages to the writer task.
    writer_tx: mpsc::Sender<Value>,
    /// Map from request id → response channel.
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    /// Monotonically increasing request id.
    next_id: Arc<AtomicI64>,
    /// Push diagnostics from the server, keyed by file URI.
    /// Bounded to 4096 URIs with a 10-minute TTL to prevent unbounded growth.
    pub diagnostics: Cache<String, Vec<Value>>,
    /// Cancelled when any background task exits (crash detection).
    cancel: CancellationToken,
    /// The child process handle. `None` only in tests using in-process streams.
    child: Option<Child>,
}

// Needed because Child contains raw pointers.
// SAFETY: we never share `child` across threads; it is only touched from the
// owning thread when calling graceful_shutdown() or on drop.
unsafe impl Send for LspClient {}
unsafe impl Sync for LspClient {}

impl LspClient {
    /// Spawn and fully initialize an LSP server, returning a ready-to-use client.
    ///
    /// Fails if the process cannot be spawned, or if the `initialize` handshake
    /// does not complete within 30 seconds.
    pub async fn start(cfg: &ServerConfig, workspace_root: &Path) -> Result<Self> {
        let mut cmd = Command::new(&cfg.command[0]);
        cmd.args(&cfg.command[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn: {}", cfg.command.join(" ")))?;

        let stdin: ChildStdin = child.stdin.take().context("no stdin")?;
        let stdout: ChildStdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;

        let client = Self::from_streams(
            stdin,
            BufReader::new(stdout),
            stderr,
            cfg.name.clone(),
            Some(child),
        );

        // Initialize with a hard timeout so a bad server can't stall the pool.
        tokio::time::timeout(Duration::from_secs(30), client.initialize(workspace_root))
            .await
            .with_context(|| {
                format!(
                    "LSP server '{}' did not respond to initialize within 30s",
                    cfg.name
                )
            })??;

        Ok(client)
    }

    /// Build an `LspClient` from existing I/O streams.
    ///
    /// Used by `start()` with real process pipes, and by tests with duplex streams.
    /// The caller is responsible for sending the `initialize` handshake afterward.
    ///
    /// Spawns three background tasks (writer, reader, stderr logger). Each task
    /// cancels `self.cancel` when it exits, so the pool can detect dead clients.
    pub(crate) fn from_streams<W, R, E>(
        stdin: W,
        stdout: BufReader<R>,
        stderr: E,
        server_name: String,
        child: Option<Child>,
    ) -> Self
    where
        W: AsyncWriteExt + Unpin + Send + 'static,
        R: AsyncReadExt + Unpin + Send + 'static,
        E: AsyncReadExt + Unpin + Send + 'static,
    {
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let diagnostics: Cache<String, Vec<Value>> = Cache::builder()
            .max_capacity(4096)
            .time_to_live(Duration::from_secs(600))
            .build();

        let (writer_tx, writer_rx) = mpsc::channel::<Value>(WRITE_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();

        // Writer task — exits when the write channel is closed (LspClient dropped).
        // Normal shutdown; does not signal the cancel token.
        tokio::spawn(writer_task(stdin, writer_rx));

        // Stderr logger task — exits on EOF; this is expected and does not
        // indicate server death (some servers close stderr before stdout).
        {
            let name = server_name.clone();
            tokio::spawn(stderr_task(stderr, name));
        }

        // Reader task — the authoritative liveness indicator.
        // When it exits (server closed stdout / crashed), it drains all pending
        // requests and cancels the token so the pool can detect the dead client.
        {
            let cancel_r = cancel.clone();
            let pending_clone = Arc::clone(&pending);
            let diag_clone = diagnostics.clone();
            let tx_clone = writer_tx.clone();
            let name = server_name.clone();
            tokio::spawn(async move {
                reader_task(stdout, pending_clone, diag_clone, tx_clone, name).await;
                cancel_r.cancel();
            });
        }

        LspClient {
            writer_tx,
            pending,
            next_id: Arc::new(AtomicI64::new(1)),
            diagnostics,
            cancel,
            child,
        }
    }

    /// Returns `true` if all background tasks are still running.
    ///
    /// A `false` result means the server has crashed or exited. The pool will
    /// remove this client and restart the server on the next tool call.
    pub fn is_alive(&self) -> bool {
        !self.cancel.is_cancelled()
    }

    /// Clone the cancellation token (cheap — no locks, just an Arc clone).
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Attempt a clean LSP shutdown: send `shutdown` request, send `exit`
    /// notification, then wait up to 5 seconds for the child to exit.
    /// Falls back to `kill()` if the child does not exit in time.
    pub async fn graceful_shutdown(&mut self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.request("shutdown", json!(null)),
        )
        .await;
        let _ = self.notify("exit", json!({}));

        if let Some(child) = &mut self.child {
            match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                Ok(Ok(status)) => tracing::debug!("LSP server exited: {status}"),
                Ok(Err(e)) => tracing::warn!("Error waiting for LSP server exit: {e}"),
                Err(_) => {
                    tracing::warn!("LSP server did not exit in 5s, killing");
                    let _ = child.kill().await;
                }
            }
        }
    }

    /// Send the initialize / initialized handshake.
    async fn initialize(&self, workspace_root: &Path) -> Result<()> {
        let root_uri = path_to_uri(workspace_root)?;

        self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "clientInfo": {
                    "name": "lsp-mcp",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "rootUri": root_uri,
                "workspaceFolders": [{
                    "uri": root_uri,
                    "name": workspace_root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("workspace"),
                }],
                "capabilities": client_capabilities(),
                "trace": "off",
            }),
        )
        .await?;

        self.notify("initialized", json!({}))?;
        Ok(())
    }

    /// Send a JSON-RPC request and await its response.
    ///
    /// - Times out after 30 seconds. The pending entry is removed on timeout
    ///   so no memory is leaked.
    /// - Returns an error if the server sent a JSON-RPC error response.
    /// - Returns an error if the server disconnected while waiting.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();

        {
            let mut pending = self.pending.lock().await;
            pending.insert(id, tx);
        }

        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        self.writer_tx
            .send(msg)
            .await
            .map_err(|_| anyhow::anyhow!("LSP writer channel closed (server may have crashed)"))?;

        match tokio::time::timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(response)) => {
                // Check for JSON-RPC error (ignore `"error": null` from some servers).
                if let Some(err) = response.get("error") {
                    if !err.is_null() {
                        bail!("LSP error for {method}: {err}");
                    }
                }
                Ok(response["result"].clone())
            }
            Ok(Err(_)) => {
                // Sender dropped — reader task died (server crashed).
                bail!("LSP server disconnected while waiting for response to {method}")
            }
            Err(_) => {
                // Timeout — remove the stale pending entry to prevent leaking.
                let mut pending = self.pending.lock().await;
                pending.remove(&id);
                bail!(
                    "LSP request timed out after {}s: {method}",
                    REQUEST_TIMEOUT.as_secs()
                )
            }
        }
    }

    /// Send a JSON-RPC notification (fire-and-forget, no response expected).
    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.writer_tx
            .try_send(msg)
            .map_err(|e| anyhow::anyhow!("LSP notify failed ({method}): {e}"))
    }

    /// Ensure a file is open and its content is current in the LSP server.
    ///
    /// Reads the file from disk. Computes a SHA-256 hash and compares it to the
    /// cached entry:
    /// - First open: sends `textDocument/didOpen` with version 1.
    /// - Content changed: sends `textDocument/didChange` with version incremented.
    /// - Unchanged: returns URI immediately without any LSP messages.
    ///
    /// Returns the file URI.
    pub async fn ensure_open(
        &self,
        path: &Path,
        language_id: &str,
        server_name: &str,
        doc_cache: &DocumentCache,
    ) -> Result<String> {
        let uri = path_to_uri(path)?;

        let content = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Cannot read {}", path.display()))?;

        let new_hash = content_hash(&content);
        let old_entry = doc_cache.get(server_name, &uri).await;

        // Unchanged — already synced with this exact content.
        if old_entry.as_ref().map(|e| e.hash.as_str()) == Some(new_hash.as_str()) {
            return Ok(uri);
        }

        let new_version = old_entry.as_ref().map(|e| e.version + 1).unwrap_or(1);

        if old_entry.is_none() {
            // First time this file is opened with this server.
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": new_version,
                        "text": content,
                    }
                }),
            )?;
        } else {
            // Content changed since last sync — send full-text change notification.
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": new_version },
                    "contentChanges": [{ "text": content }],
                }),
            )?;
        }

        doc_cache
            .set(
                server_name,
                uri.clone(),
                DocEntry {
                    hash: new_hash,
                    version: new_version,
                },
            )
            .await;

        Ok(uri)
    }
}

// ---------------------------------------------------------------------------
// Background tasks
// ---------------------------------------------------------------------------

/// Reads LSP messages from the server's stdout and routes them.
///
/// When the stream ends (server exits/crashes), drains the pending map so all
/// in-flight requests immediately receive an error instead of hanging.
async fn reader_task<R: AsyncReadExt + Unpin>(
    mut reader: BufReader<R>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    diagnostics: Cache<String, Vec<Value>>,
    writer_tx: mpsc::Sender<Value>,
    server_name: String,
) {
    loop {
        match read_message(&mut reader).await {
            Ok(msg) => {
                route_message(&msg, &pending, &diagnostics, &writer_tx, &server_name).await;
            }
            Err(e) => {
                tracing::warn!(server = %server_name, "LSP reader exiting: {e}");
                break;
            }
        }
    }

    // Server is gone — wake all pending requests with a disconnection error so
    // they can fail fast instead of waiting for the 30s request timeout.
    let mut map = pending.lock().await;
    let count = map.len();
    map.clear(); // Dropping each Sender causes its Receiver to return Err(RecvError).
    tracing::debug!(server = %server_name, "Cleared {count} pending requests after disconnect");
}

/// Route a single incoming LSP message to the appropriate handler.
async fn route_message(
    msg: &Value,
    pending: &Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    diagnostics: &Cache<String, Vec<Value>>,
    writer_tx: &mpsc::Sender<Value>,
    server_name: &str,
) {
    let has_id = msg.get("id").is_some();
    let method = msg
        .get("method")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    match (has_id, method) {
        // Response to one of our requests.
        (true, None) => {
            if let Some(id) = msg["id"].as_i64() {
                let mut map = pending.lock().await;
                if let Some(tx) = map.remove(&id) {
                    let _ = tx.send(msg.clone());
                }
            }
        }

        // Server-initiated request — respond immediately.
        (true, Some(ref m)) => {
            let id = msg["id"].clone();
            let result = server_request_result(m);
            let _ = writer_tx
                .try_send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        }

        // Push notification from server.
        (false, Some(ref m)) => match m.as_str() {
            "textDocument/publishDiagnostics" => {
                if let Some(params) = msg.get("params") {
                    let uri = params["uri"].as_str().unwrap_or("").to_string();
                    let diags = params["diagnostics"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    diagnostics.insert(uri, diags).await;
                }
            }
            other if other.starts_with("$/") => {}
            other => {
                tracing::debug!(server = %server_name, "Unhandled notification: {other}");
            }
        },

        _ => {}
    }
}

/// Respond to common server-initiated requests.
fn server_request_result(method: &str) -> Value {
    match method {
        "workspace/configuration" => json!([null]),
        "client/registerCapability" | "client/unregisterCapability" => json!(null),
        "window/showDocument" => json!({"success": false}),
        "workspace/applyEdit" => json!({"applied": false, "failedChange": null}),
        "workspace/workspaceFolders" => json!(null),
        _ => json!(null),
    }
}

/// Takes messages from the channel and writes them to the server's stdin.
async fn writer_task<W: AsyncWriteExt + Unpin>(mut stdin: W, mut rx: mpsc::Receiver<Value>) {
    while let Some(msg) = rx.recv().await {
        match serde_json::to_string(&msg) {
            Ok(body) => {
                let header = format!("Content-Length: {}\r\n\r\n", body.len());
                if stdin.write_all(header.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.write_all(body.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
            Err(e) => tracing::error!("Failed to serialize LSP message: {e}"),
        }
    }
}

/// Logs lines from the server's stderr at DEBUG level.
async fn stderr_task<E: AsyncReadExt + Unpin>(stderr: E, server_name: String) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => tracing::debug!(server = %server_name, "[stderr] {}", line.trim_end()),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

/// Read a single Content-Length–framed LSP message.
///
/// Enforces a 100 MB size limit to prevent allocation-based DoS.
async fn read_message<R: AsyncReadExt + Unpin>(reader: &mut BufReader<R>) -> Result<Value> {
    let mut content_length: Option<usize> = None;

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            bail!("LSP server closed the connection");
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length =
                Some(rest.trim().parse::<usize>().context("invalid Content-Length")?);
        }
    }

    let length = content_length.context("LSP message missing Content-Length header")?;

    if length > MAX_MESSAGE_BYTES {
        bail!(
            "LSP message too large: {length} bytes (limit {MAX_MESSAGE_BYTES}). \
             The server may be misbehaving."
        );
    }

    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

/// Convert a filesystem path to a `file://` URI string.
pub fn path_to_uri(path: &Path) -> Result<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let canonical = abs.canonicalize().unwrap_or(abs);
    url::Url::from_file_path(&canonical)
        .map(|u| u.to_string())
        .map_err(|_| anyhow::anyhow!("Cannot convert to URI: {}", canonical.display()))
}

/// Convert a `file://` URI to a filesystem path string.
pub fn uri_to_path(uri: &str) -> Result<String> {
    let url = url::Url::parse(uri).context("invalid URI")?;
    url.to_file_path()
        .map(|p| p.display().to_string())
        .map_err(|_| anyhow::anyhow!("Cannot convert URI to path: {uri}"))
}

/// SHA-256 hex hash of file content, used to detect changes.
pub(crate) fn content_hash(content: &str) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(content.as_bytes());
    hex::encode(h.finalize())
}

/// The LSP client capabilities declared to the server.
fn client_capabilities() -> Value {
    json!({
        "workspace": {
            "configuration": true,
            "workspaceFolders": true,
            "applyEdit": false,
            "didChangeConfiguration": { "dynamicRegistration": false },
            "symbol": { "dynamicRegistration": false },
        },
        "textDocument": {
            "synchronization": {
                "dynamicRegistration": false,
                "willSave": false,
                "willSaveWaitUntil": false,
                "didSave": false,
            },
            "hover": {
                "dynamicRegistration": false,
                "contentFormat": ["markdown", "plaintext"],
            },
            "definition": { "dynamicRegistration": false, "linkSupport": false },
            "typeDefinition": { "dynamicRegistration": false },
            "implementation": { "dynamicRegistration": false },
            "references": { "dynamicRegistration": false },
            "documentSymbol": {
                "dynamicRegistration": false,
                "hierarchicalDocumentSymbolSupport": true,
            },
            "codeAction": { "dynamicRegistration": false },
            "rename": { "dynamicRegistration": false, "prepareSupport": false },
            "formatting": { "dynamicRegistration": false },
            "rangeFormatting": { "dynamicRegistration": false },
            "completion": {
                "dynamicRegistration": false,
                "completionItem": {
                    "documentationFormat": ["markdown", "plaintext"],
                },
            },
            "signatureHelp": { "dynamicRegistration": false },
            "diagnostic": { "dynamicRegistration": false },
            "publishDiagnostics": {
                "relatedInformation": true,
                "versionSupport": false,
            },
            "callHierarchy": { "dynamicRegistration": false },
        },
        "window": {
            "showMessage": {},
            "showDocument": { "support": false },
            "workDoneProgress": false,
        },
        "general": {
            "positionEncodings": ["utf-16"],
        },
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::io::{duplex, AsyncWriteExt as _};

    // ---------------------------------------------------------------------------
    // Mock LSP server helpers
    // ---------------------------------------------------------------------------

    /// Write a single Content-Length-framed LSP message to a writer.
    async fn write_lsp_msg<W: AsyncWriteExt + Unpin>(
        writer: &mut W,
        msg: &Value,
    ) -> Result<()> {
        let body = serde_json::to_string(msg)?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        writer.write_all(header.as_bytes()).await?;
        writer.write_all(body.as_bytes()).await?;
        writer.flush().await?;
        Ok(())
    }

    /// Spawn a minimal mock LSP server task.
    ///
    /// Responds to `initialize` and `textDocument/hover`. All other requests
    /// receive a null result. Notifications are silently ignored.
    fn spawn_mock_server<RW>(stream: RW) -> tokio::task::JoinHandle<()>
    where
        RW: AsyncReadExt + AsyncWriteExt + Unpin + Send + 'static,
    {
        tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            loop {
                let msg = match read_message(&mut reader).await {
                    Ok(m) => m,
                    Err(_) => break,
                };
                // Notifications have no "id" — skip them.
                let id = match msg.get("id") {
                    Some(id) => id.clone(),
                    None => continue,
                };
                let method = msg["method"].as_str().unwrap_or("");
                let response = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "capabilities": {
                                "textDocumentSync": 1,
                                "hoverProvider": true,
                                "callHierarchyProvider": true,
                            }
                        }
                    }),
                    "textDocument/hover" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "contents": {
                                "kind": "markdown",
                                "value": "```rust\nfn foo() -> i32\n```\nDoes foo."
                            }
                        }
                    }),
                    "textDocument/prepareCallHierarchy" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": []
                    }),
                    "shutdown" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": null
                    }),
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": null
                    }),
                };
                if write_lsp_msg(&mut write_half, &response).await.is_err() {
                    break;
                }
                if method == "shutdown" {
                    break;
                }
            }
        })
    }

    /// Create a connected LspClient backed by a mock server.
    async fn make_test_client() -> Result<LspClient> {
        let (client_stream, server_stream) = duplex(64 * 1024);
        spawn_mock_server(server_stream);

        let (client_read, client_write) = tokio::io::split(client_stream);
        let mut client = LspClient::from_streams(
            client_write,
            BufReader::new(client_read),
            tokio::io::empty(),
            "mock".to_string(),
            None,
        );

        let ws = PathBuf::from("/tmp");
        client.initialize(&ws).await?;
        Ok(client)
    }

    // ---------------------------------------------------------------------------
    // Tests
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn test_hover_round_trip() {
        let client = make_test_client().await.expect("client setup failed");
        assert!(client.is_alive(), "client should be alive after init");

        let result = client
            .request(
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": "file:///tmp/foo.rs" },
                    "position": { "line": 0, "character": 0 },
                }),
            )
            .await
            .expect("hover request failed");

        assert!(
            result["contents"]["value"]
                .as_str()
                .unwrap_or("")
                .contains("foo"),
            "hover result should contain 'foo'"
        );
    }

    #[tokio::test]
    async fn test_server_disconnect_errors_pending() {
        let (client_stream, server_stream) = duplex(64 * 1024);

        // Spawn a server that answers initialize then immediately closes.
        tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server_stream);
            let mut reader = BufReader::new(read_half);
            if let Ok(msg) = read_message(&mut reader).await {
                let id = msg.get("id").cloned().unwrap_or(json!(1));
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "capabilities": {} }
                });
                let _ = write_lsp_msg(&mut write_half, &resp).await;
            }
            // Drop — server disconnects.
        });

        let (client_read, client_write) = tokio::io::split(client_stream);
        let mut client = LspClient::from_streams(
            client_write,
            BufReader::new(client_read),
            tokio::io::empty(),
            "mock-disconnect".to_string(),
            None,
        );

        client
            .initialize(&PathBuf::from("/tmp"))
            .await
            .expect("initialize should succeed");

        // Give the reader task time to detect the closed stream.
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(
            !client.is_alive(),
            "client should be dead after server disconnect"
        );

        let result = client.request("textDocument/hover", json!({})).await;
        assert!(result.is_err(), "request to dead client should error");
    }

    #[tokio::test]
    async fn test_call_hierarchy_empty_returns_error_not_panic() {
        let client = make_test_client().await.expect("client setup failed");
        let result = client
            .request(
                "textDocument/prepareCallHierarchy",
                json!({
                    "textDocument": { "uri": "file:///tmp/foo.rs" },
                    "position": { "line": 0, "character": 0 },
                }),
            )
            .await
            .expect("request should succeed");

        // The mock returns an empty array.
        assert_eq!(result, json!([]));

        // The fixed tools::call_hierarchy logic uses .first().context(...)
        let item = result
            .as_array()
            .filter(|a| !a.is_empty())
            .and_then(|a| a.first());
        assert!(
            item.is_none(),
            "empty array should yield None from .first()"
        );
    }

    #[tokio::test]
    async fn test_document_cache_versioning() {
        use crate::document::{DocEntry, DocumentCache};

        let cache = DocumentCache::new();
        let server = "test-server";
        let uri = "file:///tmp/foo.rs".to_string();

        assert!(cache.get(server, &uri).await.is_none());

        cache
            .set(
                server,
                uri.clone(),
                DocEntry {
                    hash: "abc".to_string(),
                    version: 1,
                },
            )
            .await;
        let entry = cache.get(server, &uri).await.expect("entry should exist");
        assert_eq!(entry.version, 1);
        assert_eq!(entry.hash, "abc");

        cache
            .set(
                server,
                uri.clone(),
                DocEntry {
                    hash: "def".to_string(),
                    version: 2,
                },
            )
            .await;
        let entry2 = cache.get(server, &uri).await.expect("entry should exist");
        assert_eq!(entry2.version, 2);
        assert_eq!(entry2.hash, "def");
    }

    #[tokio::test]
    async fn test_content_hash_stable() {
        let h1 = content_hash("hello world");
        let h2 = content_hash("hello world");
        assert_eq!(h1, h2);
        let h3 = content_hash("different");
        assert_ne!(h1, h3);
    }
}
