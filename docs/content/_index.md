---
title: FluxGauss
description: Convert OpenGauss/PostgreSQL PL/pgSQL stored procedures into a Spring Boot + MyBatis Java project.
---

FluxGauss converts OpenGauss and PostgreSQL stored procedures written in PL/pgSQL into a ready-to-build Spring Boot + MyBatis Java project — Service classes, Mapper interfaces, MyBatis XML mappers, and unit tests — using the ogsql-parser AST.

It ships with two interchangeable engines that share the same YAML configuration format:

- **Python engine** — `converter/flux_gauss.py`, also distributed as a standalone `fluxgauss-py` binary.
- **Rust engine** — `cargo run --bin fluxgauss`, plus the `fluxgauss-mcp` MCP server.

## Where to go next

- [Documentation]({{< relref "/docs" >}})
- [Get started](docs/getting-started/)
- [CLI reference](docs/cli-reference/)
- [Configuration](docs/configuration/)
- [Architecture](docs/architecture/)
- [MCP server](docs/mcp/)
- [Contributing](docs/contributing/)
- [Release notes](release/)
