---
title: Configuration
description: The fluxgauss.yaml schema — sources, output, packages, integration tests, logger, and database settings.
weight: 30
---

Both engines read the same YAML file. Minimal example:

```yaml
output_dir: ./dest
base_package: com.example.demo

sources:
  - demo-project/sql/pkg_order.sql
  - demo-project/sql/pkg_product.sql
```

## Top-level keys {#top-level}

| Key | Description |
|-----|-------------|
| `output_dir` | Destination directory for the generated Maven project (default `./dest`). |
| `base_package` | Root Java package, e.g. `com.example.demo`. |
| `sources` | List of PL/pgSQL source files to convert. |
| `java_packages` | Optional: map individual SQL files (or groups of sources) to different Java packages. |
| `integration_test` | Optional block enabling generated integration tests (see below). |
| `logger` | Logging facade for generated code: `slf4j` (default), `log4j2`, `commons-logging`, `jul`, or a custom dict. |
| `database` | Optional block that emits an `application.yml` with JDBC settings. |

## Integration tests {#integration-test}

```yaml
integration_test:
  enabled: true
  mode: remote            # remote connects to a real database
  url: jdbc:postgresql://localhost:5432/postgres
  username: gaussdb
  password: secret
```

When enabled, the converter emits `itest/` classes with an `AbstractIntegrationTest` base class and `itest-schema.sql` fixtures. Remote mode needs a reachable database; Docker + Testcontainers is the documented alternative for local verification.

## Database block {#database}

```yaml
database:
  url: jdbc:postgresql://localhost:5432/postgres
  username: gaussdb
  password: secret
```

Generates `application.yml` for the Spring Boot skeleton.

## Per-package mapping {#java-packages}

```yaml
java_packages:
  - package: com.example.order
    sources:
      - demo-project/sql/pkg_order.sql
```

Files not covered by `java_packages` fall back to `base_package`.

## Incremental behavior {#incremental}

Config-file mode writes a cache under `<output_dir>/.fluxgauss/` (`manifest.json` plus per-file AST JSONs). Only changed SQL files are re-parsed; cross-package callers are re-generated when a callee changes. `--resume` skips packages recorded in `generation-checkpoint.json`; `--full` bypasses the cache entirely. Delete `dest/.fluxgauss` to clear the cache.

## Demo configs {#demo}

`demo-project/` ships three example configs: `fluxgauss_py.yaml` (Python engine), `fluxgauss_ru.yaml` (Rust engine), and `fluxgauss_tu.yaml` (small test-unit corpus), writing to `dest_py/`, `dest_ru/`, and `dest_tu/` respectively.
