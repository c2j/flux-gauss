---
title: MCP 服务器
description: fluxgauss-mcp 通过 MCP stdio 暴露 validate_sql 与 convert_sql，供 AI 客户端调用。
weight: 50
---

FluxGauss 内置 MCP 服务器，AI 客户端（及其他 MCP 宿主）无需调用命令行即可校验 PL/pgSQL 并触发转换。

## 服务器二进制 {#server}

`fluxgauss-mcp` 位于 `crates/fluxgauss-mcp`（包名 `fluxgauss-mcp`，二进制 `fluxgauss-mcp`），基于 `rmcp`、经 stdio 传输：

```bash
cargo build --release -p fluxgauss-mcp
./target/release/fluxgauss-mcp
```

两个转换引擎也都支持 `--mcp` 参数，直接以 MCP 服务器模式启动。

## 工具 {#tools}

| 工具 | 说明 |
|------|------|
| `validate_sql` | 校验 SQL 存储过程文件的语法错误。接受文件路径列表，返回行/列级错误详情。 |
| `convert_sql` | 将 SQL 存储过程文件转换为 Spring Boot + MyBatis Java 项目。接受配置 JSON（与 `fluxgauss.yaml` 同构）或单独参数（`files`、`output_dir`、`base_package`）。 |

## 客户端配置示例 {#client}

```json
{
  "mcpServers": {
    "fluxgauss": {
      "command": "/absolute/path/to/fluxgauss-mcp"
    }
  }
}
```

将 `command` 指向编译产物（开发时可用 `cargo run -p fluxgauss-mcp --`）。服务器按调用无状态处理；转换输出遵循与 CLI 相同的规则，包括在配置的 `output_dir` 下写入 `.fluxgauss` 增量缓存。
