---
title: 文档
description: 安装 FluxGauss、编写配置、执行 PL/pgSQL 转换并验证生成的 Maven 项目。
type: docs
icon: fa-solid fa-book
sidebar_root_for: self
sidebar_root_link_self: true
cascade:
  type: docs
  footer_style: slim
---

FluxGauss 将 PL/pgSQL 包转换为 Spring Boot + MyBatis 项目。Python 与 Rust 两个引擎接受相同的 `fluxgauss.yaml` 配置。

- [快速开始](getting-started/)
- [CLI 参考](cli-reference/)
- [配置说明](configuration/)
- [架构](architecture/)
- [MCP 服务器](mcp/)
- [贡献指南](contributing/)
{.cards}

> [!NOTE]
> Python 引擎需要外部 `ogsql` 解析器二进制（通过 `OGSQL_BIN`、`PATH` 或仓库内回退路径解析）。Rust 引擎将解析器作为固定 git 依赖直接编译，无需单独二进制。
