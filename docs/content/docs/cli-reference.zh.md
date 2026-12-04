---
title: CLI 参考
description: Python 转换器、Rust fluxgauss 二进制与 fluxgauss-mcp 的命令行参数。
weight: 20
---

两个引擎接受相同的参数；Rust 二进制基于 `clap` 实现，与 Python 的 `argparse` 接口保持一致。

## Python 引擎 {#python}

入口：`python3 converter/flux_gauss.py`（或安装后的 `fluxgauss` 脚本 / `fluxgauss-py` 二进制）。

| 参数 | 说明 |
|------|------|
| `-c`, `--config FILE` | YAML 配置文件路径。 |
| `-o`, `--output DIR` | 输出目录。 |
| `-s`, `--sources SQL...` | 一次性模式：SQL 源文件列表（无需配置文件）。 |
| `--full` | 强制全量重新生成（忽略缓存）。 |
| `--resume` | 从断点续做，跳过已生成的包。 |
| `--skip-validate` | 跳过 SQL 语法校验。 |
| `--encoding ENC` | 生成源码的编码格式（默认 UTF-8）。 |
| `--report FILE` | 指定转换报告输出路径。 |
| `--debug` | 调试模式：在生成的 Java/XML 中注入 SQL 源码行号注释。 |
| `-v`, `--version` | 显示版本信息。 |
| `--mcp` | 以 MCP 服务器模式启动（stdio 协议）。 |
| `-h`, `--help` | 显示帮助。 |

## Rust 引擎 {#rust}

入口：`cargo run --bin fluxgauss -- ...`（`crates/fluxgauss` 中的 `fluxgauss` 包）。

clap 参数与 Python 引擎一致：`-c/--config`、`-o/--output`、`-s/--sources`（一个或多个）、`--full`、`--resume`、`--report`、`--skip-validate`、`--encoding`（默认 `utf-8`）、`--debug`、`--mcp`。

## MCP 服务器 {#mcp-bin}

`fluxgauss-mcp`（`crates/fluxgauss-mcp` 中的 `fluxgauss-mcp` 包，二进制 `fluxgauss-mcp`）是基于 `rmcp`、经 stdio 传输的独立 MCP 服务器，详见 [MCP 服务器](mcp/)。
