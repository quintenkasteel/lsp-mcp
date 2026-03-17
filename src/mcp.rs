//! MCP server over stdio.
//!
//! Implements the Model Context Protocol (2024-11-05) transport layer over
//! stdio. Messages are newline-delimited JSON-RPC 2.0 objects — one per line.
//!
//! Handles:
//! - `initialize` / `initialized` — capability negotiation
//! - `ping` — keepalive
//! - `tools/list` — return the tool registry
//! - `tools/call` — dispatch to a tool handler

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::config::Config;
use crate::document::DocumentCache;
use crate::pool::LspPool;
use crate::tools;

/// Start the MCP server loop, reading from stdin and writing to stdout.
pub async fn serve(config: Config, workspace: PathBuf) -> Result<()> {
    let pool = LspPool::new(config, workspace);
    let doc_cache = DocumentCache::new();

    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    tracing::info!("lsp-mcp ready — reading MCP messages from stdin");

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            // EOF — host closed the connection.
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("Failed to parse MCP message: {e}");
                let err = error_response(Value::Null, -32700, "Parse error", None);
                write_response(&mut stdout, &err).await?;
                continue;
            }
        };

        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("");

        // Notifications have no id — no response needed.
        let is_notification = msg.get("id").is_none();

        let response: Option<Value> = match method {
            "notifications/initialized" | "initialized" => {
                // Client notification — no response.
                None
            }

            "initialize" => Some(handle_initialize(&id)),

            "ping" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {},
            })),

            "tools/list" => Some(handle_tools_list(&id)),

            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(json!({}));
                Some(
                    handle_tool_call(&id, &params, &pool, &doc_cache)
                        .await,
                )
            }

            other if is_notification => {
                // Unknown notifications are silently ignored per spec.
                tracing::debug!("Ignoring unknown notification: {other}");
                None
            }

            other => Some(error_response(
                id,
                -32601,
                &format!("Method not found: {other}"),
                None,
            )),
        };

        if let Some(resp) = response {
            write_response(&mut stdout, &resp).await?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

fn handle_initialize(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": { "listChanged": false },
            },
            "serverInfo": {
                "name": "lsp-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": "lsp-mcp bridges language servers to MCP. \
                Use 'tools/list' to see available tools. All tools require a 'file' \
                argument pointing to the source file. Lines and columns are 1-indexed.",
        },
    })
}

fn handle_tools_list(id: &Value) -> Value {
    let tool_list: Vec<Value> = tools::all_tools()
        .into_iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            })
        })
        .collect();

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "tools": tool_list,
        },
    })
}

async fn handle_tool_call(
    id: &Value,
    params: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Value {
    let name = match params.get("name").and_then(|n| n.as_str()) {
        Some(n) => n,
        None => {
            return error_response(id.clone(), -32602, "Missing tool name", None);
        }
    };

    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or(json!({}));

    match tools::call(name, &args, pool, doc_cache).await {
        Ok(text) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": text }],
                "isError": false,
            },
        }),
        Err(e) => {
            tracing::warn!("Tool '{name}' failed: {e:#}");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{
                        "type": "text",
                        "text": format!("Error: {e:#}"),
                    }],
                    "isError": true,
                },
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Transport helpers
// ---------------------------------------------------------------------------

/// Write a JSON-RPC response as a single newline-terminated line.
async fn write_response(
    stdout: &mut tokio::io::Stdout,
    response: &Value,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(response)?;
    bytes.push(b'\n');
    stdout.write_all(&bytes).await?;
    stdout.flush().await?;
    Ok(())
}

fn error_response(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(d) = data {
        error["data"] = d;
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error,
    })
}
