---
title: 贡献指南
description: 仓库结构、测试门禁与 Python / Rust 双引擎的贡献约定。
weight: 60
---

完整流程见 [CONTRIBUTING.md](https://github.com/c2j/flux-gauss/blob/main/CONTRIBUTING.md)。要点：

## 仓库结构 {#layout}

| 路径 | 内容 |
|------|------|
| `converter/flux_gauss.py` | Python 转换器（约 1.7 万行单文件模块）。 |
| `crates/fluxgauss/` | Rust 转换引擎。 |
| `crates/fluxgauss-mcp/` | MCP 服务器（`fluxgauss-mcp`，工具 `validate_sql` / `convert_sql`）。 |
| `demo-project/` | 示例 YAML 配置与 SQL 语料。 |
| `tests/` | pytest 测试集，含 golden 回归夹具。 |
| `dest_py/`、`dest_ru/`、`dest_tu/` | 生成的 demo 输出（已 gitignore）。 |

## 测试门禁 {#tests}

- Python 侧：`ruff`（配置在 `ruff.toml`）、`mypy`（`mypy.ini`）、`pytest`（`pyproject.toml`）。marker 包括 `demo_migration`（慢速端到端门禁）与 `parity`（Python/Rust 跨引擎一致性）。
- Rust 侧：`cargo fmt`、`cargo clippy`、`cargo test`。
- 生成逻辑改动的权威判据是 `pytest tests/regress/test_demo_migration.py -m demo_migration`——对 demo 全部 41 个 SQL 文件执行 convert → `mvn compile` → `mvn test` 全流程。

## 约定 {#conventions}

- 禁止在转换器中硬编码表列名——列信息必须通过 schema 缓存动态查询（`TYPE_OVERRIDES` / `_lookup_table_columns()` / `parse_table_ddl()`）。
- SQL 注释（`leading_comments`、`inline_comments`）必须保留到生成的 Java 代码。
- 两个引擎共享 `fluxgauss.yaml`；修改任一侧时注意保持参数与配置一致。
- Python 要求 3.10+（模块级使用 PEP 604 语法）。
