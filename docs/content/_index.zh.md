---
title: FluxGauss
description: 将 OpenGauss/PostgreSQL PL/pgSQL 存储过程转换为 Spring Boot + MyBatis Java 项目。
---

FluxGauss 基于 ogsql-parser AST，将 OpenGauss / PostgreSQL 的 PL/pgSQL 存储过程转换为可直接构建的 Spring Boot + MyBatis Java 项目——Service 类、Mapper 接口、MyBatis XML 映射以及单元测试。

项目提供两个可互换的引擎，共享同一 YAML 配置格式：

- **Python 引擎** — `converter/flux_gauss.py`，也提供独立的 `fluxgauss-py` 二进制分发。
- **Rust 引擎** — `cargo run --bin fluxgauss`，以及 `fluxgauss-mcp` MCP 服务器。

## 从这里开始

- [文档]({{< relref "/docs" >}})
- [快速开始](docs/getting-started/)
- [CLI 参考](docs/cli-reference/)
- [配置说明](docs/configuration/)
- [架构](docs/architecture/)
- [MCP 服务器](docs/mcp/)
- [贡献指南](docs/contributing/)
- [版本说明](release/)
