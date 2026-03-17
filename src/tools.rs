//! MCP tool definitions and dispatch.
//!
//! Each tool has:
//! - A static definition (name, description, JSON Schema for inputs).
//! - A handler that calls the appropriate LSP methods and formats the result.
//!
//! Phase 1 tools: hover, definition, references, diagnostics, document_symbols,
//!               workspace_symbols, signature_help.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::document::DocumentCache;
use crate::format;
use crate::pool::LspPool;

// ---------------------------------------------------------------------------
// Tool registry
// ---------------------------------------------------------------------------

/// A single MCP tool definition.
pub struct Tool {
    /// Machine-readable name (snake_case).
    pub name: &'static str,
    /// Human-readable description shown to the LLM.
    pub description: &'static str,
    /// JSON Schema object for the `arguments` parameter.
    pub input_schema: Value,
}

/// All tools exposed by lsp-mcp.
pub fn all_tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "hover",
            description: "Get type information and documentation for the symbol at a position. \
                          Returns the type signature and docstring as understood by the language server.",
            input_schema: positional_schema("Get type info at file:line:col"),
        },
        Tool {
            name: "definition",
            description: "Find where a symbol is defined. Returns the file path and line number \
                          of the definition.",
            input_schema: positional_schema("Find the definition of the symbol at file:line:col"),
        },
        Tool {
            name: "references",
            description: "Find all usages of the symbol at the given position across the workspace. \
                          Returns a list of file:line:col locations.",
            input_schema: positional_schema("Find all references to the symbol at file:line:col"),
        },
        Tool {
            name: "type_definition",
            description: "Jump to the type definition of the symbol at the given position.",
            input_schema: positional_schema("Find the type definition of the symbol at file:line:col"),
        },
        Tool {
            name: "implementation",
            description: "Find implementations of an interface or abstract method.",
            input_schema: positional_schema("Find implementations of the symbol at file:line:col"),
        },
        Tool {
            name: "diagnostics",
            description: "Get compiler errors and warnings for a file. \
                          Returns all diagnostics (errors, warnings, hints) reported by the language server. \
                          Tip: call this after editing a file to check for issues.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "Absolute or relative path to the source file" },
                },
                "required": ["file"],
            }),
        },
        Tool {
            name: "document_symbols",
            description: "List all symbols (functions, types, constants, etc.) defined in a file. \
                          Returns a hierarchical outline of the file's structure.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "Absolute or relative path to the source file" },
                },
                "required": ["file"],
            }),
        },
        Tool {
            name: "workspace_symbols",
            description: "Search for symbols by name across the entire workspace. \
                          Returns matching functions, types, constants, etc. from all files.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query":  { "type": "string", "description": "Symbol name or partial name to search for" },
                    "file":   { "type": "string", "description": "Optional: restrict to the language server that handles this file extension" },
                },
                "required": ["query"],
            }),
        },
        Tool {
            name: "signature_help",
            description: "Get the signature of the function being called at the given position, \
                          including parameter names and documentation. Most useful when the cursor \
                          is inside a function call's argument list.",
            input_schema: positional_schema("Get function signature at file:line:col"),
        },
    ]
}

fn positional_schema(description: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "file": { "type": "string", "description": "Absolute or relative path to the source file" },
            "line": { "type": "integer", "description": "1-indexed line number" },
            "col":  { "type": "integer", "description": "1-indexed column number (character offset)" },
        },
        "required": ["file", "line", "col"],
        "description": description,
    })
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Call the named tool with the given arguments.
///
/// Returns the formatted text content to include in the MCP tool result.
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
        unknown => bail!("Unknown tool: {unknown}"),
    }
}

// ---------------------------------------------------------------------------
// Tool handlers
// ---------------------------------------------------------------------------

async fn hover(args: &Value, pool: &LspPool, doc_cache: &DocumentCache) -> Result<String> {
    let (file, uri, line, col) = positional_args(args, pool, doc_cache).await?;
    let (client_arc, _lang, _server_name) = get_client_info(args, pool).await?;
    let client = client_arc.lock().await;

    let result = client
        .request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": col },
            }),
        )
        .await
        .with_context(|| format!("hover failed for {}", file.display()))?;

    Ok(format::hover(&result))
}

async fn navigate(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
    method: &str,
    label: &str,
) -> Result<String> {
    let (file, uri, line, col) = positional_args(args, pool, doc_cache).await?;

    let (client_arc, _, _) = get_client_info(args, pool).await?;
    let client = client_arc.lock().await;

    let result = client
        .request(
            method,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": col },
            }),
        )
        .await
        .with_context(|| format!("{method} failed for {}", file.display()))?;

    Ok(format::locations(&result, label))
}

async fn references(args: &Value, pool: &LspPool, doc_cache: &DocumentCache) -> Result<String> {
    let (file, uri, line, col) = positional_args(args, pool, doc_cache).await?;
    let (client_arc, _, _) = get_client_info(args, pool).await?;
    let client = client_arc.lock().await;

    let result = client
        .request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": col },
                "context": { "includeDeclaration": true },
            }),
        )
        .await
        .with_context(|| format!("references failed for {}", file.display()))?;

    Ok(format::locations(&result, "reference"))
}

async fn diagnostics(args: &Value, pool: &LspPool, doc_cache: &DocumentCache) -> Result<String> {
    let path = file_path(args)?;
    let (client_arc, language_id, server_name) =
        get_client_info_for_path(&path, pool).await?;

    // Ensure the file is open so the server can analyze it.
    {
        let mut state = doc_cache.server_state(&server_name).await;
        let mut doc_map = state.get_doc_map();
        let client = client_arc.lock().await;
        client.ensure_open(&path, &language_id, &mut doc_map).await?;
        state.put_doc_map(doc_map);
    }

    let client = client_arc.lock().await;

    // Try the pull-diagnostics model first (LSP 3.17+).
    let diags: Vec<Value> =
        match client
            .request(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": crate::lsp::path_to_uri(&path)? } }),
            )
            .await
        {
            Ok(result) => result["items"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            Err(_) => {
                // Fall back to cached push diagnostics.
                let uri = crate::lsp::path_to_uri(&path)?;
                let map = client.diagnostics.lock().await;
                map.get(&uri).cloned().unwrap_or_default()
            }
        };

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");

    Ok(format::diagnostics(&diags, Some(file_name)))
}

async fn document_symbols(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<String> {
    let path = file_path(args)?;
    let (client_arc, language_id, server_name) =
        get_client_info_for_path(&path, pool).await?;

    let uri = {
        let mut state = doc_cache.server_state(&server_name).await;
        let mut doc_map = state.get_doc_map();
        let client = client_arc.lock().await;
        let (uri, _) = client.ensure_open(&path, &language_id, &mut doc_map).await?;
        state.put_doc_map(doc_map);
        uri
    };

    let client = client_arc.lock().await;
    let result = client
        .request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await
        .with_context(|| format!("documentSymbol failed for {}", path.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str());

    Ok(format::document_symbols(&result, file_name))
}

async fn workspace_symbols(
    args: &Value,
    pool: &LspPool,
    _doc_cache: &DocumentCache,
) -> Result<String> {
    let query = args["query"]
        .as_str()
        .context("Missing required argument: query")?;

    // If a file hint is provided, use its language server; otherwise use the first configured one.
    let client_arc = if let Some(file) = args.get("file").and_then(|f| f.as_str()) {
        let path = PathBuf::from(file);
        let (arc, _, _) = get_client_info_for_path(&path, pool).await?;
        arc
    } else {
        // No file hint given: we can't know which language server to query.
        bail!(
            "workspace_symbols requires a 'file' argument to identify which language server to use. \
             Example: {{\"query\": \"MyType\", \"file\": \"src/main.rs\"}}"
        )
    };

    let client = client_arc.lock().await;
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
    let (file, uri, line, col) = positional_args(args, pool, doc_cache).await?;
    let (client_arc, _, _) = get_client_info(args, pool).await?;
    let client = client_arc.lock().await;

    let result = client
        .request(
            "textDocument/signatureHelp",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": col },
            }),
        )
        .await
        .with_context(|| format!("signatureHelp failed for {}", file.display()))?;

    Ok(format::signature_help(&result))
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Parse `file`, `line`, `col` from args, ensure the file is open with the
/// appropriate LSP server, and return `(path, uri, lsp_line, lsp_col)`.
///
/// Line and col are converted from 1-indexed to 0-indexed.
async fn positional_args(
    args: &Value,
    pool: &LspPool,
    doc_cache: &DocumentCache,
) -> Result<(PathBuf, String, u32, u32)> {
    let path = file_path(args)?;
    let line = args["line"]
        .as_u64()
        .context("Missing required argument: line")?
        .saturating_sub(1) as u32;
    let col = args["col"]
        .as_u64()
        .context("Missing required argument: col")?
        .saturating_sub(1) as u32;

    let (client_arc, language_id, server_name) =
        get_client_info_for_path(&path, pool).await?;

    let uri = {
        let mut state = doc_cache.server_state(&server_name).await;
        let mut doc_map = state.get_doc_map();
        let client = client_arc.lock().await;
        let (uri, _) = client.ensure_open(&path, &language_id, &mut doc_map).await?;
        state.put_doc_map(doc_map);
        uri
    };

    Ok((path, uri, line, col))
}

/// Get the LSP client for the given file path without opening the file.
///
/// Returns `(client_arc, language_id, server_name)`.
async fn get_client_info(
    args: &Value,
    pool: &LspPool,
) -> Result<(
    std::sync::Arc<tokio::sync::Mutex<crate::lsp::LspClient>>,
    String,
    String,
)> {
    let path = file_path(args)?;
    get_client_info_for_path(&path, pool).await
}

async fn get_client_info_for_path(
    path: &Path,
    pool: &LspPool,
) -> Result<(
    std::sync::Arc<tokio::sync::Mutex<crate::lsp::LspClient>>,
    String,
    String,
)> {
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
                "No LSP server configured for extension '{ext}'. Add a [[servers]] entry to lsp-mcp.toml"
            )
        })?;

    let language_id = server_cfg.language_id_for_ext(&ext);
    let server_name = server_cfg.name.clone();

    let (client_arc, _) = pool.get_for_file(path).await?;

    Ok((client_arc, language_id, server_name))
}

fn file_path(args: &Value) -> Result<PathBuf> {
    let s = args["file"]
        .as_str()
        .context("Missing required argument: file")?;
    Ok(PathBuf::from(s))
}
