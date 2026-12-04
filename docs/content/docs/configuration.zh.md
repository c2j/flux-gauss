---
title: 配置说明
description: fluxgauss.yaml 格式——sources、output、包映射、集成测试、日志与数据库配置。
weight: 30
---

两个引擎读取同一 YAML 文件。最小示例：

```yaml
output_dir: ./dest
base_package: com.example.demo

sources:
  - demo-project/sql/pkg_order.sql
  - demo-project/sql/pkg_product.sql
```

## 顶层字段 {#top-level}

| 字段 | 说明 |
|------|------|
| `output_dir` | 生成的 Maven 项目输出目录（默认 `./dest`）。 |
| `base_package` | 根 Java 包名，如 `com.example.demo`。 |
| `sources` | 待转换的 PL/pgSQL 源文件列表。 |
| `java_packages` | 可选：把指定 SQL 文件（或一组 sources）映射到不同的 Java 包。 |
| `integration_test` | 可选块，开启集成测试生成（见下）。 |
| `logger` | 生成代码的日志门面：`slf4j`（默认）、`log4j2`、`commons-logging`、`jul` 或自定义 dict。 |
| `database` | 可选块，生成带 JDBC 配置的 `application.yml`。 |

## 集成测试 {#integration-test}

```yaml
integration_test:
  enabled: true
  mode: remote            # remote 连接真实数据库
  url: jdbc:postgresql://localhost:5432/postgres
  username: gaussdb
  password: secret
```

启用后会生成 `itest/` 测试类，包含 `AbstractIntegrationTest` 基类和 `itest-schema.sql` 夹具。remote 模式需要可达的数据库；本地验证也可使用 Docker + Testcontainers。

## 数据库配置块 {#database}

```yaml
database:
  url: jdbc:postgresql://localhost:5432/postgres
  username: gaussdb
  password: secret
```

用于生成 Spring Boot 骨架的 `application.yml`。

## 按包映射 {#java-packages}

```yaml
java_packages:
  - package: com.example.order
    sources:
      - demo-project/sql/pkg_order.sql
```

未被 `java_packages` 覆盖的文件回落到 `base_package`。

## 增量构建 {#incremental}

配置文件模式在 `<output_dir>/.fluxgauss/` 下写入缓存（`manifest.json` 和逐文件 AST JSON）。只有变更的 SQL 文件会重新解析；被调用方变更时，跨包调用方也会重新生成。`--resume` 跳过 `generation-checkpoint.json` 中已记录的包；`--full` 完全绕过缓存。删除 `dest/.fluxgauss` 可清空缓存。

## 示例配置 {#demo}

`demo-project/` 提供三份示例配置：`fluxgauss_py.yaml`（Python 引擎）、`fluxgauss_ru.yaml`（Rust 引擎）、`fluxgauss_tu.yaml`（小规模测试集），分别输出到 `dest_py/`、`dest_ru/`、`dest_tu/`。
