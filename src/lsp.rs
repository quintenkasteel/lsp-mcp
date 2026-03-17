//! LSP client implementation.
//!
//! Spawns a language server process and communicates with it over stdio using
//! the LSP wire format (Content-Length framed JSON-RPC 2.0).
//!
//! Handles:
//! - Initialization handshake (initialize / initialized)
//! - Routing server responses to the correct pending request channel
//! - Storing push diagnostics (textDocument/publishDiagnostics)
//! - Replying to server-initiated requests (workspace/configuration, etc.)
//! - Document open/sync lifecycle

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::config::ServerConfig;

/// A connected LSP client for a single language server.
pub struct LspClient {
    /// Channel to send outgoing JSON-RPC messages to the writer task.
    writer_tx: mpsc::UnboundedSender<Value>,
    /// Map from request id to response oneshot channel.
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    /// Auto-incrementing request id.
    next_id: Arc<AtomicI64>,
    /// Push diagnostics from the server, keyed by file URI.
    pub diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    /// Keep the child alive for the duration of the client.
    _child: Child,
}

impl LspClient {
    /// Spawn and initialize an LSP server, returning a ready-to-use client.
    pub async fn start(cfg: &ServerConfig, workspace_root: &Path) -> Result<Self> {
        let mut cmd = Command::new(&cfg.command[0]);
        cmd.args(&cfg.command[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn LSP server: {}", cfg.command.join(" ")))?;

        let stdin: ChildStdin = child.stdin.take().context("no stdin")?;
        let stdout: ChildStdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;

        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let (writer_tx, writer_rx) = mpsc::unbounded_channel::<Value>();

        // Spawn writer task: takes messages from the channel and writes them to stdin.
        tokio::spawn(writer_task(stdin, writer_rx));

        // Spawn stderr logger task.
        tokio::spawn(stderr_task(stderr));

        // Spawn reader task: reads LSP messages and routes them.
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

        // LSP handshake.
        client.initialize(workspace_root).await?;

        Ok(client)
    }

    /// Send the LSP initialize/initialized handshake.
    async fn initialize(&self, workspace_root: &Path) -> Result<()> {
        let root_uri = path_to_uri(workspace_root)?;

        let _result = self
            .request(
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

        // After receiving the initialize response, send initialized.
        self.notify(
            "initialized",
            json!({}),
        )?;

        Ok(())
    }

    /// Send a JSON-RPC request and await its response.
    ///
    /// Times out after 30 seconds. Returns the `result` field of the response,
    /// or an error if the server returned an error or the request timed out.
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
            .map_err(|_| anyhow::anyhow!("LSP writer channel closed"))?;

        let response = tokio::time::timeout(Duration::from_secs(30), rx)
            .await
            .with_context(|| format!("LSP request timed out: {method}"))?
            .map_err(|_| anyhow::anyhow!("LSP response channel dropped"))?;

        if let Some(error) = response.get("error") {
            bail!("LSP error for {method}: {error}");
        }

        Ok(response["result"].clone())
    }

    /// Send a JSON-RPC notification (no response expected).
    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.writer_tx
            .send(msg)
            .map_err(|_| anyhow::anyhow!("LSP writer channel closed"))
    }

    /// Ensure a document is open and synced with the LSP server.
    ///
    /// Reads the file from disk. If the server hasn't seen it yet, sends
    /// `textDocument/didOpen`. If the content has changed since last sync,
    /// sends `textDocument/didChange` with the full new content.
    ///
    /// Returns the file URI and the content that was sent.
    pub async fn ensure_open(
        &self,
        path: &Path,
        language_id: &str,
        doc_state: &mut HashMap<String, String>,
    ) -> Result<(String, String)> {
        let uri = path_to_uri(path)?;
        let content = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Cannot read file: {}", path.display()))?;

        match doc_state.get(&uri) {
            None => {
                // First time: didOpen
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
                doc_state.insert(uri.clone(), content_hash(&content));
            }
            Some(last_hash) if *last_hash != content_hash(&content) => {
                // Content changed: didChange with full text
                self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "version": 2,
                        },
                        "contentChanges": [{ "text": content }],
                    }),
                )?;
                doc_state.insert(uri.clone(), content_hash(&content));
            }
            Some(_) => {
                // Already synced, nothing to do.
            }
        }

        Ok((uri, content))
    }
}

// ---------------------------------------------------------------------------
// Background tasks
// ---------------------------------------------------------------------------

/// Reads raw LSP messages from the server's stdout and routes them.
async fn reader_task(
    mut reader: BufReader<ChildStdout>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    writer_tx: mpsc::UnboundedSender<Value>,
    server_name: String,
) {
    loop {
        match read_message(&mut reader).await {
            Ok(msg) => {
                route_message(msg, &pending, &diagnostics, &writer_tx, &server_name).await;
            }
            Err(e) => {
                tracing::warn!(server = %server_name, "LSP reader error: {e}");
                break;
            }
        }
    }
}

/// Route a single incoming LSP message.
async fn route_message(
    msg: Value,
    pending: &Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    diagnostics: &Arc<Mutex<HashMap<String, Vec<Value>>>>,
    writer_tx: &mpsc::UnboundedSender<Value>,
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
                    let _ = tx.send(msg);
                }
            }
        }

        // Server-initiated request (needs a response from us).
        (true, Some(ref method)) => {
            let id = msg["id"].clone();
            let result = server_request_result(method);
            let _ = writer_tx.send(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }));
        }

        // Push notification from the server.
        (false, Some(ref method)) => match method.as_str() {
            "textDocument/publishDiagnostics" => {
                if let Some(params) = msg.get("params") {
                    let uri = params["uri"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let diags = params["diagnostics"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let mut map = diagnostics.lock().await;
                    map.insert(uri, diags);
                }
            }
            m if m.starts_with("$/") => {
                // Protocol-optional notifications, safe to ignore.
            }
            other => {
                tracing::debug!(server = %server_name, "Unhandled notification: {other}");
            }
        },

        _ => {}
    }
}

/// Return an appropriate result for common server-initiated requests.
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
async fn writer_task(
    mut stdin: ChildStdin,
    mut rx: mpsc::UnboundedReceiver<Value>,
) {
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
            Err(e) => {
                tracing::error!("Failed to serialize LSP message: {e}");
            }
        }
    }
}

/// Logs lines from the server's stderr.
async fn stderr_task(
    stderr: tokio::process::ChildStderr,
) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                tracing::debug!("[lsp stderr] {}", line.trim_end());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wire format helpers
// ---------------------------------------------------------------------------

/// Read a single Content-Length–framed LSP message from the reader.
async fn read_message(reader: &mut BufReader<ChildStdout>) -> Result<Value> {
    let mut content_length: Option<usize> = None;

    // Read headers until we hit a blank line.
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
            content_length = Some(rest.trim().parse::<usize>().context("invalid Content-Length")?);
        }
    }

    let length = content_length.context("LSP message missing Content-Length header")?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;

    Ok(serde_json::from_slice(&body)?)
}

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

/// Convert a filesystem path to an LSP `file://` URI string.
pub fn path_to_uri(path: &Path) -> Result<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    // Canonicalize resolves symlinks, but the path must exist.
    let canonical = abs.canonicalize().unwrap_or(abs);
    url::Url::from_file_path(&canonical)
        .map(|u| u.to_string())
        .map_err(|_| anyhow::anyhow!("Cannot convert path to URI: {}", canonical.display()))
}

/// Convert an LSP `file://` URI to a filesystem path string.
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

/// The subset of LSP client capabilities that lsp-mcp supports.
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
