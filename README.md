# lsp-mcp

Connect **any language server** to Claude, ChatGPT, Cursor, and other MCP clients.

Instead of building a bespoke MCP server for every language, `lsp-mcp` bridges the
Language Server Protocol (LSP) — already implemented for hundreds of languages — to
the Model Context Protocol (MCP).

## Why

AI agents currently treat source code as text. Language servers know the semantics:
types, definitions, call graphs, errors. `lsp-mcp` gives agents that knowledge with
~50–200 token responses instead of dumping entire files.

## Install

```sh
cargo install lsp-mcp
```

Or build from source:

```sh
git clone https://github.com/quinten/lsp-mcp
cd lsp-mcp
cargo build --release
# binary at: target/release/lsp-mcp
```

## Quick start

1. Copy the example config to your project root:

```sh
cp lsp-mcp.example.toml lsp-mcp.toml
# Edit lsp-mcp.toml to match your language server(s)
```

2. Add to your Claude Code MCP config (`~/.claude/settings.json`):

```json
{
  "mcpServers": {
    "lsp": {
      "command": "lsp-mcp",
      "args": ["--workspace", "/path/to/your/project"]
    }
  }
}
```

3. Ask Claude to use the tools:

> "What is the type of `process_user` at line 42 of `src/api.rs`?"

## Tools

| Tool | Description |
|------|-------------|
| `hover` | Type info and docs for a symbol |
| `definition` | Where a symbol is defined |
| `references` | All usages of a symbol |
| `type_definition` | Type definition of a symbol |
| `implementation` | Implementations of an interface/trait |
| `diagnostics` | Compiler errors and warnings for a file |
| `document_symbols` | All symbols defined in a file |
| `workspace_symbols` | Search symbols across the project |
| `signature_help` | Function signature at call site |

All positional tools take `file` (path), `line` (1-indexed), `col` (1-indexed).

## Config reference

```toml
[[servers]]
name        = "rust"                    # Unique name (for logging)
command     = ["rust-analyzer"]         # Binary + args; must speak LSP over stdio
extensions  = [".rs"]                   # File extensions routed to this server
root_markers = ["Cargo.toml"]          # (future) workspace root detection
language_id = "rust"                   # Override LSP languageId (inferred if omitted)
```

## How it works

```
Claude / MCP client
      │  JSON-RPC (stdio, newline-delimited)
      ▼
  lsp-mcp
      │  JSON-RPC (stdio, Content-Length framed)
      ▼
  rust-analyzer / canopy-lsp / ...
```

`lsp-mcp` maintains a persistent LSP session per language server. When a tool is
called, it syncs the file to the server (full-text, only on change), sends the LSP
request, and formats the response into compact, LLM-optimized text.

## Logging

Set `LSP_MCP_LOG=debug` to see all LSP traffic:

```sh
LSP_MCP_LOG=debug lsp-mcp
```

## License

MIT OR Apache-2.0
