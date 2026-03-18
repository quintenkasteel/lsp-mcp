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

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::config::ServerConfig;
use crate::document::DocumentCache;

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
    pub diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    /// Keep the child alive for our lifetime.
    _child: Child,
}

// Needed because Child contains raw pointers.
// SAFETY: we never share `_child` across threads; it is only dropped on the
// owning thread when the `LspClient` is dropped.
unsafe impl Send for LspClient {}
unsafe impl Sync for LspClient {}

use std::collections::HashMap;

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

        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let (writer_tx, writer_rx) = mpsc::channel::<Value>(WRITE_CHANNEL_CAPACITY);

        tokio::spawn(writer_task(stdin, writer_rx));
        tokio::spawn(stderr_task(stderr));

        // Reader task: routes server messages. When it exits (server died),
        // it drains the pending map so all waiters get an error immediately.
        let pending_clone = Arc::clone(&pending);
        let diag_clone = Arc::clone(&diagnostics);
        let tx_clone = writer_tx.clone();
        let server_name = cfg.name.clone();
        tokio::spawn(async move {
            reader_task(
                BufReader::new(stdout),
                pending_clone,
                diag_clone,
                tx_clone,
                server_name,
            )
            .await;
        });

        let client = LspClient {
            writer_tx,
            pending,
            next_id: Arc::new(AtomicI64::new(1)),
            diagnostics,
            _child: child,
        };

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
    /// Reads the file from disk. If the server has not seen this file yet,
    /// sends `textDocument/didOpen`. If the content changed since last sync,
    /// sends `textDocument/didChange` (full text, no incremental sync).
    ///
    /// The `DocumentCache` lock is held only for brief hash get/set operations,
    /// never across I/O or channel sends.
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
        let old_hash = doc_cache.get(server_name, &uri).await;

        if old_hash.as_deref() == Some(&new_hash) {
            // Already synced and unchanged.
            return Ok(uri);
        }

        if old_hash.is_none() {
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": content,
                    }
                }),
            )?;
        } else {
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": 2 },
                    "contentChanges": [{ "text": content }],
                }),
            )?;
        }

        doc_cache.set(server_name, uri.clone(), new_hash).await;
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
async fn reader_task(
    mut reader: BufReader<ChildStdout>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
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
    map.clear(); // Dropping each Sender causes its Receiver to return Err(RecvError).
    tracing::debug!(server = %server_name, "Cleared {} pending requests after disconnect", map.len());
}

/// Route a single incoming LSP message to the appropriate handler.
async fn route_message(
    msg: &Value,
    pending: &Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    diagnostics: &Arc<Mutex<HashMap<String, Vec<Value>>>>,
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
                    diagnostics.lock().await.insert(uri, diags);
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
async fn writer_task(mut stdin: ChildStdin, mut rx: mpsc::Receiver<Value>) {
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
async fn stderr_task(stderr: tokio::process::ChildStderr) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => tracing::debug!("[lsp stderr] {}", line.trim_end()),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

/// Read a single Content-Length–framed LSP message.
///
/// Enforces a 100 MB size limit to prevent allocation-based DoS.
async fn read_message(reader: &mut BufReader<ChildStdout>) -> Result<Value> {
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
fn content_hash(content: &str) -> String {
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
