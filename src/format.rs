//! LLM-optimized output formatters.
//!
//! Raw LSP responses are verbose JSON objects optimised for IDEs. These formatters
//! convert them into compact, human-readable text that is easier for an LLM to
//! consume and produces significantly fewer tokens.

use serde_json::Value;

use crate::lsp::uri_to_path;

// ---------------------------------------------------------------------------
// Hover
// ---------------------------------------------------------------------------

/// Format a `textDocument/hover` response.
///
/// Returns a concise markdown string with the type signature and documentation.
pub fn hover(result: &Value) -> String {
    if result.is_null() {
        return "No hover information available at this position.".to_string();
    }

    let contents = &result["contents"];
    let mut parts: Vec<String> = Vec::new();

    // contents can be: MarkedString | MarkedString[] | MarkupContent
    if let Some(kind) = contents.get("kind").and_then(|k| k.as_str()) {
        // MarkupContent { kind, value }
        let value = contents["value"].as_str().unwrap_or_default();
        if kind == "markdown" {
            parts.push(value.to_string());
        } else {
            parts.push(value.to_string());
        }
    } else if let Some(arr) = contents.as_array() {
        // MarkedString[]
        for item in arr {
            parts.push(marked_string_to_text(item));
        }
    } else {
        // Single MarkedString
        parts.push(marked_string_to_text(contents));
    }

    if let Some(range) = result.get("range") {
        let start_line = range["start"]["line"].as_u64().unwrap_or(0) + 1;
        parts.push(format!("*(at line {start_line})*"));
    }

    let text = parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    if text.is_empty() {
        "No hover information available at this position.".to_string()
    } else {
        text
    }
}

fn marked_string_to_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    // MarkedString { language, value }
    if let (Some(lang), Some(val)) = (
        v.get("language").and_then(|l| l.as_str()),
        v.get("value").and_then(|v| v.as_str()),
    ) {
        return format!("```{lang}\n{val}\n```");
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Locations (definition, references, implementation, type definition)
// ---------------------------------------------------------------------------

/// Format a `textDocument/definition` (or similar) response.
///
/// `label` is the action described, e.g. "definition", "references".
pub fn locations(result: &Value, label: &str) -> String {
    // Result can be Location | Location[] | LocationLink[]
    let locs: Vec<&Value> = if let Some(arr) = result.as_array() {
        arr.iter().collect()
    } else if result.is_object() {
        vec![result]
    } else {
        return format!("No {label} found.");
    };

    if locs.is_empty() {
        return format!("No {label} found.");
    }

    let mut lines = Vec::new();
    if locs.len() == 1 {
        lines.push(format!("**{label}**:"));
    } else {
        lines.push(format!("**{} {}s**:", locs.len(), label));
    }

    for loc in &locs {
        // Handles both Location { uri, range } and LocationLink { targetUri, targetRange }
        let uri = loc
            .get("uri")
            .or_else(|| loc.get("targetUri"))
            .and_then(|u| u.as_str())
            .unwrap_or("?");
        let range = loc
            .get("range")
            .or_else(|| loc.get("targetSelectionRange"))
            .or_else(|| loc.get("targetRange"));

        let file = uri_to_path(uri).unwrap_or_else(|_| uri.to_string());
        let (start_line, start_col) = range
            .map(|r| {
                (
                    r["start"]["line"].as_u64().unwrap_or(0) + 1,
                    r["start"]["character"].as_u64().unwrap_or(0) + 1,
                )
            })
            .unwrap_or((1, 1));

        lines.push(format!("  {file}:{start_line}:{start_col}"));
    }

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// Format a pull-diagnostics response or stored push diagnostics.
///
/// `file_hint` is an optional filename shown in the header.
pub fn diagnostics(diags: &[Value], file_hint: Option<&str>) -> String {
    if diags.is_empty() {
        if let Some(f) = file_hint {
            return format!("No diagnostics for {f}.");
        }
        return "No diagnostics.".to_string();
    }

    let mut errors = 0u32;
    let mut warnings = 0u32;
    let mut infos = 0u32;

    for d in diags {
        match d["severity"].as_u64().unwrap_or(1) {
            1 => errors += 1,
            2 => warnings += 1,
            _ => infos += 1,
        }
    }

    let mut lines = Vec::new();
    let summary = match file_hint {
        Some(f) => format!(
            "**{}**: {} error(s), {} warning(s), {} hint(s)",
            f, errors, warnings, infos
        ),
        None => format!(
            "{} error(s), {} warning(s), {} hint(s)",
            errors, warnings, infos
        ),
    };
    lines.push(summary);
    lines.push(String::new());

    for d in diags {
        let severity = match d["severity"].as_u64().unwrap_or(1) {
            1 => "ERROR",
            2 => "WARN",
            3 => "INFO",
            _ => "HINT",
        };
        let line = d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
        let col = d["range"]["start"]["character"].as_u64().unwrap_or(0) + 1;
        let msg = d["message"].as_str().unwrap_or("(no message)");
        let source = d
            .get("source")
            .and_then(|s| s.as_str())
            .map(|s| format!("[{s}] "))
            .unwrap_or_default();
        lines.push(format!("{severity} {line}:{col} {source}{msg}"));

        // Related information (e.g. "previous definition here")
        if let Some(related) = d.get("relatedInformation").and_then(|r| r.as_array()) {
            for rel in related {
                let rel_msg = rel["message"].as_str().unwrap_or("");
                let rel_uri = rel["location"]["uri"].as_str().unwrap_or("");
                let rel_line =
                    rel["location"]["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
                let rel_file =
                    uri_to_path(rel_uri).unwrap_or_else(|_| rel_uri.to_string());
                lines.push(format!("  → {rel_file}:{rel_line}: {rel_msg}"));
            }
        }
    }

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Document symbols
// ---------------------------------------------------------------------------

/// Format a `textDocument/documentSymbol` response.
pub fn document_symbols(result: &Value, file_hint: Option<&str>) -> String {
    if result.is_null() {
        return "No symbols found.".to_string();
    }

    let arr = match result.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return "No symbols found.".to_string(),
    };

    let mut lines = Vec::new();
    if let Some(f) = file_hint {
        lines.push(format!("**Symbols in {}**:", f));
    } else {
        lines.push("**Symbols**:".to_string());
    }

    for sym in arr {
        format_symbol(sym, 0, &mut lines);
    }

    lines.join("\n")
}

fn format_symbol(sym: &Value, indent: usize, lines: &mut Vec<String>) {
    let pad = "  ".repeat(indent);
    let name = sym["name"].as_str().unwrap_or("?");
    let kind = symbol_kind(sym["kind"].as_u64().unwrap_or(0));
    let line = sym["range"]["start"]["line"]
        .as_u64()
        .unwrap_or_else(|| {
            sym["location"]["range"]["start"]["line"]
                .as_u64()
                .unwrap_or(0)
        })
        + 1;

    lines.push(format!("{pad}{kind} {name} (line {line})"));

    // Hierarchical symbols have children.
    if let Some(children) = sym.get("children").and_then(|c| c.as_array()) {
        for child in children {
            format_symbol(child, indent + 1, lines);
        }
    }
}

fn symbol_kind(kind: u64) -> &'static str {
    match kind {
        1 => "📄 File",
        2 => "📦 Module",
        3 => "🔠 Namespace",
        4 => "📦 Package",
        5 => "🔷 Class",
        6 => "🔧 Method",
        7 => "🏷  Property",
        8 => "🏷  Field",
        9 => "🔨 Constructor",
        10 => "📊 Enum",
        11 => "📋 Interface",
        12 => "fn Function",
        13 => "📌 Variable",
        14 => "🔒 Constant",
        15 => "🔤 String",
        16 => "🔢 Number",
        17 => "⚡ Boolean",
        18 => "📦 Array",
        19 => "🗂  Object",
        20 => "🔑 Key",
        21 => "∅ Null",
        22 => "📊 EnumMember",
        23 => "🏗  Struct",
        24 => "📡 Event",
        25 => "⚙  Operator",
        26 => "⟨⟩ TypeParameter",
        _ => "• Symbol",
    }
}

// ---------------------------------------------------------------------------
// Workspace symbols
// ---------------------------------------------------------------------------

/// Format a `workspace/symbol` response.
///
/// Handles the `_truncated` sentinel appended by `tools::workspace_symbols`
/// when the server returns more than 200 results, rendering a human-readable
/// truncation notice instead of displaying the sentinel as a symbol.
pub fn workspace_symbols(result: &Value) -> String {
    let arr = match result.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return "No symbols found.".to_string(),
    };

    // The last element may be a truncation sentinel added by tools.rs.
    let (syms, truncated_count): (&[Value], Option<u64>) =
        match arr.last().and_then(|last| last.get("_truncated")).and_then(|v| v.as_u64()) {
            Some(n) => (&arr[..arr.len() - 1], Some(n)),
            None => (arr.as_slice(), None),
        };

    if syms.is_empty() {
        return "No symbols found.".to_string();
    }

    let mut lines = vec![format!("**Found {} symbol(s)**:", syms.len())];

    for sym in syms {
        let name = sym["name"].as_str().unwrap_or("?");
        let kind = symbol_kind(sym["kind"].as_u64().unwrap_or(0));

        // WorkspaceSymbol has `location` which can be Location or { uri }
        let uri = sym["location"]["uri"].as_str().unwrap_or("");
        let file = uri_to_path(uri).unwrap_or_else(|_| uri.to_string());
        let line = sym["location"]["range"]["start"]["line"]
            .as_u64()
            .unwrap_or(0)
            + 1;

        let container = sym
            .get("containerName")
            .and_then(|c| c.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| format!(" (in {s})"))
            .unwrap_or_default();

        lines.push(format!("  {kind} {name}{container} — {file}:{line}"));
    }

    if let Some(n) = truncated_count {
        lines.push(String::new());
        lines.push(format!(
            "*... and {n} more result(s) not shown (limit: 200). \
             Refine your query to see fewer results.*"
        ));
    }

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Signature help
// ---------------------------------------------------------------------------

/// Format a `textDocument/signatureHelp` response.
pub fn signature_help(result: &Value) -> String {
    if result.is_null() {
        return "No signature information available at this position.".to_string();
    }

    let sigs = match result["signatures"].as_array() {
        Some(s) if !s.is_empty() => s,
        _ => return "No signature information available at this position.".to_string(),
    };

    let active_sig = result["activeSignature"].as_u64().unwrap_or(0) as usize;
    let active_param = result["activeParameter"].as_u64();

    let sig = sigs.get(active_sig).unwrap_or(&sigs[0]);
    let label = sig["label"].as_str().unwrap_or("?");
    let doc = sig
        .get("documentation")
        .and_then(|d| {
            d.as_str()
                .map(|s| s.to_string())
                .or_else(|| d.get("value").and_then(|v| v.as_str()).map(|s| s.to_string()))
        })
        .unwrap_or_default();

    let mut lines = vec![format!("**Signature**: `{label}`")];

    if !doc.is_empty() {
        lines.push(doc);
    }

    if let (Some(params), Some(active)) = (sig["parameters"].as_array(), active_param) {
        if let Some(param) = params.get(active as usize) {
            let param_label = match &param["label"] {
                Value::String(s) => s.clone(),
                Value::Array(arr) if arr.len() == 2 => {
                    let start = arr[0].as_u64().unwrap_or(0) as usize;
                    let end = arr[1].as_u64().unwrap_or(0) as usize;
                    label.get(start..end).unwrap_or("?").to_string()
                }
                _ => "?".to_string(),
            };
            let param_doc = param
                .get("documentation")
                .and_then(|d| {
                    d.as_str()
                        .map(|s| s.to_string())
                        .or_else(|| d.get("value").and_then(|v| v.as_str()).map(|s| s.to_string()))
                })
                .unwrap_or_default();

            lines.push(format!("**Active parameter**: `{param_label}`"));
            if !param_doc.is_empty() {
                lines.push(param_doc);
            }
        }
    }

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Workspace edit (rename result)
// ---------------------------------------------------------------------------

/// Format a `WorkspaceEdit` returned by `textDocument/rename`.
///
/// Describes all file changes that would result from a rename operation.
pub fn workspace_edit(edit: &Value, new_name: &str) -> String {
    if edit.is_null() {
        return "No rename edits returned by the language server.".to_string();
    }

    let mut total_changes = 0usize;
    let mut lines = vec![format!("**Rename → `{new_name}`**")];
    lines.push(String::new());

    // Handle `changes`: { uri: TextEdit[] }
    if let Some(changes) = edit.get("changes").and_then(|c| c.as_object()) {
        for (uri, edits) in changes {
            let file = uri_to_path(uri).unwrap_or_else(|_| uri.clone());
            let edit_count = edits.as_array().map(|a| a.len()).unwrap_or(0);
            total_changes += edit_count;
            lines.push(format!("  **{file}** — {edit_count} change(s)"));
            if let Some(arr) = edits.as_array() {
                for e in arr {
                    let start_line = e["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
                    let new_text = e["newText"].as_str().unwrap_or("?");
                    lines.push(format!("    line {start_line}: → `{new_text}`"));
                }
            }
        }
    }

    // Handle `documentChanges`: TextDocumentEdit[]
    if let Some(doc_changes) = edit.get("documentChanges").and_then(|d| d.as_array()) {
        for change in doc_changes {
            // TextDocumentEdit or CreateFile/RenameFile/DeleteFile
            if let Some(edits) = change.get("edits").and_then(|e| e.as_array()) {
                let uri = change["textDocument"]["uri"].as_str().unwrap_or("?");
                let file = uri_to_path(uri).unwrap_or_else(|_| uri.to_string());
                total_changes += edits.len();
                lines.push(format!("  **{file}** — {} change(s)", edits.len()));
                for e in edits {
                    let start_line = e["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
                    let new_text = e["newText"].as_str().unwrap_or("?");
                    lines.push(format!("    line {start_line}: → `{new_text}`"));
                }
            } else if change.get("kind").is_some() {
                // File operation (CreateFile, RenameFile, DeleteFile)
                let kind = change["kind"].as_str().unwrap_or("?");
                let uri = change
                    .get("uri")
                    .or_else(|| change.get("newUri"))
                    .and_then(|u| u.as_str())
                    .unwrap_or("?");
                let file = uri_to_path(uri).unwrap_or_else(|_| uri.to_string());
                lines.push(format!("  {kind}: {file}"));
            }
        }
    }

    if total_changes == 0 && lines.len() <= 2 {
        return format!("Rename to `{new_name}` would make no changes.");
    }

    lines.insert(1, format!("Total: {total_changes} edit(s) across {} file(s)", lines.len().saturating_sub(2)));
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Format document (apply text edits)
// ---------------------------------------------------------------------------

/// Format the result of `textDocument/formatting`.
///
/// Returns the full formatted content of the file after applying all edits,
/// or a summary if the content is large.
pub fn format_document_edits(edits: &Value, original: &str) -> String {
    let arr = match edits.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return "File is already correctly formatted (no changes needed).".to_string(),
    };

    // Apply edits to produce the formatted content.
    // LSP edits must be applied in reverse order to avoid offset shifts.
    let lines_orig: Vec<&str> = original.lines().collect();
    let mut edits_sorted: Vec<&Value> = arr.iter().collect();
    edits_sorted.sort_by(|a, b| {
        let al = a["range"]["start"]["line"].as_u64().unwrap_or(0);
        let bl = b["range"]["start"]["line"].as_u64().unwrap_or(0);
        bl.cmp(&al) // reverse
    });

    // Build a mutable line buffer.
    let mut result_lines: Vec<String> = lines_orig.iter().map(|l| l.to_string()).collect();

    for edit in &edits_sorted {
        let start_line = edit["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
        let start_char = edit["range"]["start"]["character"].as_u64().unwrap_or(0) as usize;
        let end_line = edit["range"]["end"]["line"].as_u64().unwrap_or(0) as usize;
        let end_char = edit["range"]["end"]["character"].as_u64().unwrap_or(0) as usize;
        let new_text = edit["newText"].as_str().unwrap_or("");

        if start_line == end_line {
            // Single-line edit
            if let Some(line) = result_lines.get_mut(start_line) {
                let chars: Vec<char> = line.chars().collect();
                let s = start_char.min(chars.len());
                let e = end_char.min(chars.len());
                let mut new_line: String = chars[..s].iter().collect();
                new_line.push_str(new_text);
                new_line.extend(chars[e..].iter());
                *line = new_line;
            }
        } else if start_line <= end_line && end_line < result_lines.len() {
            // Multi-line edit: replace range with new_text lines.
            // Guard: start_line <= end_line prevents panic on inverted ranges
            // from malformed LSP servers; end_line bound prevents out-of-range splice.
            let new_lines: Vec<String> = new_text.lines().map(|l| l.to_string()).collect();
            result_lines.splice(start_line..=end_line, new_lines);
        }
    }

    let formatted = result_lines.join("\n");
    let line_count = result_lines.len();
    let change_count = arr.len();

    if line_count > 100 {
        format!(
            "Formatted successfully: {change_count} edit(s) applied, {line_count} lines total.\n\
             (Content truncated — file has been formatted but output is too large to display in full.)"
        )
    } else {
        format!(
            "Formatted ({change_count} edit(s) applied):\n\n```\n{formatted}\n```"
        )
    }
}

// ---------------------------------------------------------------------------
// Code actions
// ---------------------------------------------------------------------------

/// Format a `textDocument/codeAction` response.
pub fn code_actions(result: &Value) -> String {
    let arr = match result.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return "No code actions available at this position.".to_string(),
    };

    let mut lines = vec![format!("**{} code action(s) available**:", arr.len())];
    lines.push(String::new());

    for (i, action) in arr.iter().enumerate() {
        // Can be Command or CodeAction
        let title = action
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("(untitled)");
        let kind = action
            .get("kind")
            .and_then(|k| k.as_str())
            .map(|k| format!(" [{k}]"))
            .unwrap_or_default();
        let disabled = action
            .get("disabled")
            .and_then(|d| d.get("reason"))
            .and_then(|r| r.as_str())
            .map(|r| format!(" *(disabled: {r})*"))
            .unwrap_or_default();

        lines.push(format!("  {}. `{title}`{kind}{disabled}", i + 1));

        // Include diagnostics this action fixes, if present.
        if let Some(diags) = action
            .get("diagnostics")
            .and_then(|d| d.as_array())
            .filter(|d| !d.is_empty())
        {
            for d in diags {
                let msg = d["message"].as_str().unwrap_or("");
                lines.push(format!("     Fixes: {msg}"));
            }
        }
    }

    lines.push(String::new());
    lines.push(
        "*(To apply an action, use the `execute_command` tool with the \
         command identifier shown above.)*"
            .to_string(),
    );

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Execute command result
// ---------------------------------------------------------------------------

/// Format the result of `workspace/executeCommand`.
///
/// If the server returned a `WorkspaceEdit` (indicated by `changes` or
/// `documentChanges`), delegates to `workspace_edit` for a human-readable
/// diff. Otherwise returns the raw JSON result for the LLM to interpret.
pub fn execute_command_result(result: &Value, command: &str) -> String {
    if result.is_null() {
        return format!("Command `{command}` executed successfully (no output).");
    }

    // Check if the result looks like a WorkspaceEdit.
    if result.get("changes").is_some() || result.get("documentChanges").is_some() {
        let edit_summary = workspace_edit(result, command);
        return format!("**Command `{command}` produced workspace changes:**\n\n{edit_summary}");
    }

    // Generic result — return pretty-printed JSON.
    match serde_json::to_string_pretty(result) {
        Ok(pretty) => format!("Command `{command}` result:\n```json\n{pretty}\n```"),
        Err(_) => format!("Command `{command}` returned: {result}"),
    }
}

// ---------------------------------------------------------------------------
// Call hierarchy
// ---------------------------------------------------------------------------

/// Format the result of `callHierarchy/incomingCalls`.
pub fn incoming_calls(items: &Value) -> String {
    let arr = match items.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return "No incoming calls found.".to_string(),
    };

    let mut lines = vec![format!("**{} caller(s)**:", arr.len())];
    for item in arr {
        let caller = &item["from"];
        let name = caller["name"].as_str().unwrap_or("?");
        let kind = symbol_kind_number(caller["kind"].as_u64().unwrap_or(12));
        let uri = caller["uri"].as_str().unwrap_or("");
        let file = uri_to_path(uri).unwrap_or_else(|_| uri.to_string());
        let line = caller["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;

        lines.push(format!("  {kind} **{name}** — {file}:{line}"));

        // Show which ranges within the caller call this function.
        if let Some(ranges) = item["fromRanges"].as_array() {
            for r in ranges.iter().take(3) {
                let call_line = r["start"]["line"].as_u64().unwrap_or(0) + 1;
                lines.push(format!("    called at line {call_line}"));
            }
            if ranges.len() > 3 {
                lines.push(format!("    ... and {} more call site(s)", ranges.len() - 3));
            }
        }
    }

    lines.join("\n")
}

/// Format the result of `callHierarchy/outgoingCalls`.
pub fn outgoing_calls(items: &Value) -> String {
    let arr = match items.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return "No outgoing calls found.".to_string(),
    };

    let mut lines = vec![format!("**Calls {} function(s)**:", arr.len())];
    for item in arr {
        let callee = &item["to"];
        let name = callee["name"].as_str().unwrap_or("?");
        let kind = symbol_kind_number(callee["kind"].as_u64().unwrap_or(12));
        let uri = callee["uri"].as_str().unwrap_or("");
        let file = uri_to_path(uri).unwrap_or_else(|_| uri.to_string());
        let line = callee["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;

        lines.push(format!("  {kind} **{name}** — {file}:{line}"));

        if let Some(ranges) = item["fromRanges"].as_array() {
            for r in ranges.iter().take(3) {
                let call_line = r["start"]["line"].as_u64().unwrap_or(0) + 1;
                lines.push(format!("    called at line {call_line}"));
            }
            if ranges.len() > 3 {
                lines.push(format!("    ... and {} more call site(s)", ranges.len() - 3));
            }
        }
    }

    lines.join("\n")
}

fn symbol_kind_number(kind: u64) -> &'static str {
    match kind {
        5 => "class",
        6 => "method",
        9 => "constructor",
        12 => "fn",
        _ => "symbol",
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hover_null_returns_message() {
        let s = hover(&json!(null));
        assert!(s.contains("No hover"));
    }

    #[test]
    fn hover_markup_content() {
        let s = hover(&json!({
            "contents": { "kind": "markdown", "value": "```rust\nfn foo() -> i32\n```\nDoes foo." }
        }));
        assert!(s.contains("foo"));
        assert!(s.contains("Does foo"));
    }

    #[test]
    fn hover_array_marked_strings() {
        let s = hover(&json!({
            "contents": [
                { "language": "rust", "value": "fn bar()" },
                "Some docs"
            ]
        }));
        assert!(s.contains("bar"));
        assert!(s.contains("Some docs"));
    }

    #[test]
    fn diagnostics_empty() {
        let s = diagnostics(&[], Some("main.rs"));
        assert!(s.contains("No diagnostics"));
    }

    #[test]
    fn diagnostics_with_error() {
        let s = diagnostics(
            &[json!({
                "severity": 1,
                "range": { "start": { "line": 4, "character": 2 }, "end": { "line": 4, "character": 10 } },
                "message": "type mismatch",
                "source": "rustc"
            })],
            Some("lib.rs"),
        );
        assert!(s.contains("ERROR"));
        assert!(s.contains("5:")); // 1-indexed
        assert!(s.contains("type mismatch"));
        assert!(s.contains("[rustc]"));
    }

    #[test]
    fn document_symbols_empty() {
        let s = document_symbols(&json!(null), None);
        assert!(s.contains("No symbols"));
    }

    #[test]
    fn document_symbols_list() {
        let s = document_symbols(
            &json!([
                {
                    "name": "main",
                    "kind": 12,
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 5, "character": 1 } }
                }
            ]),
            Some("main.rs"),
        );
        assert!(s.contains("main"));
        assert!(s.contains("fn Function"));
    }

    #[test]
    fn workspace_edit_null() {
        let s = workspace_edit(&json!(null), "new_name");
        assert!(s.contains("No rename edits"));
    }

    #[test]
    fn code_actions_empty() {
        let s = code_actions(&json!([]));
        assert!(s.contains("No code actions"));
    }

    #[test]
    fn code_actions_with_items() {
        let s = code_actions(&json!([
            { "title": "Add missing import", "kind": "quickfix" },
            { "title": "Inline variable", "kind": "refactor.inline" }
        ]));
        assert!(s.contains("2 code action(s)"));
        assert!(s.contains("Add missing import"));
        assert!(s.contains("quickfix"));
    }

    #[test]
    fn format_document_no_edits() {
        let s = format_document_edits(&json!([]), "fn main() {}");
        assert!(s.contains("already correctly formatted"));
    }
}
