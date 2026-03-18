//! `lsp-mcp init` — auto-detect installed language servers and write a config.
//!
//! Scans PATH for known LSP server binaries and generates a `lsp-mcp.toml`
//! in the current directory. Safe to run multiple times (will not overwrite
//! an existing config without confirmation via `--force`).

use anyhow::{bail, Result};
use std::path::Path;

/// Known language server configurations to probe for.
struct KnownServer {
    /// Display name.
    name: &'static str,
    /// Binary name to look for in PATH.
    binary: &'static str,
    /// Full command to use in config.
    command: &'static [&'static str],
    /// File extensions handled.
    extensions: &'static [&'static str],
    /// Root marker files.
    root_markers: &'static [&'static str],
}

const KNOWN_SERVERS: &[KnownServer] = &[
    KnownServer {
        name: "rust",
        binary: "rust-analyzer",
        command: &["rust-analyzer"],
        extensions: &[".rs"],
        root_markers: &["Cargo.toml"],
    },
    KnownServer {
        name: "typescript",
        binary: "typescript-language-server",
        command: &["typescript-language-server", "--stdio"],
        extensions: &[".ts", ".tsx", ".js", ".jsx"],
        root_markers: &["package.json", "tsconfig.json"],
    },
    KnownServer {
        name: "python",
        binary: "pyright-langserver",
        command: &["pyright-langserver", "--stdio"],
        extensions: &[".py", ".pyw"],
        root_markers: &["pyproject.toml", "setup.py"],
    },
    KnownServer {
        name: "python-pylsp",
        binary: "pylsp",
        command: &["pylsp"],
        extensions: &[".py", ".pyw"],
        root_markers: &["pyproject.toml", "setup.py"],
    },
    KnownServer {
        name: "haskell",
        binary: "haskell-language-server-wrapper",
        command: &["haskell-language-server-wrapper", "--lsp"],
        extensions: &[".hs", ".lhs"],
        root_markers: &["stack.yaml", "cabal.project", "hie.yaml"],
    },
    KnownServer {
        name: "go",
        binary: "gopls",
        command: &["gopls"],
        extensions: &[".go"],
        root_markers: &["go.mod"],
    },
    KnownServer {
        name: "clangd",
        binary: "clangd",
        command: &["clangd"],
        extensions: &[".c", ".h", ".cpp", ".cc", ".cxx", ".hpp"],
        root_markers: &["compile_commands.json", "CMakeLists.txt"],
    },
    KnownServer {
        name: "zls",
        binary: "zls",
        command: &["zls"],
        extensions: &[".zig"],
        root_markers: &["build.zig"],
    },
    KnownServer {
        name: "lua-ls",
        binary: "lua-language-server",
        command: &["lua-language-server"],
        extensions: &[".lua"],
        root_markers: &[".luarc.json"],
    },
    KnownServer {
        name: "ruby-lsp",
        binary: "ruby-lsp",
        command: &["ruby-lsp"],
        extensions: &[".rb"],
        root_markers: &["Gemfile"],
    },
    KnownServer {
        name: "canopy",
        binary: "canopy-lsp",
        command: &["canopy-lsp", "--stdio"],
        extensions: &[".can"],
        root_markers: &["canopy.json"],
    },
    KnownServer {
        name: "elm",
        binary: "elm-language-server",
        command: &["elm-language-server"],
        extensions: &[".elm"],
        root_markers: &["elm.json"],
    },
    KnownServer {
        name: "ocaml",
        binary: "ocamllsp",
        command: &["ocamllsp"],
        extensions: &[".ml", ".mli"],
        root_markers: &["dune-project"],
    },
    KnownServer {
        name: "elixir",
        binary: "elixir-ls",
        command: &["elixir-ls"],
        extensions: &[".ex", ".exs"],
        root_markers: &["mix.exs"],
    },
];

/// Run the init wizard.
///
/// Detects installed LSP servers and writes `lsp-mcp.toml` to the current
/// directory (or the path specified by `output`). Fails if the file already
/// exists and `force` is false.
pub async fn run(output: &Path, force: bool) -> Result<()> {
    if output.exists() && !force {
        bail!(
            "{} already exists. Use --force to overwrite.",
            output.display()
        );
    }

    eprintln!("lsp-mcp init — scanning for language servers...");
    eprintln!();

    let found: Vec<&KnownServer> = KNOWN_SERVERS
        .iter()
        .filter(|s| is_in_path(s.binary))
        .collect();

    // Deduplicate by extension — if python-pylsp and pyright are both found,
    // prefer pyright (listed first in KNOWN_SERVERS).
    let mut seen_exts: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    let mut selected: Vec<&KnownServer> = Vec::new();
    for server in &found {
        let new_exts: Vec<&'static str> = server
            .extensions
            .iter()
            .copied()
            .filter(|e| !seen_exts.contains(e))
            .collect();
        if !new_exts.is_empty() {
            for ext in &new_exts {
                seen_exts.insert(ext);
            }
            selected.push(server);
        }
    }

    if selected.is_empty() {
        eprintln!("No known language servers found in PATH.");
        eprintln!();
        eprintln!("Install a language server and re-run, or manually edit lsp-mcp.toml.");
        eprintln!("See lsp-mcp.example.toml for the configuration format.");
        return Ok(());
    }

    eprintln!("Found {} language server(s):", selected.len());
    for s in &selected {
        eprintln!("  ✓  {} ({})", s.name, s.binary);
    }
    eprintln!();

    let toml = generate_toml(&selected);
    tokio::fs::write(output, &toml).await?;

    eprintln!("Written: {}", output.display());
    eprintln!();
    eprintln!(
        "Next step: add lsp-mcp to your MCP client config, e.g. ~/.claude/settings.json:"
    );
    eprintln!();
    eprintln!(r#"  {{"#);
    eprintln!(r#"    "mcpServers": {{"#);
    eprintln!(r#"      "lsp": {{"#);
    eprintln!(r#"        "command": "lsp-mcp","#);
    eprintln!(r#"        "args": ["--workspace", "/path/to/your/project"]"#);
    eprintln!(r#"      }}"#);
    eprintln!(r#"    }}"#);
    eprintln!(r#"  }}"#);

    Ok(())
}

/// Generate TOML config text for the selected servers.
fn generate_toml(servers: &[&KnownServer]) -> String {
    let mut out = String::from(
        "# lsp-mcp.toml — generated by `lsp-mcp init`\n\
         # Edit as needed. See lsp-mcp.example.toml for all options.\n\n",
    );

    for s in servers {
        out.push_str(&format!("[[servers]]\n"));
        out.push_str(&format!("name       = {:?}\n", s.name));

        let cmd_str = s
            .command
            .iter()
            .map(|c| format!("{c:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("command    = [{cmd_str}]\n"));

        let ext_str = s
            .extensions
            .iter()
            .map(|e| format!("{e:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("extensions = [{ext_str}]\n"));

        let marker_str = s
            .root_markers
            .iter()
            .map(|m| format!("{m:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("root_markers = [{marker_str}]\n"));
        out.push('\n');
    }

    out
}

/// Check whether a binary exists in PATH.
pub fn is_in_path(binary: &str) -> bool {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join(binary).is_file() {
                return true;
            }
        }
    }
    false
}
