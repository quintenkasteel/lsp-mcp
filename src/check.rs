//! `lsp-mcp check` — validate configuration and verify language server availability.
//!
//! Checks:
//! 1. Config file is valid TOML and parses correctly.
//! 2. Each configured server's binary exists in PATH.
//! 3. File extension mappings are non-overlapping.
//! 4. Each server responds to an LSP `initialize` handshake within 10 seconds.
//! 5. Reports a summary with pass/fail for each server.

use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::Config;
use crate::init::is_in_path;
use crate::lsp::LspClient;

/// Run the check command.
///
/// Prints a diagnostic report to stderr. Returns `Ok(())` if all checks pass,
/// or an error summarising the failures.
pub async fn run(config_path: &Path) -> Result<()> {
    eprintln!("lsp-mcp check — validating configuration");
    eprintln!();

    // Check 1: config file exists
    if !config_path.exists() {
        anyhow::bail!(
            "Config file not found: {}\nRun `lsp-mcp init` to create one.",
            config_path.display()
        );
    }
    eprintln!("  ✓  Config file found: {}", config_path.display());

    // Check 2: config parses
    let cfg = Config::from_file(config_path).map_err(|e| {
        eprintln!("  ✗  Config parse error: {e}");
        e
    })?;
    eprintln!("  ✓  Config parses OK ({} server(s) configured)", cfg.servers.len());
    eprintln!();

    if cfg.servers.is_empty() {
        eprintln!("  ⚠  No [[servers]] entries defined. The MCP server will start but have no tools.");
        eprintln!("     Run `lsp-mcp init` to auto-detect language servers.");
        return Ok(());
    }

    // Check 3: binary availability + extension conflicts
    let mut ext_map: HashMap<String, String> = HashMap::new();
    let mut failures = 0usize;
    let mut servers_to_probe: Vec<&crate::config::ServerConfig> = Vec::new();

    for server in &cfg.servers {
        let binary = server.command.first().map(|s| s.as_str()).unwrap_or("");

        if binary.is_empty() {
            eprintln!("  ✗  [{name}] command is empty", name = server.name);
            failures += 1;
            continue;
        }

        if is_in_path(binary) {
            eprintln!(
                "  ✓  [{name}] binary found: {binary}",
                name = server.name
            );
            servers_to_probe.push(server);
        } else {
            eprintln!(
                "  ✗  [{name}] binary not found in PATH: {binary}",
                name = server.name
            );
            eprintln!("     Install it or correct the 'command' in lsp-mcp.toml.");
            failures += 1;
        }

        // Check extension conflicts
        for ext in &server.extensions {
            if let Some(prior) = ext_map.get(ext.as_str()) {
                eprintln!(
                    "  ⚠  [{name}] extension '{ext}' already claimed by '{prior}'",
                    name = server.name,
                    prior = prior
                );
            } else {
                ext_map.insert(ext.clone(), server.name.clone());
            }
        }

        // Warn if extensions list is empty
        if server.extensions.is_empty() {
            eprintln!(
                "  ⚠  [{name}] has no 'extensions' — it will never be selected",
                name = server.name
            );
        }
    }

    // Check 4: live LSP handshake for each server whose binary was found.
    // Uses the current working directory as a throw-away workspace root.
    if !servers_to_probe.is_empty() {
        eprintln!();
        eprintln!("Live connectivity check (LSP initialize handshake):");
        let workspace = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/tmp"));

        for server in &servers_to_probe {
            match tokio::time::timeout(
                Duration::from_secs(10),
                LspClient::start(server, &workspace),
            )
            .await
            {
                Ok(Ok(mut client)) => {
                    eprintln!(
                        "  ✓  [{name}] LSP initialize handshake OK",
                        name = server.name
                    );
                    // Attempt graceful shutdown; ignore errors during check.
                    let _ = tokio::time::timeout(
                        Duration::from_secs(3),
                        client.graceful_shutdown(),
                    )
                    .await;
                }
                Ok(Err(e)) => {
                    eprintln!(
                        "  ✗  [{name}] LSP initialize failed: {e}",
                        name = server.name
                    );
                    failures += 1;
                }
                Err(_) => {
                    eprintln!(
                        "  ✗  [{name}] LSP initialize timed out (10s)",
                        name = server.name
                    );
                    failures += 1;
                }
            }
        }
    }

    eprintln!();
    eprintln!(
        "Extension map ({} extension(s) configured):",
        ext_map.len()
    );
    let mut exts: Vec<(&String, &String)> = ext_map.iter().collect();
    exts.sort_by_key(|(e, _)| e.as_str());
    for (ext, server) in exts {
        eprintln!("  {ext:<12} → {server}");
    }

    eprintln!();
    if failures == 0 {
        eprintln!("All checks passed.");
        Ok(())
    } else {
        anyhow::bail!("{failures} check(s) failed. Fix the issues above and re-run.")
    }
}
