---
title: Contributing
description: Repo layout, test gates, and conventions for the Python and Rust engines.
weight: 60
---

See [CONTRIBUTING.md](https://github.com/c2j/flux-gauss/blob/main/CONTRIBUTING.md) for the full process. Highlights:

## Layout {#layout}

| Path | Contents |
|------|----------|
| `converter/flux_gauss.py` | Python converter (~17k lines, single module). |
| `crates/fluxgauss/` | Rust converter engine. |
| `crates/fluxgauss-mcp/` | MCP server (`fluxgauss-mcp`, tools `validate_sql` / `convert_sql`). |
| `demo-project/` | Example YAML configs + SQL corpus. |
| `tests/` | pytest suite, including golden regress fixtures. |
| `dest_py/`, `dest_ru/`, `dest_tu/` | Generated demo outputs (gitignored). |

## Test gates {#tests}

- Python side: `ruff` (config in `ruff.toml`), `mypy` (`mypy.ini`), `pytest` (`pyproject.toml`). Markers include `demo_migration` (slow end-to-end guard) and `parity` (cross-engine Python/Rust parity).
- Rust side: `cargo fmt`, `cargo clippy`, `cargo test`.
- The authoritative gate for generation changes is `pytest tests/regress/test_demo_migration.py -m demo_migration`, which runs the full 41-file demo migration through convert → `mvn compile` → `mvn test`.

## Conventions {#conventions}

- Never hardcode table column names in the converter — columns are resolved dynamically from the schema cache (`TYPE_OVERRIDES` / `_lookup_table_columns()` / `parse_table_ddl()`).
- SQL comments (`leading_comments`, `inline_comments`) must be preserved into generated Java.
- Both engines share `fluxgauss.yaml`; keep flag and config parity when changing either side.
- Python requires 3.10+ (PEP 604 syntax at module level).
