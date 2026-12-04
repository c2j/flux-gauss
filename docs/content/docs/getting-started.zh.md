---
title: 快速开始
description: 安装 FluxGauss、编写 fluxgauss.yaml、运行首次转换并编译生成的项目。
weight: 10
---

## 前置条件 {#prerequisites}

- Python 引擎需要 Python 3.10+（`pyproject.toml` 中 `requires-python = ">=3.10"`）。
- Rust 引擎需要 Rust 工具链（`cargo build --release --workspace`）。
- 编译和测试生成项目需要 Java 17+ 与 Maven。
- 仅 Python 引擎需要外部 `ogsql` 解析器二进制——通过 `OGSQL_BIN` 环境变量、`PATH` 或仓库内回退路径解析，可从 [ogsql-parser](https://github.com/c2j/ogsql-parser) 构建。Rust 引擎通过 git 依赖自动引入 `ogsql-parser`。

## 安装 {#install}

从源码运行：

```bash
git clone https://github.com/c2j/flux-gauss.git
cd flux-gauss
```

或安装 Python 包（`pyproject.toml` 中版本为 `0.6.24`）：

```bash
pip install -e .        # 安装 `fluxgauss` 命令行脚本
```

不想配置 Python/Rust 环境的平台可从 GitHub Releases 下载名为 `fluxgauss-py` 的独立二进制。

## 编写配置 {#config}

在仓库根目录创建 `fluxgauss.yaml`（可参考 `demo-project/fluxgauss_py.yaml`）：

```yaml
output_dir: ./dest
base_package: com.example.demo

sources:
  - demo-project/sql/pkg_order.sql
  - demo-project/sql/pkg_product.sql
```

## 执行转换 {#convert}

Python 引擎：

```bash
python3 converter/flux_gauss.py -c fluxgauss.yaml
```

Rust 引擎：

```bash
cargo run --bin fluxgauss -- --config fluxgauss.yaml
```

独立二进制：

```bash
./fluxgauss-py -c fluxgauss.yaml
```

配置文件模式会在 `dest/.fluxgauss/` 下缓存解析结果（manifest + AST JSON），未变更的 SQL 文件不会重复解析。常用参数：`--full` 强制全量重新生成，`--resume` 从断点续做，`--report FILE` 指定报告输出路径。

## 验证输出 {#verify}

```bash
cd dest
mvn compile    # 编译检查
mvn test       # 运行生成的 Mockito 单元测试
```

每个 SQL 包生成 `{Name}Service.java`、`{Name}Mapper.java`、`{Name}Mapper.xml` 和 `{Name}ServiceTest.java`；`CREATE TABLE` DDL 还会为每张表额外生成一个 entity POJO。

## 下一步 {#next}

- [CLI 参考](cli-reference/) — 两个引擎的全部参数。
- [配置说明](configuration/) — `fluxgauss.yaml` 完整格式。
- [MCP 服务器](mcp/) — 让 AI 客户端调用 `validate_sql` / `convert_sql`。
