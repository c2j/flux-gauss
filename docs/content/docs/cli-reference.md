---
title: CLI reference
description: Command-line flags for the Python converter, the Rust fluxgauss binary, and fluxgauss-mcp.
weight: 20
---

Both engines accept the same flags; the Rust binary is built on `clap` and mirrors the Python `argparse` interface.

## Python engine {#python}

Entry point: `python3 converter/flux_gauss.py` (or the installed `fluxgauss` script / `fluxgauss-py` binary).

| Flag | Description |
|------|-------------|
| `-c`, `--config FILE` | Path to the YAML config file. |
| `-o`, `--output DIR` | Output directory. |
| `-s`, `--sources SQL...` | One-shot mode: list of SQL source files (no config file). |
| `--full` | Force full regeneration, ignoring the cache. |
| `--resume` | Resume from checkpoint; skip packages already generated. |
| `--skip-validate` | Skip SQL syntax validation. |
| `--encoding ENC` | Source encoding for generated code (default UTF-8). |
| `--report FILE` | Custom path for the Markdown conversion report. |
| `--debug` | Debug mode: inject SQL source line-range comments into generated Java/XML. |
| `-v`, `--version` | Show version information. |
| `--mcp` | Start as an MCP server (stdio transport). |
| `-h`, `--help` | Show help. |

## Rust engine {#rust}

Entry point: `cargo run --bin fluxgauss -- ...` (package `fluxgauss` in `crates/fluxgauss`).

The clap-derived flags match the Python engine: `-c/--config`, `-o/--output`, `-s/--sources` (one or more), `--full`, `--resume`, `--report`, `--skip-validate`, `--encoding` (default `utf-8`), `--debug`, `--mcp`.

## MCP server {#mcp-bin}

`fluxgauss-mcp` (package `fluxgauss-mcp` in `crates/fluxgauss-mcp`, binary `fluxgauss-mcp`) is a standalone MCP server built on `rmcp` over stdio. See [MCP server](mcp/).
