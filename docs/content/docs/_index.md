---
title: Docs
description: Install FluxGauss, write a config, convert PL/pgSQL, and verify the generated Maven project.
type: docs
icon: fa-solid fa-book
sidebar_root_for: self
sidebar_root_link_self: true
cascade:
  type: docs
  footer_style: slim
---

FluxGauss turns PL/pgSQL packages into a Spring Boot + MyBatis project. Both the Python and Rust engines accept the same `fluxgauss.yaml` configuration.

- [Get started](getting-started/)
- [CLI reference](cli-reference/)
- [Configuration](configuration/)
- [Architecture](architecture/)
- [MCP server](mcp/)
- [Contributing](contributing/)
{.cards}

> [!NOTE]
> The Python engine needs the external `ogsql` parser binary (`OGSQL_BIN`, `PATH`, or the repo-local fallback). The Rust engine builds the parser in as a pinned git dependency — no separate binary is required.
