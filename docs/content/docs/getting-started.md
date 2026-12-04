---
title: Get started
description: Install FluxGauss, write fluxgauss.yaml, run your first conversion, and compile the output.
weight: 10
---

## Prerequisites {#prerequisites}

- Python 3.10+ for the Python engine (`requires-python = ">=3.10"` in `pyproject.toml`).
- A Rust toolchain for the Rust engine (`cargo build --release --workspace`).
- Java 17+ and Maven to compile and test the generated project.
- The `ogsql` parser binary for the Python engine only — resolved via the `OGSQL_BIN` environment variable, `PATH`, or repo-local fallback paths. Build it from [ogsql-parser](https://github.com/c2j/ogsql-parser). The Rust engine pulls `ogsql-parser` automatically as a git dependency.

## Install {#install}

Run from source:

```bash
git clone https://github.com/c2j/flux-gauss.git
cd flux-gauss
```

Or install the Python package (version `0.6.24` per `pyproject.toml`):

```bash
pip install -e .        # installs the `fluxgauss` console script
```

Release binaries named `fluxgauss-py` are attached to GitHub Releases for platforms that do not want a Python or Rust toolchain.

## Write a config {#config}

Create `fluxgauss.yaml` at the repo root (a worked example lives at `demo-project/fluxgauss_py.yaml`):

```yaml
output_dir: ./dest
base_package: com.example.demo

sources:
  - demo-project/sql/pkg_order.sql
  - demo-project/sql/pkg_product.sql
```

## Convert {#convert}

Python engine:

```bash
python3 converter/flux_gauss.py -c fluxgauss.yaml
```

Rust engine:

```bash
cargo run --bin fluxgauss -- --config fluxgauss.yaml
```

Standalone binary:

```bash
./fluxgauss-py -c fluxgauss.yaml
```

Config-file mode caches parse results under `dest/.fluxgauss/` (manifest + AST JSON) so unchanged SQL files are not re-parsed. Useful flags: `--full` regenerates everything, `--resume` skips packages already generated, `--report FILE` writes the Markdown conversion report elsewhere.

## Verify the output {#verify}

```bash
cd dest
mvn compile    # compile check
mvn test       # run the generated Mockito unit tests
```

Each SQL package produces `{Name}Service.java`, `{Name}Mapper.java`, `{Name}Mapper.xml`, and `{Name}ServiceTest.java`; `CREATE TABLE` DDL additionally emits one entity POJO per table.

## Next steps {#next}

- [CLI reference](cli-reference/) — every flag for both engines.
- [Configuration](configuration/) — the full `fluxgauss.yaml` schema.
- [MCP server](mcp/) — let an AI client call `validate_sql` / `convert_sql`.
