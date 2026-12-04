---
title: Architecture
description: How FluxGauss parses PL/pgSQL with ogsql-parser and generates a Spring Boot + MyBatis project.
weight: 40
---

## Pipeline {#pipeline}

```
SQL files
  |
  v
ogsql-parser (Rust binary / crate)  -->  JSON AST
  |
  v
FluxGauss engine (Python / Rust)
  |
  v
Spring Boot + MyBatis project
  ├── {Name}Service.java        -- business logic
  ├── {Name}Mapper.java         -- Mapper interface
  ├── {Name}Mapper.xml          -- MyBatis SQL mappings
  └── {Name}ServiceTest.java    -- unit tests
```

## Parse stage {#parse}

- **Python engine** shells out to the `ogsql` binary (resolved via `OGSQL_BIN`, then `PATH`, then repo-local fallbacks) and works on the emitted JSON AST.
- **Rust engine** links `ogsql-parser` as a git dependency pinned by tag in the workspace `Cargo.toml`.

## Extraction and analysis {#analysis}

The Python converter (`converter/flux_gauss.py`, a single ~17k-line module) then:

1. `parse_sql_file()` — runs ogsql and reads the raw AST dict.
2. `extract_procedures()` — collects `ProcedureInfo` records plus package variables and custom types; `extract_non_procedure_statements()` records skipped DDL/grants.
3. `extract_comments()` + `_map_comments_to_procedures()` — attaches leading and inline SQL comments so they survive into Java.
4. `analyze_procedure()` — extracts DML statements, service calls, and cursor tracking.
5. `generate_project()` — writes the Java/XML skeleton and per-package files.
6. `write_conversion_report()` — emits the Markdown SQL-to-Java mapping report under `dest/.fluxgauss/reports/`.

## Generation {#generation}

- Each SQL package produces four files: `{Name}Service.java`, `{Name}Mapper.java`, `{Name}Mapper.xml`, `{Name}ServiceTest.java`.
- `CREATE TABLE` DDL additionally generates one entity POJO per table under `entity/`.
- Skeleton files (`pom.xml`, `application.yml`, application class, `BusinessException.java`) are written only when missing.
- Integration tests land under `src/test/java/.../itest/` when `integration_test.enabled` is set.
- Source-tracing comments (`// Source: file.sql:line-range`) are injected into generated code.

## Dual engines {#dual-engines}

| Aspect | Python engine | Rust engine |
|--------|---------------|-------------|
| Entry | `converter/flux_gauss.py` | `crates/fluxgauss` |
| Config | YAML | Same YAML |
| Incremental build | SHA-256 cache + dependency tracking | Same |
| Parallelism | Single-threaded | Rayon multi-threaded |
| Parser | External `ogsql` binary | `ogsql-parser` git dependency |

## Feature mapping highlights {#features}

- `PROCEDURE` / `FUNCTION` → Service methods (functions return values).
- `IN` / `OUT` / `IN OUT` parameters → method parameters / `AtomicReference<T>`.
- DML → MyBatis Mapper methods + XML; dynamic SQL (`EXECUTE IMMEDIATE`) → parameterized Mapper calls plus `<if>`/`<where>`/`<set>` tags.
- `IF`/`ELSIF`/`ELSE`, `FOR ... IN SELECT`, `WHILE`, cursors, `EXCEPTION` → structured Java.
- Cross-package calls → Service injection; `PRAGMA AUTONOMOUS_TRANSACTION` → `@Transactional(propagation = REQUIRES_NEW)`.
- 110+ built-in SQL function mappings (string, math, date, null, cast, trig/encode/JSON).

The authoritative feature table lives in the repository [README](https://github.com/c2j/flux-gauss#支持的-plpgsql-特性).
