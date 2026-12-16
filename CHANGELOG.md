# Changelog

## [0.6.35] - 2026-12-16

### Fixed
- issue #192 (both engines, PR #193) — PL variables without `DEFAULT` initialize to NULL; zero-row `SELECT ... INTO` / `EXECUTE IMMEDIATE ... INTO` null their targets (row-map extraction via null-preserving `_toX` helpers); explicit `DEFAULT NULL` no longer folds to type-zero; SQL three-value logic preserved: arithmetic/AND/OR/NOT propagate NULL in value contexts (`_and3`/`_or3`/`_not3`), UNKNOWN folds to false only at condition boundaries; `Boolean.TRUE.equals` guards for boolean conditions; `CHR` lowers to `_chr` and `SUBSTR`/`SUBSTRB`/`INSTR` string args coerce via `_toInteger` (no illegal `(char)`/`(int)(long)` unboxing of nullable ternaries); named `RAISE` carries `plName` on `BusinessException`; >=2 named `WHEN` handlers emit a single catch with if/else-if dispatch (fixes duplicate-catch compile errors); zero-row `IS NULL THEN RAISE` repro fixture + generated `assertThrows` oracle tests; `test_parity` fixture added; py-side NULL-semantics alignment tracked in issue #194

## [0.6.34] - 2026-12-07

### Fixed
- issue #156–#159 (both engines) — four silent-semantics-loss families removed from `pg → Java` conversion: `SELECT … INTO` now emits a typed coercion (`_toBigDecimal`/`_toLong`/`String.valueOf`) instead of dropping the row, `RAISE` rethrows with the original `SQLERRM` instead of a synthesized message, `NULL` operands propagate through arithmetic instead of folding to `0`, and `COMMIT`/`ROLLBACK` split the generated method into explicit transaction segments that respect `break <label>`
- issue #161/#162 (Python + Rust) — `return null` stub family eliminated: unresolved branches now abort at runtime (`throw`-at-runtime default) or fail closed at conversion time, with disk/report consistency and a true fail-fast abort policy instead of a silent `return null`
- issue #165/#169 rounds 4–8 (both engines) — GOTO recovery: targets that sit at a loop head re-enter via labeled `continue` (no longer terminate the cursor loop); `EXECUTE`/`EXECUTE IMMEDIATE` denominato/grade accounting, `SUBSTRB` overflow, `LENGTHB` NULL handling, DST-safe `DATE - DATE`, `IN`-side `BigDecimal` coercion, real `RAISE` scan, `TXN-SEMANTIC` markers, and `_toBigDecimal` restore
- issue #169 round 12 + #174 (Python) — `EXECUTE … INTO` result write-back, concat condition-fragment fidelity, package state variables inside loop records, and REPLACE modelling restricted to `:token` form so composite `REPLACE` (`'xmlforest(:element_name)'`) no longer swallows a shared template's `SELECT` list
- issue #169 B3/B5 (Python) — runtime dynamic-SQL execution channel: `_execDynamicValue` / `_execDynamicUpdate` / `_rewriteDynamicBinds` rewrite `:N` (by index) and `:name` (by occurrence) to JDBC `?`, honouring string literals, comments and `::` casts; `JdbcTemplate` is injected on demand and `CALL` goes through `CallableStatement`. `[DYNAMIC-SQL-NO-CHANNEL]` sites drop from 5 to 0 on the 567-fragment corpus; discarded mapper return values drop from 28 to 3, each annotated `[B5-INTENTIONAL-DISCARD]`
- issue #171 (both engines) — `OUT`-in-`USING` now goes through a faithful `CallableStatement` channel, rebuilt SQL identifiers keep keyword suffixes, and the transaction scaffold gained a second-rollback guard
- issue #174/#180/#181/#182 (Python) — mapper statements no longer emit an empty `SELECT` list, `RETURNING … INTO` is stripped and the expression aliased (`RETURNING (-1) * t.group_id AS expr0`) so the service writes the returned row back, comment swallowing no longer hides dynamic SQL, and quoted `:bind` occurrences are preserved
- issue #176/#177 (both engines) — strict/DG integration tests fail closed uniformly: rollback-only paths, `OUT` write-back, recursive functions and transaction segmentation (`break <label>`) are gated instead of reporting a false pass
- issue #166/#167 (Rust) — Oracle `CREATE FUNCTION` bodies are mechanically migrated to openGauss (`FUNCTION_DEPLOYMENT_GAP` framework), `EXECUTE IMMEDIATE` inside function bodies lowers to plpgsql `EXECUTE`, and the 16 verify16 seeds are re-graded (7 `MIGRATED`, the rest `partial` / `NOT_MIGRATED` with per-seed unblock conditions)
- issue #152 (Python) — `Map.get()` assigned to `String` keeps `NULL` semantics (no more `"null"` literal), predicate-fragment placeholder aliases are reused, collection elements get null guards, and `GET DIAGNOSTICS ROW_COUNT` declares `_sqlRowCount`
- issue #145/#147/#148/#149/#151 (Rust) — external-review blockers: overload disambiguation, `XML`/`@Lazy` handling, `GOTO`/`MERGE`/`TRUNCATE`/`%ROWTYPE` coverage, `TOBEFIX` degrade instead of a phantom `this.*` call, post-analyze closure validation with file-level fallback re-conversion, and `compile_breaking` grading for missing callees
- issue #153 — `sql_function_dependency` grading for mapper SQL (fail closed on deployment gaps), `itest` fixture/schema drift guard, `--allow-unresolved` now hard-fails, and conversion-report "effective oracle" accounting distinguishes gated methods from converted ones

### Added
- `scripts/dual_engine_diff.sh` ratchet is now file-based (`.dual-diff-baseline`, currently 1779 lines) with a dedicated CI job and comment-level attribution required for any increase
- regression corpus grown to 24 `issue_144_*` fixtures plus per-issue fixtures for #166/#169/#174/#180, each with Python goldens; Rust goldens are regenerated only where the Rust engine has an equivalent capability, otherwise the fixture is marked `KNOWN_BROKEN` (py-only) rather than shipping a fabricated golden
- bilingual documentation site (Oink, offline bundle) and a reproducible review-environment guide for the openGauss integration container

### Performance
- analyze/generate regex compilation is precompiled and cached, fixing the multi-minute hang on the 16-package / 567-fragment corpus

## [0.6.33] - 2026-12-01

### Fixed
- issue #144 OUT/IN OUT carrier matrix (both engines) — the decision of where an OUT argument is read, written back, or promoted is now explicit at every call-site shape: statement-level `CALL`, expression-position calls (with pre/post write-back), `PERFORM`, and `return`/`throw` positions evaluate the callee result before writing the carrier; `IN OUT` mode normalizes to `INOUT` and the entry carrier no longer clears the incoming argument; cross-type `OUT`/`INOUT` carriers are seeded from the argument's semantics instead of a blank default; promoted collection carriers unwrap before a parameterized `.get(key)` read and before the skip path
- issue #144 NULL semantics — SQL three-valued logic at value and predicate positions: `=` / `<>` fold to UNKNOWN (→ `null` in value context, no branch taken in `IF`) with boxed-numeric strict equality, and numeric comparisons route through `BigDecimal.compareTo` instead of `Objects.equals`; arithmetic and `ROUND` now propagate NULL rather than substituting `requireNonNullElse(…, 0)`; `_toX` helpers are static with nullable returns, and their consumption points are classified (null guard vs. propagation) at unboxing sites so `mvn test` no longer regresses
- issue #144 real-corpus compile convergence (verify16: 16 procedure roots, 567 extracted fragments, both engines) — call-site reconciliation, nested-dead-code pruning, missing-return tail handling, `Object` numeric coercion, comparison/argument casts, parenthesized compound RHS casts, `WHILE`-condition date/number arithmetic, `char` literals resolved by code point in `_toX`, collection local carriers initialized empty rather than `null`, scalar `RECORD` field reads typed, and same-file multi-package inputs merged into one `Service` with cross-package calls rendered as `this.f(...)`
- issue #144 extraction and binding — dedup keys in `merge_package_info` / extraction use the full overload signature (not the bare name), `@Param` names dedupe on the exact name, named-cursor `FOR` loop variables register as `Map`, SQL literals are masked before fragment filtering, and dynamic SQL record fields emit `#{root_field}` + `root.get(...)` placeholders
- issue #143 — full review-feedback fix set (records / sublink / xml repro fixtures added)
- demo integration tests — itest fixture and schema generation converged so the L0 demo gate runs from generated output alone

### Added
- `scripts/dual_engine_diff.sh` cross-engine divergence harness, wired as a budgeted CI job (known divergences counted, `ENGINE_FAIL` and `file_set` deltas now affect the exit code); budget currently raised 700 → 750 → 800 → 1400 while the #144 NULL/3VL and seeding-semantics changes are ported engine-to-engine — it is expected to fall back once Rust and Python converge
- 24 regression fixtures under `tests/regress/fixtures/issue_144_*.sql` (plus 3 for `issue_143`) with synced `ru` goldens, and `tests/regress/test_compile_gate.py` (generated-project `mvn compile` gate that no longer silently skips in CI)

### Known issues
- Python engine: GOTO-derived state machines exit on the first pass (`SplitTradeStep3ShService.prcTrdHzByfund` and 3 more, 2 of them business roots) — tracked in #146, which also records that the same root cause is present in the Rust output (entry SELECTs still fire there)
- Both engines: generated integration tests carry zero executable assertions and skip the non-terminating-loop cases (`#150` Python / `#148` Rust); silent semantic degradation is tracked separately (`#152` Python / `#149` Rust), along with `#147` / `#151` for Rust config and closure gaps

## [0.6.32] - 2026-11-26

### Fixed
- issue #136 batch-4 — remaining real-corpus compile residuals (four javac orders now 0 diagnostics on the issue-136 repro suite and the delivery corpus): emission-time import completeness backstop (`Map`/`List` etc. used without imports), refcursor OUT call-site arguments positionally skipped with the promoted signature, cross-package wrapper generics conversion (`AtomicReference<Long>` ↔ `<String>` via typed deref/re-wrap), defensive TOBEFIX degrade for unresolvable dotted refs / null receivers / `Object` receivers (package-qualified shared vars keep the getOrDefault path)
- issue #136 NULL semantics — SQL three-valued logic: `= NULL` / `!= NULL` / `<> NULL` / ordering-vs-NULL fold to `false` (UNKNOWN — IF does not run) for every operand type; NUMBER params participating in NULL semantics keep boxed `Long` signatures so callers can pass NULL and `NVL(p, d)` keeps its real null branch; DEFAULT-NULL generated test fixtures exercise the null path
- issue #136 — generated project determinism: cursor-decl emission order is now deterministic (two-round generation byte-identical); relative YAML `sources` resolve against the YAML file's directory with process-CWD fallback, and missing/empty sources exit non-zero instead of emitting a silent skeleton

## [0.6.31] - 2026-11-25

### Fixed
- Schema-qualified package names (`REPRO.PKG_X` form): `CREATE PACKAGE`/`CREATE PACKAGE BODY` with `END schema.pkg;` terminators were silently parsed as 0 packages — the converter exited 0 and emitted only skeleton output. Upgraded the bundled ogsql-parser to v0.11.1 (upstream fix in ogsql-parser PR #344) so schema-qualified `END` is recognized; the 0-package extraction WARNING added in 0.6.30 is retained as a guard.
- Affects 0.6.28–0.6.30: inputs using schema-qualified package names produced empty output with a successful exit code — upgrade recommended for schema-qualified package users.

## [0.6.30] - 2026-11-25

### Fixed
- issue #136 — seven root-cause clusters behind `mvn compile` failures in generated projects (all 8 repro cases now compile):
  - **A/G (call arity)**: cross-package and same-package calls pad missing args by the callee's declared parameter types (`DEFAULT NULL` stays boxed `null`, primitives get `0L`/`0`/`false`, `DEFAULT ''` → `""`) instead of unconditional `null`; relaxed-arity fallback resolves the smallest signature ≥ call-site arity; `this.<fn>` self-call return types feed BigDecimal coercion (`BigDecimal.valueOf(Long)` not a blind cast)
  - **C (cross-package OUT)**: `process_procedure_call` selects the overload whose arity best fits the call site (exact → smallest ≥ → widest) and unwraps the caller's own OUT `AtomicReference` before coercing into IN slots
  - **B-OUT (refcursor)**: residual references to a refcursor OUT param promoted to a `List` return degrade to a comment/`null` instead of `.set()` on a removed variable
  - **F (mapper binds)**: `@Param` bind names deduped across proc params, extra params, local-var refs and package-var refs — no more duplicate `@Param("n")`
  - **D (coercion matrix)**: String-returning calls assigned to numeric targets parse via `Long/Integer/Double.parseX(String.valueOf(..))` instead of an illegal `(Number)` cast; numeric literal args into `String` params emit `String.valueOf(..)`
  - **E (collections)**: `TYPE ... IS TABLE OF` constructors emit `new java.util.ArrayList<elem>()`; numeric-range FOR bounds coerce record/Map `Object` reads through null-safe `Optional...orElse(0L)` and suffix `L` for boxed `Long` counters
  - **B-XMLDOM / builtin packages**: `DBE_XMLDOM.*`, `DBMS_*`, `UTL_*` etc. are checked before the self-call `ends_with` match, so unresolved builtin calls degrade to compilable `/* TOBEFIX */ null` instead of phantom `this.*` calls
  - **Silent drop**: inputs that parse into statements but extract 0 packages/0 procedures now emit a WARNING in the conversion report (root cause: ogsql-parser rejects schema-qualified `END schema.pkg;` — upstream fix in ogsql-parser PR #344)
- Affects output generated by 0.6.28/0.6.29 wherever the above patterns appear — upgrade recommended if generated projects fail `mvn compile`.

## [0.6.29] - 2026-11-25

### Fixed
- `sanitize_java_line` template defect: each `String.valueOf(null)` rewrite net-added one `)` (regex group `$2` captured the closing paren AND the template appended a literal `)`), breaking paren balance inside nested calls → generated Java failed `mvn compile` with `';' expected`/`')' expected` while the converter exited 0 (#134, introduced in 0.6.28). Affects 0.6.28 output wherever NULL literals appear inside nested `String.valueOf(...)`/function-call arguments — upgrade to 0.6.29 if generated projects fail compilation for no obvious reason.

## [0.6.28] - 2026-11-24

### Added
- `composite_type_shims` config: declare shim record types (`sql_type` / `representation` / `fields`) so map_object-style composites lower to typed parallel `List` fields — constructor seeding, `f || x` append, `'{}'` reset (AST-detected, incl. `::cast`), 1-based subscripts, `array_position`/`array_length` Optional semantics; shim `T[]` fields resolve element-wise (`integer[]` → `List<Integer>`); generated tests seed populated map fixtures for shim OUT params

### Fixed
- Control-flow defect cluster moved up from delivery postprocess (#132): precise fallthrough analysis (structured brace matching, if-chain/try-catch/loop-exit), dead code commented as a unit (no orphan catch/brace), illegal `&& (null)` boolean operands degrade to `false`, nested range-for reuses outer counter (save/restore)
- Review fixes (#132/#133): fallthrough scan boundary (last line eligible), literal-true loop detection (no substring match; enhanced `for (x : xs)` is finite), Optional-producing operands (`array_position`/`array_length`) unwrap in arithmetic/comparison/coercion (`Number::longValue`/`intValue`, NULL preserved for boxed targets), `'{}'` concat operand is a no-op not a reset, shim array element types preserved, `IS [NOT] NULL` sentinel params keep boxed signatures (`in_param_signature_type` shared by service signature, IsNull folding, test matchers)
- Literal/cast cluster: `String.valueOf((Object) null)` at emission (`//` lines excluded), `AtomicReference<Long>.set()` int literals get `L` suffix, `(Number)` cast operand parenthesized

## [0.6.27] - 2026-08-27

### Fixed
- R3 migration fixes — INSTR/CASE/EXCEPTION/SUBSTR/RETURN-type/BigDecimal-init (#60–#64, #65)
- Resolve 13 root causes of Java compilation errors in Rust engine exam output (188→57 errors) (#66)
- Prevent debug stderr prints from corrupting progress bar display (#67)
- Resolve 20+ compilation and runtime errors in generated Java code (#68)
- Merge same-schema packages, resolve cross-calls, String→numeric coercion, orphaned try (#70, #71, #72, #75, #76)

### Added
- 回归验证守护体系 — L0 framework + 7 bug fixes + integration tests all green (#69)

## [0.6.26] - 2026-07-26

### Fixed
- Normalize CRLF/CR line endings to LF in SQL file reading (#59)

## [0.6.25] - 2026-07-26

### Changed
- Update Python test references; make Rust compile non-blocking
- Rename regression fixture to match SQL package name
- CI: remove tar.gz from release, move tests to ci.yml

## [0.6.24] - 2026-07-26

### Fixed
- Empty string `''` → NUMBER emits null instead of `Long.parseLong("")` (#57)
- Nested exception_block handling in Rust GOTO Block handlers (#54)
- Swap ELSIF/ELSE ordering for GOTO Pattern D (#44)
- Ambiguous overloaded mapper method references in generated tests (#55)

### Changed
- Rust: format generated Java/XML code with proper indentation (#53)

## [0.6.23] - 2026-07-26

### Changed
- CI: auto-regenerate golden files in CI environment; env mapping for REGEN_RUST_GOLDEN; fix Rust regress test

## [0.6.21] - 2026-07-26

### Fixed
- Nested Block.exception_block, ThreadLocal, duplicate mappers (#52)

## [0.6.20] - 2026-07-25

### Fixed
- CI golden file fragility

## [0.6.19] - 2026-07-25

### Fixed
- Pre-existing test failures

## [0.6.18] - 2026-07-25

### Changed
- Separate CI from release; add test gates to release; update golden files; fix Rust test

## [0.6.17] - 2026-07-25

### Fixed
- Preserve IF conditions in dynamic SQL build lines (#44)
- Merge multi-WHEN exception handlers into single catch block (#45)
- Remove redundant `(int)` cast from ascii template (#46)
- Remove aggressive id/no/seq→Long column-name heuristic (#47, #49)
- Add String→Long coercion before BinaryOp early-return (#48)
- Resolve issues #35, #37, #38, #39, #40 (both Python & Rust engines)

### Added
- Dual-engine regression guard framework

### Changed
- Project cleanup, tooling, and structure improvements
- CI: restore version extraction from root Cargo.toml, fix MCP type mismatch

## [0.6.16] - 2026-07-16

### Changed
- Replace hardcoded `VERSION` constant with `env!("CARGO_PKG_VERSION")` in Rust CLI
- Workspace Cargo.toml: hoist shared dependencies and package metadata
- Remove unused `rayon` dependency (parallelism not yet implemented)

### Removed
- Dead `benches/parse_benchmark.rs` (empty stub)
- Empty placeholder files under `statements/` (unfinished refactor)
- Root-level garbage files: `SQL`, `.DS_Store`, empty `lib/`

### Security
- Demo YAML configs: replace hardcoded passwords with `${DB_PASSWORD}` env var

### Added
- MIT LICENSE
- `CONTRIBUTING.md`
- `rustfmt.toml`, `ruff.toml`, `mypy.ini` configs
- `.sisyphus/` added to `.gitignore`

## [0.6.15] - 2026-07-12

### Added
- MCP server mode (`--mcp`) for Python and Rust engines
- `fluxgauss-mcp` crate for Rust MCP server
- Multi-encoding support (`--encoding` flag and YAML config)

### Changed
- Conversion report now auto-generated in Markdown format
- Incremental build: SHA-256 content caching with transitive dependency tracking

## [0.6.14] - 2026-06-20

### Added
- PyInstaller packaging for standalone binary distribution
- Debug mode (`--debug`) for SQL source line tracing
- Integration test generation with Testcontainers support

### Changed
- Improved dynamic SQL → MyBatis XML conversion
- Enhanced GOTO statement conversion

## [0.6.13] - 2026-06-04

### Added
- Dynamic SQL → MyBatis Dynamic XML tags (`<if>`, `<where>`, `<set>`)
- 110+ built-in SQL function mappings
- Cross-package dependency auto-resolution

### Changed
- Python engine: expanded from ~8500 to ~15000 lines
- Rust engine: improved feature parity with Python engine

## [0.5.0] - 2026-05-01

### Added
- Initial Rust engine implementation
- DML statement extraction and analysis
- Spring Boot project generation (Service, Mapper, XML, Test)
- Support for 20+ PL/pgSQL statement types
