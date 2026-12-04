---
title: MCP server
description: fluxgauss-mcp exposes validate_sql and convert_sql over MCP stdio for AI clients.
weight: 50
---

FluxGauss ships an MCP server so AI clients (and other MCP hosts) can validate PL/pgSQL and trigger conversions without shelling out to the CLI.

## Server binary {#server}

`fluxgauss-mcp` lives in `crates/fluxgauss-mcp` (package `fluxgauss-mcp`, binary `fluxgauss-mcp`), built on `rmcp` with stdio transport:

```bash
cargo build --release -p fluxgauss-mcp
./target/release/fluxgauss-mcp
```

Both converter engines also accept `--mcp` to start in MCP server mode directly.

## Tools {#tools}

| Tool | Description |
|------|-------------|
| `validate_sql` | Validate SQL stored-procedure files for syntax errors. Accepts a list of file paths and returns line/column-level error details. |
| `convert_sql` | Convert SQL stored-procedure files into a Spring Boot + MyBatis Java project. Accepts either a config JSON (same schema as `fluxgauss.yaml`) or individual parameters (`files`, `output_dir`, `base_package`). |

## Typical client config {#client}

```json
{
  "mcpServers": {
    "fluxgauss": {
      "command": "/absolute/path/to/fluxgauss-mcp"
    }
  }
}
```

Point `command` at the built binary (or `cargo run -p fluxgauss-mcp --` during development). The server is stateless per call; conversion output follows the same rules as the CLI, including the `.fluxgauss` incremental cache under the configured `output_dir`.
