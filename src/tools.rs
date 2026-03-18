//! MCP tool definitions and dispatch.
//!
//! Provides 13 tools covering the most-used LSP capabilities:
//! hover, definition, references, type_definition, implementation,
//! diagnostics, document_symbols, workspace_symbols, signature_help,
//! rename, format_document, code_actions, call_hierarchy.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::document::DocumentCache;
use crate::format;
use crate::lsp::LspClient;
use crate::pool::LspPool;

// ---------------------------------------------------------------------------
// Tool registry
// ---------------------------------------------------------------------------

/// A single MCP tool definition (name, description, input schema, output schema).
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema for the `arguments` object.
    pub input_schema: Value,
    /// JSON Schema for the structured output (MCP 2025-03-26+).
    pub output_schema: Value,
}

/// All tools exposed by lsp-mcp.
pub fn all_tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "hover",
            description: "Get type information and documentation for the symbol at a position. \
                          Returns the type signature and docstring as understood by the language server.",
            input_schema: pos_schema(),
            output_schema: text_output_schema(),
        },
        Tool {
            name: "definition",
            description: "Find where a symbol is defined. Returns the file path and line number \
                          of the definition.",
            input_schema: pos_schema(),
            output_schema: locations_output_schema(),
        },
        Tool {
            name: "references",
            description: "Find all usages of the symbol at the given position across the workspace.",
            input_schema: pos_schema(),
            output_schema: locations_output_schema(),
        },
        Tool {
            name: "type_definition",
            description: "Jump to the type definition of the symbol at the given position.",
            input_schema: pos_schema(),
            output_schema: locations_output_schema(),
        },
        Tool {
            name: "implementation",
            description: "Find implementations of an interface, trait, or abstract method.",
            input_schema: pos_schema(),
            output_schema: locations_output_schema(),
        },
        Tool {
            name: "diagnostics",
            description: "Get compiler errors and warnings for a file. \
                          Call this after editing a file to check for issues.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "Path to the source file" },
                },
                "required": ["file"],
            }),
            output_schema: json!({
                "type": "object",
                "properties": {
                    "text":    { "type": "string" },
                    "errors":  { "type": "integer" },
                    "warnings":{ "type": "integer" },
                },
            }),
        },
        Tool {
            name: "document_symbols",
            description: "List all symbols (functions, types, constants, etc.) defined in a file. \
                          Returns a hierarchical outline of the file's structure.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "Path to the source file" },
                },
                "required": ["file"],
            }),
            output_schema: text_output_schema(),
        },
        Tool {
            name: "workspace_symbols",
            description: "Search for symbols by name across the entire workspace. \
                          Returns matching functions, types, and constants from all files. \
                          Requires a 'file' hint to identify which language server to query.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Symbol name or partial name" },
                    "file":  { "type": "string", "description": "Any file in the project (identifies the language server)" },
                },
                "required": ["query", "file"],
            }),
            output_schema: text_output_schema(),
        },
        Tool {
            name: "signature_help",
            description: "Get the signature of the function being called at the given position, \
                          including parameter names and docs. Most useful inside a function call's \
                          argument list.",
            input_schema: pos_schema(),
            output_schema: text_output_schema(),
        },
        Tool {
            name: "rename",
            description: "Preview the changes that would result from renaming the symbol at the \
                          given position to a new name. Returns a diff-style summary of all edits \
                          across all affected files.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file":     { "type": "string", "description": "Path to the source file" },
                    "line":     { "type": "integer", "description": "1-indexed line number" },
                    "col":      { "type": "integer", "description": "1-indexed column number" },
                    "new_name": { "type": "string",  "description": "The new name for the symbol" },
                },
                "required": ["file", "line", "col", "new_name"],
            }),
            output_schema: text_output_schema(),
        },
        Tool {
            name: "format_document",
            description: "Format a source file using the language server's formatter. \
                          Returns the formatted content (or a confirmation if no changes are needed).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file":        { "type": "string",  "description": "Path to the source file" },
                    "tab_size":    { "type": "integer", "description": "Tab size (default 4)" },
                    "insert_spaces":{ "type": "boolean", "description": "Use spaces instead of tabs (default true)" },
                },
                "required": ["file"],
            }),
            output_schema: text_output_schema(),
        },
        Tool {
            name: "code_actions",
            description: "List available code actions at the given position: quick fixes, \
                          refactorings, source actions. Useful for discovering automated fixes \
                          for diagnostics.",
            input_schema: pos_schema(),
            output_schema: text_output_schema(),
        },
        Tool {
            name: "call_hierarchy",
            description: "Show which functions call (or are called by) the function at the given \
                          position. Use direction='incoming' to see callers, 'outgoing' to see callees.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file":      { "type": "string", "description": "Path to the source file" },
                    "line":      { "type": "integer", "description": "1-indexed line number" },
                    "col":       { "type": "integer", "description": "1-indexed column number" },
                    "direction": {
                        "type": "string",
                        "enum": ["incoming", "outgoing"],
                        "description": "incoming = who calls this; outgoing = what this calls (default: incoming)",
                    },
                },
                "required": ["file", "line", "col"],
            }),
            output_schema: text_output_schema(),
        },
    ]
}

fn pos_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "file": { "type": "string",  "description": "Path to the source file" },
            "line": { "type": "integer", "description": "1-indexed line number" },
            "col":  { "type": "integer", "description": "1-indexed column number" },
        },
        "required": ["file", "line", "col"],
    })
}

fn text_output_schema() -> Value {
    json!({ "type": "object", "properties": { "text": { "type": "string" } } })
}

fn locations_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "text":  { "type": "string" },
            "count": { "type": "integer" },
            "locations": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string" },
                        "line": { "type": "integer" },
                        "col":  { "type": "integer" },
                    },
                },
            },
        },
    })
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Call the named tool with the given arguments.
///
/// Returns the formatted text content and optional structured data.
pub async fn call(
    name: &str,
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    match name {
        "hover" => hover(args, pool, doc_cache).await,
        "definition" => navigate(args, pool, doc_cache, "textDocument/definition", "definition").await,
        "references" => references(args, pool, doc_cache).await,
        "type_definition" => navigate(args, pool, doc_cache, "textDocument/typeDefinition", "type definition").await,
        "implementation" => navigate(args, pool, doc_cache, "textDocument/implementation", "implementation").await,
        "diagnostics" => diagnostics(args, pool, doc_cache).await,
        "document_symbols" => document_symbols(args, pool, doc_cache).await,
        "workspace_symbols" => workspace_symbols(args, pool, doc_cache).await,
        "signature_help" => signature_help(args, pool, doc_cache).await,
        "rename" => rename(args, pool, doc_cache).await,
        "format_document" => format_document(args, pool, doc_cache).await,
        "code_actions" => code_actions(args, pool, doc_cache).await,
        "call_hierarchy" => call_hierarchy(args, pool, doc_cache).await,
        unknown => bail!("Unknown tool: {unknown}"),
    }
}

// ---------------------------------------------------------------------------
// Request context — avoids duplicating file-open logic across every handler
// ---------------------------------------------------------------------------

/// Everything needed to make an LSP request for a specific position.
struct PosCtx {
    client_arc: Arc<Mutex<LspClient>>,
    uri: String,
    path: PathBuf,
    /// 0-indexed LSP line.
    line: u32,
    /// 0-indexed LSP character offset.
    col: u32,
}

/// Everything needed to make an LSP request for a whole file (no position).
struct FileCtx {
    client_arc: Arc<Mutex<LspClient>>,
    uri: String,
    path: PathBuf,
    /// Content of the file at the time it was synced.
    content: String,
}

/// Open/sync the file with the right server and return a `PosCtx`.
async fn pos_ctx(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<PosCtx> {
    let path = req_path(args)?;
    let line = args["line"]
        .as_u64()
        .context("Missing required argument: line")?
        .saturating_sub(1) as u32;
    let col = args["col"]
        .as_u64()
        .context("Missing required argument: col")?
        .saturating_sub(1) as u32;

    let (client_arc, language_id, server_name) = client_for_path(&path, pool).await?;
    let uri = sync_file(&path, &language_id, &server_name, &client_arc, doc_cache).await?;

    Ok(PosCtx { client_arc, uri, path, line, col })
}

/// Open/sync the file with the right server and return a `FileCtx`.
async fn file_ctx(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<FileCtx> {
    let path = req_path(args)?;
    let (client_arc, language_id, server_name) = client_for_path(&path, pool).await?;

    let content = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("Cannot read {}", path.display()))?;

    let uri = sync_file(&path, &language_id, &server_name, &client_arc, doc_cache).await?;

    Ok(FileCtx { client_arc, uri, path, content })
}

/// Ensure `path` is open/synced with its LSP server. Returns the file URI.
async fn sync_file(
    path: &Path,
    language_id: &str,
    server_name: &str,
    client_arc: &Arc<Mutex<LspClient>>,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let mut state = doc_cache.server_state(server_name).await;
    let mut doc_map = state.get_doc_map();
    let (uri, _) = {
        let client = client_arc.lock().await;
        client.ensure_open(path, language_id, &mut doc_map).await?
    };
    state.put_doc_map(doc_map);
    Ok(uri)
}

/// Resolve the LSP client + language_id + server_name for a file path.
async fn client_for_path(
    path: &Path,
    pool: &LspPool,
) -> Result<(Arc<Mutex<LspClient>>, String, String)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();

    let server_cfg = pool
        .server_for_ext(&ext)
        .await
        .with_context(|| {
            format!(
                "No LSP server configured for extension '{ext}'. \
                 Add a [[servers]] entry to lsp-mcp.toml."
            )
        })?;

    let language_id = server_cfg.language_id_for_ext(&ext);
    let server_name = server_cfg.name.clone();
    let (client_arc, _) = pool.get_for_file(path).await?;

    Ok((client_arc, language_id, server_name))
}

fn req_path(args: &Value) -> Result<PathBuf> {
    Ok(PathBuf::from(
        args["file"]
            .as_str()
            .context("Missing required argument: file")?,
    ))
}

// ---------------------------------------------------------------------------
// Tool handlers
// ---------------------------------------------------------------------------

async fn hover(args: &Value, pool: &LspPool, doc_cache: &DocumentCache) -> Result<String> {
    let ctx = pos_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;
    let result = client
        .request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": ctx.uri },
                "position": { "line": ctx.line, "character": ctx.col },
            }),
        )
        .await
        .with_context(|| format!("hover failed for {}", ctx.path.display()))?;
    Ok(format::hover(&result))
}

async fn navigate(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
    method: &str,
    label: &str,
) -> Result<String> {
    let ctx = pos_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;
    let result = client
        .request(
            method,
            json!({
                "textDocument": { "uri": ctx.uri },
                "position": { "line": ctx.line, "character": ctx.col },
            }),
        )
        .await
        .with_context(|| format!("{method} failed for {}", ctx.path.display()))?;
    Ok(format::locations(&result, label))
}

async fn references(args: &Value, pool: &LspPool, doc_cache: &DocumentCache) -> Result<String> {
    let ctx = pos_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;
    let result = client
        .request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": ctx.uri },
                "position": { "line": ctx.line, "character": ctx.col },
                "context": { "includeDeclaration": true },
            }),
        )
        .await
        .with_context(|| format!("references failed for {}", ctx.path.display()))?;
    Ok(format::locations(&result, "reference"))
}

async fn diagnostics(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let ctx = file_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;

    // Try pull diagnostics (LSP 3.17+), fall back to cached push diagnostics.
    let diags: Vec<Value> =
        match client
            .request(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": ctx.uri } }),
            )
            .await
        {
            Ok(r) => r["items"].as_array().cloned().unwrap_or_default(),
            Err(_) => {
                let map = client.diagnostics.lock().await;
                map.get(&ctx.uri).cloned().unwrap_or_default()
            }
        };

    let file_name = ctx.path.file_name().and_then(|n| n.to_str());
    Ok(format::diagnostics(&diags, file_name))
}

async fn document_symbols(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let ctx = file_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;
    let result = client
        .request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": ctx.uri } }),
        )
        .await
        .with_context(|| format!("documentSymbol failed for {}", ctx.path.display()))?;
    let file_name = ctx.path.file_name().and_then(|n| n.to_str());
    Ok(format::document_symbols(&result, file_name))
}

async fn workspace_symbols(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let query = args["query"]
        .as_str()
        .context("Missing required argument: query")?;
    // Use the file hint to identify which language server to query.
    let ctx = file_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;
    let result = client
        .request("workspace/symbol", json!({ "query": query }))
        .await
        .context("workspace/symbol failed")?;
    Ok(format::workspace_symbols(&result))
}

async fn signature_help(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let ctx = pos_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;
    let result = client
        .request(
            "textDocument/signatureHelp",
            json!({
                "textDocument": { "uri": ctx.uri },
                "position": { "line": ctx.line, "character": ctx.col },
            }),
        )
        .await
        .with_context(|| format!("signatureHelp failed for {}", ctx.path.display()))?;
    Ok(format::signature_help(&result))
}

async fn rename(args: &Value, pool: &LspPool, doc_cache: &DocumentCache) -> Result<String> {
    let new_name = args["new_name"]
        .as_str()
        .context("Missing required argument: new_name")?
        .to_string();
    let ctx = pos_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;
    let result = client
        .request(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": ctx.uri },
                "position": { "line": ctx.line, "character": ctx.col },
                "newName": new_name,
            }),
        )
        .await
        .with_context(|| format!("rename failed for {}", ctx.path.display()))?;
    Ok(format::workspace_edit(&result, &new_name))
}

async fn format_document(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let tab_size = args["tab_size"].as_u64().unwrap_or(4);
    let insert_spaces = args["insert_spaces"].as_bool().unwrap_or(true);
    let ctx = file_ctx(args, pool, doc_cache).await?;
    let original_content = ctx.content.clone();
    let client = ctx.client_arc.lock().await;
    let result = client
        .request(
            "textDocument/formatting",
            json!({
                "textDocument": { "uri": ctx.uri },
                "options": {
                    "tabSize": tab_size,
                    "insertSpaces": insert_spaces,
                    "trimTrailingWhitespace": true,
                    "insertFinalNewline": true,
                    "trimFinalNewlines": true,
                },
            }),
        )
        .await
        .with_context(|| format!("formatting failed for {}", ctx.path.display()))?;
    Ok(format::format_document_edits(&result, &original_content))
}

async fn code_actions(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let ctx = pos_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;

    // Fetch current diagnostics to pass as context (improves action relevance).
    let diags = {
        let map = client.diagnostics.lock().await;
        map.get(&ctx.uri).cloned().unwrap_or_default()
    };

    // Filter diagnostics to those overlapping the requested position.
    let range_diags: Vec<&Value> = diags
        .iter()
        .filter(|d| {
            let start = d["range"]["start"]["line"].as_u64().unwrap_or(0);
            let end = d["range"]["end"]["line"].as_u64().unwrap_or(0);
            let req_line = ctx.line as u64;
            req_line >= start && req_line <= end
        })
        .collect();

    let result = client
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": ctx.uri },
                "range": {
                    "start": { "line": ctx.line, "character": ctx.col },
                    "end":   { "line": ctx.line, "character": ctx.col },
                },
                "context": {
                    "diagnostics": range_diags,
                    "triggerKind": 1,
                },
            }),
        )
        .await
        .with_context(|| format!("codeAction failed for {}", ctx.path.display()))?;
    Ok(format::code_actions(&result))
}

async fn call_hierarchy(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let direction = args["direction"].as_str().unwrap_or("incoming");
    let ctx = pos_ctx(args, pool, doc_cache).await?;
    let client = ctx.client_arc.lock().await;

    // Step 1: prepare — get the CallHierarchyItem for the symbol at this position.
    let items = client
        .request(
            "textDocument/prepareCallHierarchy",
            json!({
                "textDocument": { "uri": ctx.uri },
                "position": { "line": ctx.line, "character": ctx.col },
            }),
        )
        .await
        .with_context(|| format!("prepareCallHierarchy failed for {}", ctx.path.display()))?;

    let item_arr = items
        .as_array()
        .filter(|a| !a.is_empty())
        .with_context(|| "No callable symbol at this position.")?;

    let item = &item_arr[0];

    // Step 2: get callers or callees.
    let (method, label) = match direction {
        "outgoing" => ("callHierarchy/outgoingCalls", "outgoing"),
        _ => ("callHierarchy/incomingCalls", "incoming"),
    };

    let calls = client
        .request(method, json!({ "item": item }))
        .await
        .with_context(|| format!("{method} failed"))?;

    Ok(if label == "outgoing" {
        format::outgoing_calls(&calls)
    } else {
        format::incoming_calls(&calls)
    })
}
