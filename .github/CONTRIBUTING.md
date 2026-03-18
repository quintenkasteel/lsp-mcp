# Contributing to lsp-mcp

Thank you for your interest in contributing!

## Building

```sh
git clone https://github.com/quinten-janssen/lsp-mcp
cd lsp-mcp
cargo build
```

Release build (optimised, stripped):

```sh
cargo build --release
```

## Running Tests

```sh
cargo test
```

All tests are unit tests in each source module. No external dependencies or language
servers are required to run the test suite.

## Code Style

```sh
cargo fmt           # format
cargo clippy        # lint (warnings are errors in CI)
```

CI enforces `cargo fmt --check` and `cargo clippy -- -D warnings`. Fix any warnings
before opening a PR.

## Adding a New Language Server

To add auto-detection support for a language server in `lsp-mcp init`:

1. Open `src/init.rs`
2. Add a new `KnownServer` entry to the `KNOWN_SERVERS` slice:

```rust
KnownServer {
    name: "my-lang",
    binary: "my-lang-server",          // binary name searched in $PATH
    command: &["my-lang-server", "--stdio"],
    extensions: &[".ml"],
    root_markers: &["my-lang.toml"],
},
```

3. Add the server to `lsp-mcp.example.toml` with a comment
4. Update the Supported Languages table in `README.md`
5. Open a PR — include the server name, its GitHub/homepage, and which languages it covers

## What to Work On

- **Good first issues**: look for issues labelled `good first issue`
- **Language servers**: adding more entries to `KNOWN_SERVERS` is always welcome
- **Formatter improvements**: `src/format.rs` contains all LLM output formatters —
  better output for specific tools is useful
- **Test coverage**: adding integration-style tests for formatters in `src/format.rs`

## Pull Request Checklist

- [ ] `cargo fmt` passes
- [ ] `cargo clippy -- -D warnings` passes
- [ ] `cargo test` passes
- [ ] New behaviour is covered by tests where possible
- [ ] README is updated if user-visible behaviour changed

## Commit Style

Short imperative subject line, e.g.:

```
feat: add elixir-ls to known servers
fix: handle null hover response from pylsp
```

## License

By submitting a pull request you agree to license your contribution under the
MIT OR Apache-2.0 dual license.
