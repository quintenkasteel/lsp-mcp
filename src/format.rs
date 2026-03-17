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
pub fn workspace_symbols(result: &Value) -> String {
    let arr = match result.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return "No symbols found.".to_string(),
    };

    let mut lines = vec![format!("**Found {} symbol(s)**:", arr.len())];

    for sym in arr {
        let name = sym["name"].as_str().unwrap_or("?");
        let kind = symbol_kind(sym["kind"].as_u64().unwrap_or(0));

        // WorkspaceSymbol has `location` which can be Location or { uri }
        let uri = sym["location"]["uri"]
            .as_str()
            .unwrap_or("");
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
