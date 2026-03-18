//! MCP server over stdio.
//!
//! Implements the Model Context Protocol (2025-03-26) transport layer over
//! stdio. Messages are newline-delimited JSON-RPC 2.0 objects.
//!
//! Protocol version 2025-03-26 features used:
//! - `outputSchema` in tool definitions (structured tool output)
//! - `structuredContent` in tool results
//! - `title` field on tools (human-friendly display name)

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::config::Config;
use crate::document::DocumentCache;
use crate::pool::LspPool;
use crate::tools;

const PROTOCOL_VERSION: &str = "2025-03-26";

/// Start the MCP server loop, reading from stdin and writing to stdout.
pub async fn serve(config: Config, workspace: PathBuf) -> Result<()> {
    let pool = LspPool::new(config, workspace);
    let doc_cache = DocumentCache::new();

    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    tracing::info!("lsp-mcp MCP server ready (protocol {})", PROTOCOL_VERSION);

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
                let err = error_response(Value::Null, -32700, "Parse error");
                write_line(&mut stdout, &err).await?;
                continue;
            }
        };

        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let is_notification = msg.get("id").is_none();

        let response: Option<Value> = match method {
            // Lifecycle notifications — no response.
            "notifications/initialized" | "initialized" | "notifications/cancelled" => None,

            "initialize" => {
                let params = msg.get("params").cloned().unwrap_or(json!({}));
                Some(handle_initialize(&id, &params))
            }

            "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),

            "tools/list" => Some(handle_tools_list(&id)),

            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(json!({}));
                Some(handle_tool_call(&id, &params, &pool, &doc_cache).await)
            }

            other if is_notification => {
                tracing::debug!("Ignoring unknown notification: {other}");
                None
            }

            other => Some(error_response(
                id,
                -32601,
                &format!("Method not found: {other}"),
            )),
        };

        if let Some(resp) = response {
            write_line(&mut stdout, &resp).await?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

fn handle_initialize(id: &Value, params: &Value) -> Value {
    // Echo back the client's requested protocol version if it's compatible,
    // otherwise use our supported version.
    let client_version = params
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or(PROTOCOL_VERSION);

    let negotiated = if client_version >= "2024-11-05" {
        PROTOCOL_VERSION
    } else {
        client_version
    };

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": { "listChanged": false },
            },
            "serverInfo": {
                "name": "lsp-mcp",
                "title": "LSP to MCP Bridge",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": "lsp-mcp connects language servers to MCP. \
                All tools require a 'file' argument (path to a source file). \
                Line and column numbers are 1-indexed. \
                Run `lsp-mcp check` to verify your configuration.",
        },
    })
}

fn handle_tools_list(id: &Value) -> Value {
    let tool_list: Vec<Value> = tools::all_tools()
        .into_iter()
        .map(|t| {
            json!({
                "name": t.name,
                "title": tool_title(t.name),
                "description": t.description,
                "inputSchema": t.input_schema,
                "outputSchema": t.output_schema,
            })
        })
        .collect();

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "tools": tool_list },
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
        None => return error_response(id.clone(), -32602, "Missing tool name"),
    };

    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    match tools::call(name, &args, pool, doc_cache).await {
        Ok(text) => {
            // Return both text content and structured content.
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": { "text": text },
                    "isError": false,
                },
            })
        }
        Err(e) => {
            let msg = format!("{e:#}");
            tracing::warn!("Tool '{name}' error: {msg}");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": format!("Error: {msg}") }],
                    "structuredContent": { "text": format!("Error: {msg}") },
                    "isError": true,
                },
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Human-friendly display name for each tool (used by MCP clients in their UI).
fn tool_title(name: &str) -> &'static str {
    match name {
        "hover" => "Get Type Info",
        "definition" => "Go to Definition",
        "references" => "Find All References",
        "type_definition" => "Go to Type Definition",
        "implementation" => "Find Implementations",
        "diagnostics" => "Get Diagnostics",
        "document_symbols" => "File Outline",
        "workspace_symbols" => "Search Symbols",
        "signature_help" => "Function Signature",
        "rename" => "Preview Rename",
        "format_document" => "Format File",
        "code_actions" => "List Code Actions",
        "call_hierarchy" => "Call Hierarchy",
        _ => "LSP Tool",
    }
}

/// Write a JSON value as a newline-terminated line to stdout.
async fn write_line(stdout: &mut tokio::io::Stdout, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    stdout.write_all(&bytes).await?;
    stdout.flush().await?;
    Ok(())
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}
