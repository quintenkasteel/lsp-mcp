//! Configuration types and file parsing.
//!
//! lsp-mcp reads a TOML config file that maps file extensions to language server commands.
//! Example config:
//!
//! ```toml
//! [[servers]]
//! name = "rust"
//! command = ["rust-analyzer"]
//! extensions = [".rs"]
//! root_markers = ["Cargo.toml"]
//!
//! [[servers]]
//! name = "canopy"
//! command = ["canopy-lsp", "--stdio"]
//! extensions = [".can"]
//! root_markers = ["canopy.json"]
//! ```

use anyhow::Result;
use serde::Deserialize;
use std::path::Path;

/// Top-level config file structure.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    /// Language server configurations.
    #[serde(default)]
    pub servers: Vec<ServerConfig>,
}

/// Configuration for a single language server.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    /// Unique name for this server (used in error messages and logging).
    pub name: String,

    /// Command to spawn the language server. First element is the binary,
    /// remaining elements are arguments. The server must speak LSP over stdio.
    pub command: Vec<String>,

    /// File extensions this server handles (e.g. `[".rs"]`, `[".ts", ".tsx"]`).
    pub extensions: Vec<String>,

    /// Files/directories that indicate a workspace root (e.g. `["Cargo.toml"]`).
    /// Reserved for future auto-detection of workspace boundaries.
    #[serde(default)]
    #[allow(dead_code)]
    pub root_markers: Vec<String>,

    /// Override the LSP `languageId` sent in `textDocument/didOpen`.
    /// Inferred from extension if not set.
    #[serde(default)]
    pub language_id: Option<String>,
}

impl Config {
    /// Load config from a TOML file.
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let cfg: Config = toml::from_str(&text)?;
        Ok(cfg)
    }

    /// Find the server config for a given file extension (with leading dot, e.g. `.rs`).
    pub fn server_for_ext(&self, ext: &str) -> Option<&ServerConfig> {
        self.servers
            .iter()
            .find(|s| s.extensions.iter().any(|e| e == ext))
    }
}

impl ServerConfig {
    /// Derive the LSP `languageId` for this server, from explicit config or by
    /// mapping well-known extensions.
    pub fn language_id_for_ext(&self, ext: &str) -> String {
        if let Some(id) = &self.language_id {
            return id.clone();
        }
        language_id_for_ext(ext).to_string()
    }
}

/// Map a file extension (with leading dot) to an LSP language identifier.
fn language_id_for_ext(ext: &str) -> &'static str {
    match ext {
        ".rs" => "rust",
        ".py" | ".pyw" => "python",
        ".ts" => "typescript",
        ".tsx" => "typescriptreact",
        ".js" | ".mjs" | ".cjs" => "javascript",
        ".jsx" => "javascriptreact",
        ".hs" | ".lhs" => "haskell",
        ".go" => "go",
        ".c" | ".h" => "c",
        ".cpp" | ".cc" | ".cxx" | ".hpp" => "cpp",
        ".java" => "java",
        ".rb" => "ruby",
        ".swift" => "swift",
        ".kt" | ".kts" => "kotlin",
        ".lua" => "lua",
        ".zig" => "zig",
        ".elm" => "elm",
        ".can" => "canopy",
        ".ex" | ".exs" => "elixir",
        ".ml" | ".mli" => "ocaml",
        ".cs" => "csharp",
        ".fs" | ".fsi" | ".fsx" => "fsharp",
        ".dart" => "dart",
        ".r" | ".R" => "r",
        ".jl" => "julia",
        _ => "plaintext",
    }
}
