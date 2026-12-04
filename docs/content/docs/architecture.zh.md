---
title: 架构
description: FluxGauss 如何用 ogsql-parser 解析 PL/pgSQL 并生成 Spring Boot + MyBatis 项目。
weight: 40
---

## 流水线 {#pipeline}

```
SQL 文件
  |
  v
ogsql-parser (Rust 二进制 / crate)  -->  JSON AST
  |
  v
FluxGauss 引擎 (Python / Rust)
  |
  v
Spring Boot + MyBatis 项目
  ├── {Name}Service.java        -- 业务逻辑
  ├── {Name}Mapper.java         -- Mapper 接口
  ├── {Name}Mapper.xml          -- MyBatis SQL 映射
  └── {Name}ServiceTest.java    -- 单元测试
```

## 解析阶段 {#parse}

- **Python 引擎** 调用外部 `ogsql` 二进制（按 `OGSQL_BIN` → `PATH` → 仓库内回退路径顺序解析），处理其输出的 JSON AST。
- **Rust 引擎** 通过 workspace `Cargo.toml` 中按 tag 固定的 git 依赖直接链接 `ogsql-parser`。

## 抽取与分析 {#analysis}

Python 转换器（`converter/flux_gauss.py`，约 1.7 万行的单文件模块）依次执行：

1. `parse_sql_file()` — 运行 ogsql 并读取原始 AST dict。
2. `extract_procedures()` — 收集 `ProcedureInfo` 以及包变量、自定义类型；`extract_non_procedure_statements()` 记录被跳过的 DDL/授权语句。
3. `extract_comments()` + `_map_comments_to_procedures()` — 挂接过程前与过程内的 SQL 注释，使其保留到 Java 代码。
4. `analyze_procedure()` — 抽取 DML 语句、跨服务调用与游标跟踪信息。
5. `generate_project()` — 写出 Java/XML 骨架与各包文件。
6. `write_conversion_report()` — 在 `dest/.fluxgauss/reports/` 下输出 Markdown 格式的 SQL-to-Java 映射报告。

## 生成阶段 {#generation}

- 每个 SQL 包生成四个文件：`{Name}Service.java`、`{Name}Mapper.java`、`{Name}Mapper.xml`、`{Name}ServiceTest.java`。
- `CREATE TABLE` DDL 还会在 `entity/` 下为每张表生成一个 POJO。
- 骨架文件（`pom.xml`、`application.yml`、应用类、`BusinessException.java`）仅在不存在时写入。
- 设置 `integration_test.enabled` 时，集成测试输出到 `src/test/java/.../itest/`。
- 生成代码中注入源码溯源注释（`// Source: file.sql:line-range`）。

## 双引擎对比 {#dual-engines}

| 维度 | Python 引擎 | Rust 引擎 |
|------|------------|-----------|
| 入口 | `converter/flux_gauss.py` | `crates/fluxgauss` |
| 配置 | YAML | 相同 YAML |
| 增量构建 | SHA-256 缓存 + 依赖追踪 | 相同 |
| 并行 | 单线程 | Rayon 多线程 |
| 解析器 | 外部 `ogsql` 二进制 | `ogsql-parser` git 依赖 |

## 特性映射要点 {#features}

- `PROCEDURE` / `FUNCTION` → Service 方法（FUNCTION 带返回值）。
- `IN` / `OUT` / `IN OUT` 参数 → 方法参数 / `AtomicReference<T>`。
- DML → MyBatis Mapper 方法 + XML；动态 SQL（`EXECUTE IMMEDIATE`）→ 参数化 Mapper 调用 + `<if>`/`<where>`/`<set>` 标签。
- `IF`/`ELSIF`/`ELSE`、`FOR ... IN SELECT`、`WHILE`、游标、`EXCEPTION` → 结构化 Java。
- 跨包调用 → Service 注入；`PRAGMA AUTONOMOUS_TRANSACTION` → `@Transactional(propagation = REQUIRES_NEW)`。
- 110+ 内置 SQL 函数映射（字符串、数学、日期、空值、类型转换、三角/编码/JSON）。

完整特性表见仓库 [README](https://github.com/c2j/flux-gauss#支持的-plpgsql-特性)。
