use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

mod config;
mod document;
mod format;
mod lsp;
mod mcp;
mod pool;
mod tools;

#[derive(Parser)]
#[command(
    name = "lsp-mcp",
    version,
    about = "LSP to MCP bridge — connect any language server to Claude and other AI agents"
)]
struct Cli {
    /// Config file (default: ./lsp-mcp.toml)
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Workspace root (default: current directory)
    #[arg(short, long)]
    workspace: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Logging goes to stderr — stdout is reserved for MCP JSON-RPC.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("LSP_MCP_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();

    let config_path = cli
        .config
        .or_else(|| {
            let p = PathBuf::from("lsp-mcp.toml");
            p.exists().then_some(p)
        })
        .unwrap_or_else(|| PathBuf::from("lsp-mcp.toml"));

    let cfg = config::Config::from_file(&config_path).unwrap_or_else(|_| {
        tracing::warn!(
            "No config found at {}. Starting with empty server list.",
            config_path.display()
        );
        config::Config::default()
    });

    let workspace = cli
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    mcp::serve(cfg, workspace).await
}
