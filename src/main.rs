use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

mod check;
mod config;
mod document;
mod format;
mod init;
mod lsp;
mod mcp;
mod pool;
mod tools;

#[derive(Parser)]
#[command(
    name = "lsp-mcp",
    version,
    about = "LSP to MCP bridge — connect any language server to Claude and other AI agents",
    long_about = "lsp-mcp bridges Language Server Protocol (LSP) servers to the \
                  Model Context Protocol (MCP), giving AI agents semantic code \
                  intelligence: types, definitions, references, diagnostics, and more.\n\n\
                  Run without a subcommand to start the MCP server (stdio)."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Config file path (default: ./lsp-mcp.toml)
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Workspace root directory (default: current directory)
    #[arg(short, long, global = true)]
    workspace: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the MCP server over stdio (default when no subcommand given)
    Serve,

    /// Auto-detect installed language servers and write lsp-mcp.toml
    Init {
        /// Overwrite an existing config file
        #[arg(long)]
        force: bool,
        /// Output path (default: ./lsp-mcp.toml)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Validate the config and check that all configured server binaries exist
    Check,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Log to stderr — stdout is reserved for MCP JSON-RPC.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("LSP_MCP_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();

    let config_path = cli.config.unwrap_or_else(|| PathBuf::from("lsp-mcp.toml"));

    let workspace = cli
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let cfg = config::Config::from_file(&config_path).unwrap_or_else(|_| {
                tracing::warn!(
                    "No config found at {}. Starting with no language servers.",
                    config_path.display()
                );
                config::Config::default()
            });
            mcp::serve(cfg, workspace).await
        }

        Command::Init { force, output } => {
            let out = output.unwrap_or_else(|| PathBuf::from("lsp-mcp.toml"));
            init::run(&out, force).await
        }

        Command::Check => check::run(&config_path).await,
    }
}
