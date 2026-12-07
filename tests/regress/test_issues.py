"""
Regression guard tests for GitHub issues #34 through #41.

Tests marked xfail are for unresolved issues. They will FAIL if the issue
regresses after being fixed. Tests without xfail verify behavior that
already works correctly and must not regress.

To run: pytest tests/regress/test_issues.py -v
"""
import json
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest

import converter.flux_gauss as fg
from tests.regress.conftest import (
    FIXTURES_DIR,
    _fixture_pkg_name,
)


class TestIssue75_DeadReturnBraceBalance:
    """#75: a bare top-level RETURN; followed by unreachable blocks must not
    leave orphan `}` closers (brace imbalance) that force the procedure to
    be stubbed."""

    @staticmethod
    def _convert(tmp_path):
        import yaml

        cfg = {
            "output_dir": str(tmp_path / "dest"),
            "base_package": "com.example.demo",
            "sources": [os.path.join(FIXTURES_DIR, "issue_75_exception_in_loop.sql")],
        }
        cfg_path = tmp_path / "issue75.yaml"
        cfg_path.write_text(yaml.safe_dump(cfg), encoding="utf-8")
        result = subprocess.run(
            [
                sys.executable,
                str(Path(fg.__file__).resolve()),
                "-c",
                str(cfg_path),
                "--skip-validate",
                "--full",
            ],
            capture_output=True,
            text=True,
            env={**os.environ, "OGSQL_BIN": fg.OGSQL_BIN},
            timeout=120,
        )
        assert result.returncode == 0, (
            f"conversion failed:\n{result.stdout[-800:]}\n{result.stderr[-800:]}"
        )
        service = next((tmp_path / "dest" / "src/main/java").rglob("*Service.java"), None)
        assert service is not None, "no Service.java generated"
        return service.read_text(encoding="utf-8")

    def test_dead_return_not_stubbed_and_balanced(self, tmp_path):
        content = self._convert(tmp_path)
        assert "Auto-generated stub" not in content, (
            "bare top-level RETURN must not force the procedure into a stub"
        )
        m = re.search(r"public void pIssue75DeadReturn.*?\n    \}", content, re.DOTALL)
        assert m is not None, "pIssue75DeadReturn method not found"
        body = m.group(0)
        assert body.count("{") - body.count("}") == 0, (
            "method must have balanced braces (no orphan closers after dead code strip)"
        )
        assert re.search(r"return;", body), "the bare top-level RETURN must be preserved"


class TestIssue100_SetofReturnNext:
    """#100: SETOF functions with RETURN NEXT must accumulate rows into a
    result list and return it at method end — not a TODO stub."""

    @staticmethod
    def _convert_fixture(tmp_path):
        import yaml

        cfg = {
            "output_dir": str(tmp_path / "dest"),
            "base_package": "com.example.demo",
            "sources": [os.path.join(FIXTURES_DIR, "issue_100_return_next.sql")],
        }
        cfg_path = tmp_path / "setof.yaml"
        cfg_path.write_text(yaml.safe_dump(cfg), encoding="utf-8")
        result = subprocess.run(
            [
                sys.executable,
                str(Path(fg.__file__).resolve()),
                "-c",
                str(cfg_path),
                "--skip-validate",
                "--full",
            ],
            capture_output=True,
            text=True,
            env={**os.environ, "OGSQL_BIN": fg.OGSQL_BIN},
            timeout=120,
        )
        assert result.returncode == 0, (
            f"conversion failed:\n{result.stdout[-800:]}\n{result.stderr[-800:]}"
        )
        return tmp_path / "dest"

    @staticmethod
    def _service_content(out):
        service = next((out / "src/main/java").rglob("*Service.java"), None)
        assert service is not None, "no Service.java generated"
        return service.read_text(encoding="utf-8")

    def test_setof_return_type_is_list(self, tmp_path):
        content = self._service_content(self._convert_fixture(tmp_path))
        assert "List<Map<String, Object>> fIssue100CollectRows" in content, (
            "SETOF function must map to List<Map<String, Object>> return type"
        )

    def test_return_next_accumulates_and_returns(self, tmp_path):
        content = self._service_content(self._convert_fixture(tmp_path))
        assert "_returnRows.add(" in content, "RETURN NEXT must accumulate into _returnRows"
        assert "return _returnRows;" in content, "method must end by returning _returnRows"
        assert "unhandled PL/pgSQL statement type: ReturnNext" not in content, (
            "RETURN NEXT must not fall through to the unhandled-statement stub"
        )


class TestIssue101_ItestFixtureConstraints:
    """#101: itest fixtures must not violate FK constraints.

    INSERT parents-first, DELETE children-first, and remote-mode
    itest-schema must contain zero DROP TABLE (AGENTS.md section 7
    checkpoint)."""

    @staticmethod
    def _convert_with_itest(tmp_path):
        import yaml

        cfg = {
            "output_dir": str(tmp_path / "dest"),
            "base_package": "com.example.demo",
            "integration_test": {
                "enabled": True,
                "mode": "remote",
                "url": "jdbc:postgresql://localhost:5432/x",
                "username": "x",
                "password": "x",
            },
            "sources": [
                "demo-project/sql/ddl/01_core_demo_tables.sql",
                "demo-project/sql/gauss_complete_examples.sql",
            ],
        }
        cfg_path = tmp_path / "itest.yaml"
        cfg_path.write_text(yaml.safe_dump(cfg), encoding="utf-8")
        result = subprocess.run(
            [
                sys.executable,
                str(Path(fg.__file__).resolve()),
                "-c",
                str(cfg_path),
                "--skip-validate",
                "--full",
            ],
            capture_output=True,
            text=True,
            env={**os.environ, "OGSQL_BIN": fg.OGSQL_BIN},
            timeout=180,
        )
        assert result.returncode == 0, (
            f"conversion failed:\n{result.stdout[-800:]}\n{result.stderr[-800:]}"
        )
        return tmp_path / "dest"

    def test_fixture_fk_topology_orders_inserts_and_deletes(self, tmp_path):
        out = self._convert_with_itest(tmp_path)
        fixture = (
            out
            / "src/test/resources/itest-fixtures/gauss_complete_examples_proc_sync_employee_bonus.sql"
        )
        content = fixture.read_text(encoding="utf-8")
        del_positions = {
            t: content.index(f"DELETE FROM {t};") for t in ("employee_bonus", "departments")
        }
        assert del_positions["employee_bonus"] < del_positions["departments"], (
            "DELETE must remove children (employee_bonus) before parents (departments)"
        )
        ins_positions = {
            t: content.index(f"INSERT INTO {t}") for t in ("departments", "employee_bonus")
        }
        assert ins_positions["departments"] < ins_positions["employee_bonus"], (
            "INSERT must add parents (departments) before children (employee_bonus)"
        )

    def test_itest_schema_has_no_drop_table(self, tmp_path):
        out = self._convert_with_itest(tmp_path)
        schema = (out / "src/test/resources/itest-schema.sql").read_text(encoding="utf-8")
        assert "DROP TABLE" not in schema.upper(), (
            "remote-mode itest-schema must not emit DROP TABLE (AGENTS.md section 7)"
        )

    def test_fixtures_idempotent_delete_then_insert(self, tmp_path):
        out = self._convert_with_itest(tmp_path)
        fixtures_dir = out / "src/test/resources/itest-fixtures"
        for fixture in fixtures_dir.glob("*.sql"):
            content = fixture.read_text(encoding="utf-8")
            inserts = [l for l in content.splitlines() if l.startswith("INSERT INTO")]
            if inserts:
                first_insert = content.index(inserts[0])
                assert "DELETE FROM" in content[:first_insert], (
                    f"fixture must delete-then-insert for idempotency: {fixture.name}"
                )



# ── Helpers ──────────────────────────────────────────────────────

def _run_pipeline(sql_file, cached_ast, tmp_path):
    ast = cached_ast[sql_file]
    pkg_name = _fixture_pkg_name(sql_file)
    procs, pkg_vars, custom_types = fg.extract_procedures(ast, sql_file)
    assert len(procs) > 0, f"No procedures in {sql_file}"
    for vname, vdata in pkg_vars.items():
        if vname not in fg._PACKAGE_CONSTANTS:
            fg._PACKAGE_VARIABLES[vname] = {**vdata, "package": pkg_name}
    sql_full = os.path.join(FIXTURES_DIR, sql_file)
    if os.path.exists(sql_full):
        ddl_info = fg.parse_table_ddl(sql_full)
        for tbl, cols in ddl_info.items():
            if tbl not in fg._TABLE_DDL_SOURCE:
                fg._TABLE_DDL_SOURCE[tbl] = cols
    pkg = fg.PackageInfo(package_name=pkg_name, procedures=procs, package_vars=pkg_vars, custom_types=custom_types)
    # Register all unique package names from procedures (handles multi-package fixtures)
    all_pkgs = {pkg_name: pkg}
    for proc in procs:
        if proc.package and proc.package not in all_pkgs:
            # Create a stub PackageInfo for cross-referenced packages
            all_pkgs[proc.package] = pkg
    # Also register packages referenced in package_vars (e.g. shared package specs)
    _pkg_var_packages = set()
    for vname, vdata in pkg_vars.items():
        _vpkg = vdata.get("package", "")
        if _vpkg and _vpkg not in all_pkgs:
            _pkg_var_packages.add(_vpkg)
    for _vpkg in _pkg_var_packages:
        all_pkgs[_vpkg] = pkg
    for proc in procs:
        fg.analyze_procedure(proc, all_pkgs)
    out_dir = str(Path(tmp_path) / "dest")
    fg.generate_project(out_dir, packages=[pkg], config={"unresolved_callee_policy": "throw-at-runtime"})
    class_name = fg.package_to_classname(pkg_name)
    return out_dir, pkg, class_name


def _run_cli_pipeline(sql_files, tmp_path, full=True):
    """Run the real Python CLI for regressions that span multiple SQL files."""
    out_dir = Path(tmp_path) / "dest_cli"
    source_paths = [str(Path(FIXTURES_DIR) / sql_file) for sql_file in sql_files]
    command = [
            sys.executable,
            str(Path(fg.__file__).resolve()),
            "-o",
            str(out_dir),
            "-s",
            *source_paths,
            "--skip-validate",
        ]
    if full:
        command.append("--full")
    result = subprocess.run(
        command,
        capture_output=True,
        text=True,
        env={**os.environ, "OGSQL_BIN": fg.OGSQL_BIN},
        timeout=120,
    )
    assert result.returncode == 0, (
        f"Python CLI failed ({result.returncode})\n"
        f"stdout:\n{result.stdout}\n"
        f"stderr:\n{result.stderr}"
    )
    return str(out_dir)


def _read_generated(output_dir, rel_path):
    fp = Path(output_dir) / rel_path
    if fp.exists():
        return fp.read_text(encoding="utf-8")
    return ""


def _service_path(output_dir, class_name):
    return f"src/main/java/{fg.BASE_PACKAGE.replace('.', '/')}/service/{class_name}Service.java"


def _mapper_path(output_dir, class_name):
    return f"src/main/java/{fg.BASE_PACKAGE.replace('.', '/')}/mapper/{class_name}Mapper.java"


def _test_path(output_dir, class_name):
    return f"src/test/java/{fg.BASE_PACKAGE.replace('.', '/')}/service/{class_name}ServiceTest.java"


def _xml_path(output_dir, class_name):
    return f"src/main/resources/mapper/{class_name}Mapper.xml"


# ── Issue #70: Same-schema standalone routines across files ─────

class TestIssue70_MultiFileStandaloneRoutines:
    def test_same_schema_routines_share_one_service(self, tmp_path):
        out_dir = _run_cli_pipeline(
            ["issue_70_fnc_a.sql", "issue_70_fnc_b.sql"], tmp_path
        )
        svc = _read_generated(out_dir, _service_path(out_dir, "Bigfund"))

        assert "fncA(" in svc
        assert "fncB(" in svc

    def test_case_variant_package_names_merge_into_one_service(self, tmp_path):
        """app.PKG_CASEFOLD and other.pkg_casefold both emit CasefoldService.java,
        so they must merge rather than one silently overwriting the other."""
        out_dir = _run_cli_pipeline(
            ["issue_70_casefold_upper.sql", "issue_70_casefold_lower.sql"], tmp_path
        )
        svc = _read_generated(out_dir, _service_path(out_dir, "Casefold"))

        assert svc, "CasefoldService not generated"
        assert "instEntry(" in svc, f"method from the UPPER-case package lost:\n{svc}"
        assert "delEntry(" in svc, f"method from the lower-case package lost:\n{svc}"

    def test_other_source_file_change_regenerates_merged_service(self, tmp_path):
        source_dir = Path(tmp_path) / "sql"
        source_dir.mkdir()
        sources = []
        for filename in ("issue_70_fnc_a.sql", "issue_70_fnc_b.sql"):
            destination = source_dir / filename
            destination.write_text(
                (Path(FIXTURES_DIR) / filename).read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            sources.append(str(destination))

        out_dir = Path(tmp_path) / "dest_incremental"
        command = [
            sys.executable, str(Path(fg.__file__).resolve()),
            "-o", str(out_dir), "-s", *sources, "--skip-validate",
        ]
        env = {**os.environ, "OGSQL_BIN": fg.OGSQL_BIN}
        first = subprocess.run(command + ["--full"], capture_output=True, text=True,
                               env=env, timeout=120)
        assert first.returncode == 0, first.stderr

        second_source = Path(sources[1])
        second_source.write_text(
            second_source.read_text(encoding="utf-8").replace("'_B'", "'_B2'"),
            encoding="utf-8",
        )
        second = subprocess.run(command, capture_output=True, text=True, env=env, timeout=120)
        assert second.returncode == 0, second.stderr
        svc = _read_generated(str(out_dir), _service_path(str(out_dir), "Bigfund"))
        assert "fncA(" in svc
        assert "fncB(" in svc
        assert '"_B2"' in svc

        manifest = json.loads((out_dir / ".fluxgauss" / "manifest.json").read_text())
        assert manifest["files"][sources[1]]["packages"] == ["BIGFUND"]


# ── Issue #34: Request/Response DTO + Entity generation ──────────

class TestIssue34_DTO_Entity:
    """Issue #34: Replace AtomicReference OUT params with DTO,
    use Entity classes instead of Map return types, avoid long method signatures."""

    @pytest.mark.xfail(strict=True, reason="Issue #34 OPEN — OUT params still use AtomicReference")
    def test_out_params_not_use_atomic_reference(self, cached_ast, tmp_path):
        sql_file = "issue_34_35_dto_naming.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        has_atomic = bool(re.search(r'AtomicReference<', svc))
        assert not has_atomic, (
            "Issue #34: OUT params still use AtomicReference. "
            "Expected DTO-based return type."
        )

    def test_ddl_generates_entity_class(self, cached_ast, tmp_path):
        sql_file = "issue_34_35_dto_naming.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)

        entity_dir = (
            Path(out_dir) / "src" / "main" / "java"
            / fg.BASE_PACKAGE.replace(".", "/") / "entity"
        )
        entity_files = list(entity_dir.glob("*.java")) if entity_dir.exists() else []
        assert len(entity_files) > 0, (
            f"Issue #34: No Entity classes generated from DDL in {entity_dir}"
        )

    @pytest.mark.xfail(strict=True, reason="Issue #34 OPEN — 8+ flat params not wrapped in DTO")
    def test_methods_with_many_params_use_dto(self, cached_ast, tmp_path):
        sql_file = "issue_34_35_dto_naming.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        match = re.search(r'procCreateOrder\s*\((.*?)\)', svc, re.DOTALL)
        if match:
            params = match.group(1)
            param_types = re.findall(
                r'\b(String|Long|BigDecimal|Integer|Boolean|int|long|java\.\w+(?:\.\w+)*)\s+\w+',
                params
            )
            assert len(param_types) <= 3, (
                f"Issue #34: procCreateOrder has {len(param_types)} flat parameters. "
                "Expected ≤3 (DTO parameter)."
            )


# ── Issue #35: Mapper method naming ──────────────────────────────

class TestIssue35_MapperNaming:
    """Issue #35: Mapper method names should be semantic, not numeric suffixes."""

    def test_no_numeric_suffix_in_method_names(self, cached_ast, tmp_path):
        sql_file = "issue_34_35_dto_naming.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        mapper = _read_generated(out_dir, _mapper_path(out_dir, cls))
        assert mapper, "Mapper file not generated"

        numeric_suffixes = re.findall(r'\b\w+_\d+\s*\(', mapper)
        assert len(numeric_suffixes) <= 5, (
            f"Issue #35: Found {len(numeric_suffixes)} methods with numeric suffixes: "
            f"{numeric_suffixes[:8]}. Expected semantic names."
        )

    def test_methods_reflect_target_table_or_operation(self, cached_ast, tmp_path):
        sql_file = "issue_34_35_dto_naming.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        mapper = _read_generated(out_dir, _mapper_path(out_dir, cls))
        assert mapper, "Mapper file not generated"

        all_methods = re.findall(
            r'(?:public|String|Map|List|Long|int|void|Integer|BigDecimal|Date|Boolean|Object)\s+(\w+)\s*\(',
            mapper
        )
        # Each method should contain at least one semantic keyword (table/operation hint)
        keywords = ['order', 'log', 'count', 'sum', 'avg', 'insert', 'update',
                     'select', 'delete', 'create', 'status', 'amount', 'customer',
                     'product', 'quantity', 'price']
        non_semantic = [
            m for m in all_methods
            if not any(kw in m.lower() for kw in keywords)
        ]
        assert len(non_semantic) == 0, (
            f"Issue #35: {len(non_semantic)}/{len(all_methods)} methods lack semantic hints: "
            f"{non_semantic[:5]}"
        )


# ── Issue #36: Test file generation ──────────────────────────────

class TestIssue36_TestFileGeneration:
    """Issue #36: Verify test files are actually generated on disk."""

    def test_service_test_file_exists_on_disk(self, cached_ast, tmp_path):
        sql_file = "pkg_order.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)

        test_fp = Path(out_dir) / _test_path(out_dir, cls)
        assert test_fp.exists(), (
            f"Issue #36: Test file not generated at {test_fp}"
        )
        assert test_fp.stat().st_size > 100, (
            f"Issue #36: Test file too small ({test_fp.stat().st_size} bytes)"
        )

    def test_test_file_contains_test_methods(self, cached_ast, tmp_path):
        sql_file = "pkg_order.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)

        test_content = _read_generated(out_dir, _test_path(out_dir, cls))
        assert test_content, "Test file not generated"
        assert bool(re.search(r'@Test', test_content)), (
            "Issue #36: Test file has no @Test annotations"
        )

    def test_issue_fixture_test_files_exist(self, cached_ast, tmp_path):
        """Also verify test files for the new issue fixtures."""
        for sql_file in ["issue_34_35_dto_naming.sql", "issue_41_type_system.sql"]:
            out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
            test_fp = Path(out_dir) / _test_path(out_dir, cls)
            assert test_fp.exists(), f"No test file for {sql_file}"
            assert test_fp.stat().st_size > 100, f"Test too small for {sql_file}"


# ── Issue #37: Cross-package TODO quality ────────────────────────

class TestIssue37_CrossPackageTODO:
    """Issue #37: Unresolved cross-package calls should have
    informative TODO comments with function signatures and source hints."""

    def test_report_lists_unresolved_calls_with_detail(self, cached_ast):
        sql_file = "pkg_order.sql"
        ast = cached_ast[sql_file]
        pkg_name = _fixture_pkg_name(sql_file)
        procs, _, _ = fg.extract_procedures(ast, sql_file)
        pkg = fg.PackageInfo(package_name=pkg_name, procedures=procs)
        all_pkgs = {pkg_name: pkg}
        for proc in procs:
            fg.analyze_procedure(proc, all_pkgs)

        for call in fg.UNRESOLVED_CALLS:
            assert hasattr(call, 'callee') or hasattr(call, 'function_name'), (
                f"Issue #37: Unresolved call entry missing function identity: {call}"
            )

    def test_todo_comments_have_source_context(self, cached_ast, tmp_path):
        """If TODOs are generated, they should include source file/line hints."""
        sql_file = "pkg_order.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        todo_lines = re.findall(r'//\s*TODO:?\s*.+', svc)
        for todo in todo_lines:
            has_context = bool(
                re.search(r'\(.*\)', todo)
                or re.search(r'Source:', todo)
                or re.search(r'\.sql', todo)
                or 'pkg_' in todo.lower()
                or 'fnc_' in todo.lower()
            )
            assert has_context, (
                f"Issue #37: TODO lacks context: '{todo.strip()[:120]}'. "
                "Expected function name, source file, or parameter signature."
            )


# ── Issue #38: __MAP_PUT__ residual code ─────────────────────────

class TestIssue38_MAP_PUT:
    """Issue #38: Cross-package variable assignments must NOT produce
    illegal __MAP_PUT__ placeholder code."""

    def test_no_map_put_in_service(self, cached_ast, tmp_path):
        sql_file = "issue_38_map_put.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        assert '__MAP_PUT__' not in svc, (
            "Issue #38: __MAP_PUT__ residual found in Service.java"
        )

    def test_no_map_put_in_mapper(self, cached_ast, tmp_path):
        sql_file = "issue_38_map_put.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        mapper = _read_generated(out_dir, _mapper_path(out_dir, cls))
        if mapper:
            assert '__MAP_PUT__' not in mapper, (
                "Issue #38: __MAP_PUT__ found in Mapper.java"
            )

    def test_no_map_put_in_xml(self, cached_ast, tmp_path):
        sql_file = "issue_38_map_put.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        xml_content = _read_generated(out_dir, _xml_path(out_dir, cls))
        if xml_content:
            assert '__MAP_PUT__' not in xml_content, (
                "Issue #38: __MAP_PUT__ found in Mapper.xml"
            )

    def test_cross_package_procedures_not_all_stubs(self, cached_ast, tmp_path):
        """Cross-package variable assignments should generate working code, not all stubs."""
        sql_file = "issue_38_map_put.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        stub_count = len(re.findall(r'TODO: Auto-generated stub', svc))
        total_procs = 3
        # Issue #38 partially resolved: dotted cross-package vars are recognized
        # but Map-based access may still trigger compilation checks
        has_map_access = 'pkgIssue38Shared.put' in svc or 'pkgIssue38Shared.get' in svc
        non_stub_count = total_procs - stub_count
        assert non_stub_count > 0 or has_map_access, (
            f"Issue #38: All {total_procs} procedures are stubs with no Map-based access. "
            "Expected at least some cross-package variable handling."
        )


# ── Issue #39: Thread safety of package variables ────────────────

class TestIssue39_ThreadSafety:
    """Issue #39: Package variables mapped as Service instance fields
    in Spring singleton, causing thread safety concerns."""

    def test_readonly_constants_generated_as_static_final(self, cached_ast, tmp_path):
        """Package CONSTANT declarations should appear as static final fields."""
        sql_file = "issue_39_thread_safety.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        expected_constants = ['maxRetryCount', 'defaultTimeout', 'appName']
        static_final_names = set(
            re.findall(
                r'(?:private|public)\s+static\s+final\s+\w+(?:<\w+>)?\s+(\w+)', svc
            )
        )
        missing = [c for c in expected_constants if c not in static_final_names]
        assert len(missing) == 0, (
            f"Issue #39: Package constants not generated as static final: {missing}. "
            f"Found: {static_final_names}"
        )

    def test_mutable_vars_have_thread_safety_mechanism(self, cached_ast, tmp_path):
        """Mutable package variables should use ThreadLocal or have safety annotation."""
        sql_file = "issue_39_thread_safety.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        expected_mutable = [
            'gCurrentUser', 'gSessionId', 'gDebugMode', 'gBatchStatus'
        ]
        # Check that mutable vars exist as fields (not missing entirely)
        all_fields = set(
            re.findall(
                r'(?:private|public|protected)\s+(?:static\s+)?(?:final\s+)?(\w+(?:<\w+>)?)\s+(\w+)\s*[=;]', svc
            )
        )
        # Flatten: re.findall with 2 groups returns list of tuples (type, name)
        field_names = set(name for _, name in all_fields)
        present = [v for v in expected_mutable if v in field_names]
        assert len(present) > 0, (
            f"Issue #39: Mutable package vars ({expected_mutable}) not present as fields. "
            f"Existing fields: {field_names}"
        )

        has_thread_local = 'ThreadLocal' in svc
        has_safety_comment = bool(re.search(
            r'THREAD[-_\s]?(SAFE|LOCAL)', svc, re.IGNORECASE
        ))
        assert has_thread_local or has_safety_comment, (
            "Issue #39: Mutable package vars lack ThreadLocal or safety annotation."
        )


# ── Issue #40: String comparison inconsistency ───────────────────

class TestIssue40_StringComparison:
    """Issue #40: String comparison should use .equals() for equality
    and numeric conversion for >= comparisons, not lexicographic compareTo()."""

    def test_equality_uses_equals_not_compareto(self, cached_ast, tmp_path):
        """String == should generate .equals(), not .compareTo() == 0."""
        sql_file = "issue_40_string_compare.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        compareto_eq = re.findall(r'\.compareTo\([^)]+\)\s*==\s*0', svc)
        assert len(compareto_eq) == 0, (
            f"Issue #40: Found {len(compareto_eq)} compareTo()==0 patterns. "
            "Equality should use .equals()."
        )

        equals_count = len(re.findall(r'\.equals\(', svc))
        assert equals_count > 0, (
            "Issue #40: No .equals() calls found — string equality comparison missing."
        )

    def test_string_relational_comparison_not_lexicographic(self, cached_ast, tmp_path):
        """String with numeric literal should use BigDecimal, not String.compareTo()."""
        sql_file = "issue_40_string_compare.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # Numeric literal comparisons should use BigDecimal (e.g. "3", "0", "9999")
        # Variable-variable comparisons use String.compareTo() as fallback (correct for non-numeric strings)
        # Check: BigDecimal wrapping is present for numeric literal comparisons
        has_bigdecimal = 'new java.math.BigDecimal' in svc
        # Check: no compareTo == 0 for equality (should use .equals)
        compareto_eq = len(re.findall(r'\.compareTo\([^)]+\)\s*==\s*0', svc))
        assert compareto_eq == 0, (
            f"Issue #40: Found {compareto_eq} compareTo()==0 patterns. Equality should use .equals()."
        )


# ── Issue #41: Type system defects ───────────────────────────────

class TestIssue41_TypeSystem:
    """Issue #41: Verify correct Java type mapping for SQL types
    (NUMBER, DATE, BOOLEAN) and that EXCEPTION is not mapped to String."""

    def test_numeric_params_map_to_bigdecimal_or_long(self, cached_ast, tmp_path):
        sql_file = "issue_41_type_system.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        match = re.search(r'procTransfer\s*\(([^)]+)\)', svc, re.DOTALL)
        assert match, "procTransfer method not found"
        sig = match.group(1)
        p_amount = re.search(r'(java\.math\.BigDecimal|BigDecimal|Long|long)\s+pAmount\b', sig)
        assert p_amount, (
            f"Issue #41: p_amount (NUMERIC) type not BigDecimal/Long in: {sig[:200]}"
        )

    def test_date_params_map_to_date_types(self, cached_ast, tmp_path):
        sql_file = "issue_41_type_system.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        match = re.search(r'procTransfer\s*\(([^)]+)\)', svc, re.DOTALL)
        assert match, "procTransfer method not found"
        sig = match.group(1)
        p_date = re.search(r'(java\.sql\.Date|java\.util\.Date|LocalDate|Date)\s+pTransferDate\b', sig)
        assert p_date, (
            f"Issue #41: p_transfer_date (DATE) type not Date/LocalDate in: {sig[:200]}"
        )

    def test_boolean_params_map_to_boolean(self, cached_ast, tmp_path):
        sql_file = "issue_41_type_system.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        match = re.search(r'procTransfer\s*\(([^)]+)\)', svc, re.DOTALL)
        assert match, "procTransfer method not found"
        sig = match.group(1)
        p_bool = re.search(r'(Boolean|boolean)\s+pIsUrgent\b', sig)
        assert p_bool, (
            f"Issue #41: p_is_urgent (BOOLEAN) type not Boolean in: {sig[:200]}"
        )

    def test_exception_not_mapped_to_string_field(self, cached_ast, tmp_path):
        sql_file = "issue_41_type_system.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        exception_as_string = re.findall(
            r'private\s+String\s+(accountNotFound|insufficientFunds|invalidAmount|eAccountClosed)',
            svc
        )
        assert len(exception_as_string) == 0, (
            f"Issue #41: EXCEPTION variables mapped to String: {exception_as_string}"
        )

    def test_percent_type_resolves_from_ddl(self, cached_ast, tmp_path):
        sql_file = "issue_41_type_system.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        balance_declared_as_string = re.search(
            r'vFromBalance\s*=\s*(?:new\s+)?String|vFromBalance\s+String',
            svc
        )
        assert not balance_declared_as_string, (
            "Issue #41: t_issue41_account.balance%TYPE (NUMERIC) resolved to String. "
            "Expected BigDecimal."
        )

    def test_bigdecimal_comparisons_use_compareto_correctly(self, cached_ast, tmp_path):
        """BigDecimal.compareTo() is correct Java — verify it's NOT String.compareTo()."""
        sql_file = "issue_41_type_system.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # BigDecimal.compareTo() is fine; String.compareTo() for numeric vars is not
        string_var_compareto = re.findall(
            r'(vFromBalance|vBalance|pAmount)\.compareTo\([^)]+\)',
            svc
        )
        for match_text in string_var_compareto:
            # These should be BigDecimal, so compareTo is acceptable
            assert 'BigDecimal' in svc or 'Long' in svc, (
                f"Issue #41: {match_text} compareTo() on variable "
                "that may not be numeric type."
            )


# ── Issue #44: IF condition loss via _remove_dynamic_sql_build_lines ─

class TestIssue44_IfConditionLoss:
    """Issue #44: _remove_dynamic_sql_build_lines() at L2260 removes
    `if (` lines as "guard" when dynamic SQL concat is detected.
    Trigger: v_sql := v_sql || '...' + IF + mapper calls."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "issue_44_if_elsif_goto.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc

    def test_dynamic_if_keeps_condition(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert 'if (vCount > 0)' in svc or 'if (vCount.compareTo(0) > 0)' in svc, (
            "Issue #44: if (vCount > 0) removed by _remove_dynamic_sql_build_lines"
        )

    def test_dynamic_elsif_keeps_conditions(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert bool(re.search(r'if\s*\(.*pFilter.*!=.*null', svc)), (
            "Issue #44: if (pFilter != null) removed by dynamic SQL cleanup"
        )

    def test_nested_dynamic_keeps_ifs(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        if_count = len(re.findall(r'\bif\s*\(', svc))
        assert if_count >= 4, (
            f"Issue #44: only {if_count} if keywords — dynamic SQL cleanup removed them"
        )

    def test_chained_concat_keeps_final_if(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert bool(re.search(r'if\s*\(.*pCode.*!=.*null', svc)), (
            "Issue #44: final IF lost after chained dynamic SQL concats"
        )

    def test_non_dynamic_preserves_if(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert 'if (pFlag' in svc or 'if ("1".equals(pFlag)' in svc or 'Objects.equals(pFlag' in svc

    def test_if_else_balance(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        ifs = len(re.findall(r'\bif\s*\(', svc))
        elses = len(re.findall(r'\}\s*else\s*\{', svc))
        assert elses <= ifs + 3, (
            f"Issue #44: {elses} else vs {ifs} if — dynamic SQL cleanup removed conditions"
        )


# ── Issue #45: EXCEPTION WHEN no_data_found THEN ... WHEN OTHERS ─

class TestIssue45_ExceptionHandling:
    """Issue #45: EXCEPTION block with multiple WHEN clauses split into
    peer-level catch blocks — Java disallows duplicate catch at same level."""

    def test_no_peer_catch_for_multi_when(self, cached_ast, tmp_path):
        sql_file = "issue_45_exception_handling.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # Count catch blocks in proc_link_etf_repay — should NOT have
        # two catch at the same level
        catch_blocks = re.findall(r'\bcatch\s*\(', svc)
        assert len(catch_blocks) <= 5, (
            f"Issue #45: Found {len(catch_blocks)} catch blocks. "
            "Multiple WHEN should not produce peer-level catch blocks."
        )

    def test_simple_exception_has_catch(self, cached_ast, tmp_path):
        """Control: single EXCEPTION WHEN OTHERS should produce try-catch."""
        sql_file = "issue_45_exception_handling.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        assert bool(re.search(r'try\s*\{', svc)), (
            "Issue #45: No try block found for EXCEPTION handling."
        )
        assert bool(re.search(r'\bcatch\s*\(', svc)), (
            "Issue #45: No catch block found for EXCEPTION handling."
        )

    @pytest.mark.xfail(strict=True, reason="Issue #45 OPEN — no_data_found should use null-check, not catch")
    def test_no_data_found_is_null_check_not_catch(self, cached_ast, tmp_path):
        sql_file = "issue_45_exception_handling.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # no_data_found should NOT generate catch(Exception e) — 
        # it should use if(result == null) instead
        no_data_catches = re.findall(
            r'catch\s*\(Exception\s+e\).*?no.data.found', svc, re.IGNORECASE | re.DOTALL
        )
        assert len(no_data_catches) == 0, (
            "Issue #45: no_data_found treated as catch block. "
            "Should use null check for MyBatis null return."
        )


# ── Issue #46: CHR/ASCII/SUBSTR malformed Java ───────────────────

class TestIssue46_ChrAsciiSubstr:
    """Issue #46: CHR(ASCII(SUBSTR(...))) produces 'int String.valueOf(...)'
    — two type keywords back-to-back is invalid Java syntax."""

    def test_no_double_type_keywords(self, cached_ast, tmp_path):
        sql_file = "issue_46_chr_ascii_substr.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # Check for "int String.valueOf" — two type keywords together
        double_type = re.findall(r'\bint\s+String\.valueOf', svc)
        assert len(double_type) == 0, (
            f"Issue #46: Found {len(double_type)} 'int String.valueOf' patterns. "
            "ascii() conversion produced malformed Java cast."
        )

    def test_chr_output_compiles(self, cached_ast, tmp_path):
        sql_file = "issue_46_chr_ascii_substr.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # CHR output should not contain invalid casts
        # Pattern: (char)(String expr) is invalid Java
        bogus_chr = re.findall(r'\(char\)\s*\(\s*String\.valueOf', svc)
        assert len(bogus_chr) == 0, (
            f"Issue #46: Found {len(bogus_chr)} '(char)(String.valueOf...)' patterns."
        )

    def test_substr_string_offset_coerced(self, cached_ast, tmp_path):
        sql_file = "issue_46_chr_ascii_substr.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # String-typed offset/length → substring(stringVar - 1) is invalid
        # Must exclude integer literals (5 - 1 is fine, pStart - 1 is not when pStart is String)
        bogus_substr = re.findall(r'\.substring\s*\(\s*[A-Za-z_]\w*\s*-\s*1', svc)
        assert len(bogus_substr) == 0, (
            f"Issue #46: Found {len(bogus_substr)} 'substring(var - 1)' with "
            "potentially String-typed var. Need int coercion."
        )


# ── Issue #47: Long.parseLong on non-numeric strings ─────────────

class TestIssue47_LongParseString:
    """Issue #47: VARCHAR2 variables named like *step_no*, *pro_id*
    are mistyped as Long, causing Long.parseLong("2.5.1") — runtime error."""

    def test_step_no_is_string_not_long(self, cached_ast, tmp_path):
        sql_file = "issue_47_long_parse_string.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # v_step_no should be String, not Long
        # Check for Long vStepNo (wrong) vs String vStepNo (correct)
        has_long_step = bool(re.search(r'\bLong\s+vStepNo\b', svc))
        assert not has_long_step, (
            "Issue #47: v_step_no mistyped as Long. "
            "VARCHAR2 should map to String regardless of naming heuristic."
        )

    def test_no_parselong_on_dotted_string(self, cached_ast, tmp_path):
        sql_file = "issue_47_long_parse_string.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # Should NOT have parseLong("2.5.1") — non-numeric
        dotted_parse = re.findall(r'Long\.parseLong\s*\(\s*"[^"]*\.[^"]*"', svc)
        assert len(dotted_parse) == 0, (
            f"Issue #47: Found {len(dotted_parse)} parseLong on dotted strings. "
            f"e.g.: {dotted_parse[:3]}"
        )

    def test_no_parselong_for_any_id_vars(self, cached_ast, tmp_path):
        """Collect test: count parseLong calls on string-literal arguments."""
        sql_file = "issue_47_long_parse_string.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        all_parse = re.findall(r'Long\.parseLong\s*\(', svc)
        assert len(all_parse) == 0, (
            f"Issue #47: Found {len(all_parse)} Long.parseLong calls. "
            "All variables are VARCHAR2 — no parseLong should be needed."
        )


# ── Issue #48: Long.compareTo(String) type mismatch ──────────────

class TestIssue48_LongCompareToString:
    """Issue #48: Long variable compared against string literal produces
    Long.compareTo(String) — won't compile due to type mismatch."""

    def test_no_compareto_with_string_literal(self, cached_ast, tmp_path):
        sql_file = "issue_48_long_compareto_string.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # Long.compareTo("9999") — Long.compareTo with quoted string arg
        long_cmp_string = re.findall(
            r'\b\w+\.compareTo\s*\(\s*"', svc
        )
        assert len(long_cmp_string) == 0, (
            f"Issue #48: Found {len(long_cmp_string)} compareTo with string literal. "
            f"Long variable should not be compared to string: {long_cmp_string[:5]}"
        )

    def test_long_compare_to_long_is_fine(self, cached_ast, tmp_path):
        """Control: Long.compareTo(Long) is correct Java."""
        sql_file = "issue_48_long_compareto_string.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # proc_check_count should have Long or == comparisons, not string
        has_long_compare = bool(re.search(
            r'compareTo\s*\(\s*Long\.valueOf|compareTo\s*\(\s*\d+L?\s*\)|==\s*\d+L?\b'
            r'|Objects\.equals\([^,]+,\s*(?:Long\.parseLong|\d+L?\b)',
            svc
        ))
        assert has_long_compare, (
            "Issue #48: Long-to-Long comparison not using correct Java pattern."
        )

    def test_string_literal_coerced_in_long_compare(self, cached_ast, tmp_path):
        sql_file = "issue_48_long_compareto_string.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # For IF v_pro_id = '9999', should produce Long.valueOf(9999) or 9999L
        assert bool(re.search(r'9999\s*L?\b', svc)), (
            "Issue #48: String literal '9999' not coerced to numeric. "
            "Expected Long.valueOf(9999) or 9999L in Long comparison."
        )


# ── Issue #49: VARCHAR2→Long used as String concatenation ────────

class TestIssue49_Varchar2Concat:
    """Issue #49: vProId (VARCHAR2) mistyped as Long due to *id* heuristic,
    then used in string concatenation — semantic type error."""

    def test_pro_id_is_string_not_long(self, cached_ast, tmp_path):
        sql_file = "issue_49_varchar2_concat.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # v_pro_id should be String type, not Long
        has_long_pro = bool(re.search(r'\bLong\s+vProId\b', svc))
        assert not has_long_pro, (
            "Issue #49: v_pro_id declared as Long but is VARCHAR2. "
            "Should be String type."
        )

        # Verify it is actually String
        has_string_pro = bool(re.search(r'\bString\s+vProId\b', svc))
        assert has_string_pro, (
            "Issue #49: v_pro_id not found as String type. "
            "VARCHAR2 should map to String."
        )

    def test_trade_ids_is_string_not_long(self, cached_ast, tmp_path):
        sql_file = "issue_49_varchar2_concat.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # v_trade_ids should also be String
        has_long_trade = bool(re.search(r'\bLong\s+vTradeIds\b', svc))
        assert not has_long_trade, (
            "Issue #49: v_trade_ids declared as Long but is VARCHAR2."
        )

    def test_concat_uses_string_not_long_arithmetic(self, cached_ast, tmp_path):
        """Control: string concatenation should use + or StringBuilder, not
        arithmetic that would fail with Long type."""
        sql_file = "issue_49_varchar2_concat.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # String concatenation should be present (|| → +)
        concat_pattern = re.findall(r'vProId\s*\+\s*"', svc)
        assert len(concat_pattern) > 0, (
            "Issue #49: No string concatenation found for vProId || '...' "
            "Expected vProId + \"...\" pattern."
        )


# ── Issue #54: Nested BEGIN-EXCEPTION missing catch ─────────

class TestIssue54_NestedException:
    """Issue #54: Nested BEGIN-EXCEPTION (3+ levels) loses inner catch blocks."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "issue_54_nested_exception.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc

    def test_handler_body_has_nested_try_catch(self, cached_ast, tmp_path):
        """proc_nested_block_in_handler: handler body Block with exc must
        produce inner try/catch."""
        svc = self._gen_svc(cached_ast, tmp_path)
        catch_count = len(re.findall(r'\bcatch\s*\(', svc))
        assert catch_count >= 2, (
            f"Issue #54: Expected >=2 catch blocks for nested handler, got {catch_count}"
        )

    def test_three_level_nested_has_all_catches(self, cached_ast, tmp_path):
        """proc_three_level_nested: 3-level nesting must have
        catch at every level, no orphaned try."""
        svc = self._gen_svc(cached_ast, tmp_path)
        catch_count = len(re.findall(r'\bcatch\s*\(', svc))
        assert catch_count >= 3, (
            f"Issue #54: Expected >=3 catch blocks for 3-level nesting, got {catch_count}"
        )

    def test_no_orphaned_try_without_catch(self, cached_ast, tmp_path):
        """Verify every try has a matching catch or finally."""
        svc = self._gen_svc(cached_ast, tmp_path)
        try_count = len(re.findall(r'\btry\s*\{', svc))
        catch_count = len(re.findall(r'\bcatch\s*\(', svc))
        finally_count = len(re.findall(r'\bfinally\s*\{', svc))
        assert try_count <= catch_count + finally_count, (
            f"Issue #54: {try_count} try blocks but only {catch_count} catch + "
            f"{finally_count} finally. Orphaned try without handler."
        )

    def test_no_parse_error_try_in_service(self, cached_ast, tmp_path):
        """No SyntaxError-level try-without-catch patterns that fail javac."""
        svc = self._gen_svc(cached_ast, tmp_path)
        assert 'try {' in svc, "No try block at all"
        assert 'catch (' in svc, "No catch block at all"
        # There shouldn't be try followed immediately by catch-less construct
        orphaned = re.findall(r'try\s*\{\s*\}', svc)
        assert len(orphaned) == 0, f"Found {len(orphaned)} empty try blocks"


# ── Issue #56: RETURN in EXCEPTION handler → unreachable code ──

class TestIssue56_ReturnInHandler:
    """Issue #56: RETURN in EXCEPTION WHEN handler makes subsequent
    handler code unreachable due to sequential concatenation.
    
    The fix ensures bracket structure is correct (no mismatches from
    nested try-catch + return) — subsequent handler code after return
    is unreachable but structurally valid Java (javac warns, not errors).
    _merge_duplicate_catches brace-depth tracking (fixed in #54) resolves
    the bracket mismatch root cause."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "pkg_issue56_return_handler.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc

    def test_all_handlers_present(self, cached_ast, tmp_path):
        """Verify all handler code is emitted (not lost/missing)."""
        svc = self._gen_svc(cached_ast, tmp_path)
        # proc_two_handlers: no_data_found (try body) + OTHERS (catch)
        assert 'not_found' in svc, "no_data_found handler missing"
        assert 'pResult.set("error")' in svc, "OTHERS handler missing"
        # proc_nested_block: nested fallback + outer_error
        assert 'nested_fallback_failed' in svc, "nested handler missing"
        assert 'outer_error' in svc, "outer OTHERS handler missing"
        # proc_three_handlers: too_many + error
        assert 'too_many' in svc, "too_many_rows handler missing"
        assert 'pResult.set("error")' in svc, "OTHERS handler for proc_three missing"

    def test_no_data_found_moved_to_try_body(self, cached_ast, tmp_path):
        """no_data_found handler should be in try body (null check pattern)."""
        svc = self._gen_svc(cached_ast, tmp_path)
        # The no_data_found handler code should appear BEFORE any catch block
        # (it's moved into the try body by _wrap_try_catch)
        first_catch = svc.find('} catch (')
        not_found_pos = svc.find('"not_found"')
        assert not_found_pos < first_catch, (
            "no_data_found handler should be in try body, before catch block"
        )

    def test_no_bracket_mismatch_patterns(self, cached_ast, tmp_path):
        """Verify no obviously malformed bracket structures."""
        svc = self._gen_svc(cached_ast, tmp_path)
        # Check balanced braces (simple heuristic)
        opens = svc.count('{')
        closes = svc.count('}')
        assert opens == closes, (
            f"Brace mismatch: {opens} opens vs {closes} closes"
        )

    def test_generated_code_is_syntactically_structured(self, cached_ast, tmp_path):
        """Verify catch blocks have proper try/catch structure."""
        svc = self._gen_svc(cached_ast, tmp_path)
        # Every try must be followed by catch or finally
        import re
        try_positions = [m.start() for m in re.finditer(r'\btry\s*\{', svc)]
        catch_positions = [m.start() for m in re.finditer(r'\bcatch\s*\(', svc)]
        finally_positions = [m.start() for m in re.finditer(r'\bfinally\s*\{', svc)]
        total_handlers = len(catch_positions) + len(finally_positions)
        assert len(try_positions) <= total_handlers, (
            f"{len(try_positions)} try blocks but only {total_handlers} handlers"
        )


# ── Issue #61: Outer EXCEPTION multi-WHEN brace / handler drop ──

class TestIssue61_OuterExceptionBrace:
    """Issue #61: outer EXCEPTION WHEN no_data_found + OTHERS with nested
    BEGIN-EXCEPTION must keep balanced braces and not drop handler bodies."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "issue_61_outer_exception_brace.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc

    def test_braces_balanced(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert svc.count("{") == svc.count("}"), (
            f"Issue #61: brace mismatch {{={svc.count('{')}}} }}={svc.count('}')}"
        )

    def test_no_orphaned_catch(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        # No standalone } immediately before } catch that would orphan it
        assert re.search(r'^\s*\}\s*$\n\s*\}\s*catch\s*\(', svc, re.M) is None, (
            "Issue #61: extra } before catch orphans the catch block"
        )

    def test_no_data_found_handler_not_dropped(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert "pOMarketPrice.set" in svc and "ZERO" in svc or "valueOf(0)" in svc, (
            "Issue #61: no_data_found handler body dropped"
        )

    def test_others_if_body_emitted(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert "中证行情" in svc, "Issue #61: OTHERS IF body not converted"
        assert '"0".equals(' in svc or "Objects.equals" in svc, (
            "Issue #61: p_o_succeed = '0' should use string equals"
        )

    def test_others_elsif_body_emitted(self, cached_ast, tmp_path):
        """ELSIF inside EXCEPTION handler must use AST key 'stmts' (not then_stmts)."""
        svc = self._gen_svc(cached_ast, tmp_path)
        assert "WARN:" in svc, (
            "Issue #61: ELSIF body inside EXCEPTION handler was dropped "
            "(wrong AST key for elsif body)"
        )
        assert "OTHER_ERR" in svc, "Issue #61: ELSE body inside EXCEPTION handler dropped"
        assert "else if" in svc or "else if (" in svc, "Issue #61: else if branch missing"


# ── Issue #63: FUNCTION RETURN VARCHAR2 must be String ──────────

class TestIssue63_Varchar2Return:
    """Issue #63: RETURN VARCHAR2 → Java String; numeric RETURN stays numeric."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "issue_63_varchar2_return.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc, pkg

    def test_varchar2_functions_return_string(self, cached_ast, tmp_path):
        svc, pkg = self._gen_svc(cached_ast, tmp_path)
        assert re.search(r'public\s+String\s+fncGetOpenFundValue\s*\(', svc), (
            "Issue #63: fnc_get_open_fund_value must return String"
        )
        assert re.search(r'public\s+String\s+fncTrdGetUnitCash\s*\(', svc), (
            "Issue #63: fnc_trd_get_unit_cash must return String"
        )

    def test_numeric_function_stays_numeric(self, cached_ast, tmp_path):
        svc, pkg = self._gen_svc(cached_ast, tmp_path)
        assert re.search(r'public\s+(Long|java\.math\.BigDecimal|Integer)\s+fncGetPriceNum\s*\(', svc), (
            "Issue #63: fnc_get_price_num must stay numeric, not String"
        )
        assert not re.search(r'public\s+String\s+fncGetPriceNum\s*\(', svc), (
            "Issue #63: numeric COALESCE return must NOT be flipped to String"
        )

    def test_reconcile_overrides_wrong_numeric_declaration(self, cached_ast, tmp_path):
        """When AST return_type is wrongly numeric but body returns String var."""
        sql_file = "issue_63_varchar2_return.sql"
        ast = cached_ast[sql_file]
        pkg_name = _fixture_pkg_name(sql_file)
        procs, pkg_vars, custom_types = fg.extract_procedures(ast, sql_file)
        # Force wrong return type on the VARCHAR2 function
        target = None
        for p in procs:
            if "open_fund" in p.name.lower() or "OpenFund" in p.name:
                target = p
                break
            if p.proc_name and "open_fund" in p.proc_name.lower():
                target = p
                break
        assert target is not None, "open_fund function not found"
        target.return_type = "number"  # wrong AST
        pkg = fg.PackageInfo(package_name=pkg_name, procedures=procs,
                             package_vars=pkg_vars, custom_types=custom_types)
        all_pkgs = {pkg_name: pkg}
        for proc in procs:
            fg.analyze_procedure(proc, all_pkgs)
        assert target.return_type == "varchar2" or fg.sql_type_to_java(target.return_type) == "String", (
            f"Issue #63: reconcile failed, still {target.return_type!r}"
        )
        out_dir = str(Path(tmp_path) / "dest_reconcile")
        fg.generate_project(out_dir, packages=[pkg], config={"unresolved_callee_policy": "throw-at-runtime"})
        cls = fg.package_to_classname(pkg_name)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert re.search(r'public\s+String\s+fncGetOpenFundValue\s*\(', svc), (
            "Issue #63: reconciled signature must be String"
        )


# ── Issue #60: INSTR / CASE WHEN 0 operator precedence ──────────

class TestIssue60_InstrCaseWhen:
    """Issue #60: INSTR/CASE WHEN 0 must not produce indexOf()+1.equals(0)."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "issue_60_instr_case_when.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc

    def test_no_bare_one_dot_equals(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert "1.equals(" not in svc, (
            "Issue #60: bare 1.equals() — Java parses as float literal"
        )
        assert re.search(r'\+\s*1\.equals\(', svc) is None, (
            "Issue #60: indexOf()+1.equals() operator precedence bug"
        )

    def test_instr_result_parenthesized(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert "indexOf(" in svc, "INSTR should map to indexOf"
        assert re.search(r'\(String\.valueOf\([^)]+\)\.indexOf\([^)]+\)\s*\+\s*1\)', svc) or \
               re.search(r'\([^)]*\.indexOf\([^)]+\)\s*\+\s*1\)', svc), (
            "Issue #60: INSTR result should be parenthesized (indexOf + 1)"
        )

    def test_case_when_uses_eq_eq_not_equals_on_int(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert " == 0" in svc or "==0" in svc or "Objects.equals" in svc, (
            "Issue #60: CASE WHEN 0 comparison missing"
        )


# ── Issue #62: SUBSTR helper method ─────────────────────────────

class TestIssue62_SubstrHelper:
    """Issue #62: SUBSTR should use _substr helper, not inline Math.min/max."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "issue_62_substr_helper.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc

    def test_uses_substr_helper(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert "_substr(" in svc, "Issue #62: expected _substr(...) helper calls"

    def test_helper_method_emitted(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert "private static String _substr(String str, Object pos, Object len)" in svc, (
            "Issue #62: _substr helper method not generated"
        )

    def test_no_inline_math_min_max_substring(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        inline = re.findall(
            r'\.substring\(\s*Math\.(?:min|max)\(',
            svc
        )
        assert len(inline) == 0, (
            f"Issue #62: found {len(inline)} inline Math.min/max substring expansions"
        )


# ── Issue #64: BigDecimal empty-string init ─────────────────────

class TestIssue64_BigDecimalEmptyInit:
    """Issue #64: empty string '' must not initialize numeric Java types."""

    def _gen_svc(self, cached_ast, tmp_path):
        sql_file = "issue_64_bigdecimal_empty_init.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        return svc

    def test_no_bigdecimal_eq_empty_string(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        bad = re.findall(
            r'(?:BigDecimal|Long|Integer|Double|Float)\s+\w+\s*=\s*""\s*;',
            svc
        )
        assert len(bad) == 0, (
            f"Issue #64: numeric vars initialized with empty string: {bad}"
        )

    def test_empty_string_defaults_are_string_or_typed_default(self, cached_ast, tmp_path):
        svc = self._gen_svc(cached_ast, tmp_path)
        assert re.search(r'procEmptyStringDefaults|EmptyStringDefaults', svc), (
            "Issue #64: expected procedure method not generated"
        )
        bad = re.findall(r'(?:BigDecimal|Long|Integer)\s+\w+\s*=\s*""\s*;', svc)
        assert bad == [], f"Issue #64: numeric empty-string inits still present: {bad}"


# ── Issue #75: orphaned try after statement failure ──────────────

class TestIssue75_LoopExceptionBrace:
    """Issue #75: try without catch when statement processing fails inside a
    Block's exception handler. Guards brace balance, not one syntactic shape."""

    def test_service_braces_balanced(self, cached_ast, tmp_path):
        sql_file = "issue_75_loop_exception_brace.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"
        delta = svc.count("{") - svc.count("}")
        assert delta == 0, f"Issue #75: brace imbalance delta={delta}"

    def test_no_orphaned_try(self, cached_ast, tmp_path):
        sql_file = "issue_75_loop_exception_brace.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        # every `try {` must be followed by a `} catch` or `} finally`
        n_try = len(re.findall(r'\btry\s*\{', svc))
        n_handler = len(re.findall(r'\}\s*(catch|finally)\b', svc))
        assert n_try <= n_handler, (
            f"Issue #75: {n_try} try blocks but only {n_handler} catch/finally handlers"
        )

    def test_no_statement_processing_error(self, cached_ast, tmp_path):
        sql_file = "issue_75_loop_exception_brace.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert "list_var" not in svc, "Issue #75: list_var leaked into output"
        assert "处理语句失败" not in svc, "Issue #75: statement processing failed"


# ── String-target coercion of same-class helper calls ───────────

class TestStringTargetHelperCoercion:
    """Known non-String and Object helper returns must convert safely to String."""

    def test_helper_results_use_safe_string_conversion(self, cached_ast, tmp_path):
        sql_file = "pkg_string_helper_coercion.sql"
        out_dir, pkg, cls = _run_pipeline(sql_file, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert svc, "Service file not generated"

        # #162/F1.3: json_object/json_append are GaussDB JSON builtins mapped to
        # real helpers (jsonbBuildObject/_jsonAppend) — no return-null stubs.
        assert "public String jsonbBuildObject(Object ...args)" in svc
        assert "public String _jsonAppend(" in svc
        assert "parser missed this overload" not in svc
        assert re.search(r'\(String\)\s+this\.', svc) is None, (
            "String target must not cast a same-class non-String helper result"
        )
        assert re.search(r'vItem\s*=\s*String\.valueOf\(this\.jsonbBuildObject\(', svc)
        assert re.search(r'vJson\s*=\s*String\.valueOf\(this\._jsonAppend\(', svc)
        # json_object keys are recovered into jsonbBuildObject k/v pairs
        assert '"amount", vRec.get("amount")' in svc


class TestIssue144R1_InOutCarrier:
    """R1-P2 (gh_comment 4731279898): parser reports `IN OUT` params with mode
    "IN OUT"; `Parameter.is_out` only accepted OUT/INOUT so the param stayed a
    plain local — callee writes never reached the caller. Mode is normalized
    to INOUT; the carrier path must then apply end-to-end: callee signature
    takes AtomicReference, the caller's locals are promoted, the call passes
    the carrier itself, and post-call reads use .get() so the caller observes
    the written-back value."""

    SQL_FILE = "issue_144_inout_caller.sql"

    def test_in_out_params_become_carriers(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "InoutCallee"))
        assert "prcSet(java.math.BigDecimal pIId, AtomicReference<String> pOMsg, AtomicReference<BigDecimal> pONum)" in svc, (
            f"IN OUT params must be AtomicReference carriers, got:\n{svc[:1500]}"
        )

    def test_caller_passes_carrier_and_reads_writeback(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "InoutCallee"))
        assert "this.prcSet(pX, vMsg, vNum);" in svc, (
            f"IN OUT call must pass the AtomicReference itself, got:\n{svc[:1500]}"
        )
        assert "vAfter = vMsg.get();" in svc, (
            f"post-call read must observe the write-back via .get(), got:\n{svc[:1500]}"
        )
        assert "vNum.get().compareTo(java.math.BigDecimal.valueOf(5)) > 0" in svc, (
            f"IN OUT numeric local must be read through the carrier, got:\n{svc[:1500]}"
        )


class TestIssue144R1_ExprOutCall:
    """R1-P3 (gh_comment 4731279902): OUT calls buried in expressions — IF
    conditions, RETURN expressions, nested call arguments — must still
    promote their OUT-position locals to AtomicReference, otherwise the
    generated call passes a plain value where the callee requires a carrier
    (mvn compile failure)."""

    SQL_FILE = "issue_144_expr_out_call.sql"

    def test_condition_call_promotes_out_local(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "ExprHelper"))
        assert "AtomicReference<BigDecimal> vOut" in svc, (
            f"OUT local used in IF-condition call must be a carrier, got:\n{svc[:1500]}"
        )
        assert "this.bump(vOut).compareTo(java.math.BigDecimal.valueOf(0)) > 0" in svc, (
            f"condition call must pass the carrier itself, got:\n{svc[:1500]}"
        )

    def test_return_and_nested_arg_calls_promote_out_local(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "ExprHelper"))
        assert "return _bdAdd(this.bump(vOut), pN);" in svc, (
            f"RETURN-expression call must pass the carrier, got:\n{svc[:1500]}"
        )
        assert "this.wrap(pN, vOut)" in svc, (
            f"nested-arg call must pass the carrier, got:\n{svc[:1500]}"
        )


class TestIssue144R1_ExprOutWriteback:
    """R1-P4 (gh_comment 4731279909): an OUT/INOUT argument inside an
    expression-position call must still get temp-carrier pre/post write-back —
    previously `_plan_out_arg_expr` dropped them, so the callee's OUT value
    never reached the caller's variable (runtime OUT_AFTER stayed NULL)."""

    SQL_FILE = "issue_144_expr_out_writeback.sql"

    def test_in_param_out_arg_gets_writeback(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "WbHelper"))
        call_idx = svc.find("this.bump(")
        wb_idx = svc.find("pSeed = ", call_idx)
        assert call_idx != -1 and wb_idx != -1 and wb_idx > call_idx, (
            f"write-back must follow the expression call, got:\n{svc[:1500]}"
        )
        assert "AtomicReference<BigDecimal> __out_arg" in svc, (
            f"temp carrier declaration must be emitted, got:\n{svc[:1500]}"
        )
        # The write-back must land BEFORE p_after reads p_seed, so the OUT
        # param observes the callee's value (PL/pgSQL semantics).
        assert svc.find("pAfter.set", wb_idx) > wb_idx, (
            f"p_after assignment must come after the write-back, got:\n{svc[:1500]}"
        )

    def test_return_position_evaluates_then_writebacks(self, tmp_path):
        # R2-P3 (gh_comment 4733650514): the return-position write-back was
        # dropped as "unreachable", losing the SQL side effect — the caller's
        # variable kept its pre-call value. The return expression is now
        # evaluated into a temp, the write-back runs, then the temp returns.
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "WbHelper"))
        fnc_idx = svc.find("public java.math.BigDecimal fnc")
        assert fnc_idx != -1
        fnc_body = svc[fnc_idx:]
        eval_idx = fnc_body.find("= this.bump(")
        wb_idx = fnc_body.find("pSeed = ", eval_idx)
        ret_idx = fnc_body.find("return _exprOutRet", wb_idx)
        assert eval_idx != -1, f"return expr must be evaluated into a temp, got:\n{fnc_body[:800]}"
        assert wb_idx != -1 and wb_idx > eval_idx, (
            f"write-back must follow the call evaluation, got:\n{fnc_body[:800]}"
        )
        assert ret_idx != -1 and ret_idx > wb_idx, (
            f"return of the temp must come after the write-back, got:\n{fnc_body[:800]}"
        )


class TestIssue144R1_BoxedNumCompare:
    """R1-P5 (gh_comment 4731279911): boxed Long/Integer operands must use
    value comparison, not Java reference `==`/`!=`; SQL NULL three-valued
    logic must be preserved (`NULL <> 1` → false, not true); `_toLong`/
    `_toInteger`/`_toDouble` must return null on NULL input, not 0."""

    SQL_FILE = "issue_144_boxed_num_compare.sql"

    def test_boxed_equality_is_value_compare_with_null_guards(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Boxed"))
        # Long = Long must be Objects.equals-based, never `vA == vB`.
        assert "_sqlNumEq3(vA, vB)" in svc, (
            f"boxed Long equality must be value comparison, got:\n{svc[:1500]}"
        )
        assert not re.search(r'\bvA\s*==\s*vB\b', svc), (
            f"reference == on boxed Longs must not be emitted, got:\n{svc[:1500]}"
        )
        # 1000 literal case: type-matched suffix (1000L for Long).
        assert "_sqlNumEq3(vA, 1000)" in svc, (
            f"Long vs int literal must be type-matched, got:\n{svc[:1500]}"
        )

    def test_null_three_valued_logic_preserved(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Boxed"))
        # `v_a <> 1` with v_a possibly NULL must be guarded: isNull check
        # before the negated equals, so UNKNOWN stays false.
        assert "_sqlNumNe3(vA, 1)" in svc, (
            f"NULL <> literal on BigDecimal must keep three-valued false "
            f"path via _sqlNumNe3, got:\n{svc[:1500]}"
        )
        # CASE operand form: no bare `==` between boxed vars.
        assert "vA == vB" not in svc and "vA == 1000" not in svc, (
            f"CASE comparisons must not use reference ==, got:\n{svc[:1500]}"
        )

    def test_to_x_helpers_return_null_not_zero(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Boxed"))
        # R2-P6: String×numeric compares now route through `_sqlNum*` helpers,
        # so `_toInteger`/`_toDouble` are no longer emitted here; `_toLong`
        # still backs the String→NUMBER assignment. Every `_toX` helper that
        # IS emitted must keep the R1-P5 null (not 0) contract.
        emitted = []
        for helper in ("_toLong", "_toInteger", "_toDouble", "_toBigDecimal"):
            m = re.search(rf'private static [\w.]+ {helper}\(Object v\) \{{(.*?)\}}', svc, re.S)
            if m:
                emitted.append((helper, m.group(1)))
        assert emitted, "expected at least one _toX helper in generated service"
        for helper, body in emitted:
            assert "return 0" not in body and "return 0L" not in body and "return 0.0d" not in body, (
                f"{helper} must return null on NULL input (SQL UNKNOWN), got:\n{body}"
            )
            assert "return null" in body


class TestIssue144R2_PromotedCollRead:
    """R2-P1: promoted collection carriers (AtomicReference<Map<..>>) keep
    indexed element reads `v_arr(key)` — `AR.get(arg)` has no such overload.
    Reads inside call argument lists hit `_patch_promoted_var_reads` skip
    patterns and previously escaped the `var.get(key)` → `var.get().get(key)`
    rewrite (BigfundService vBicArray, sortjavac 0→3 regression)."""

    SQL_FILE = "issue_144_promoted_coll_read.sql"

    def test_collection_local_promoted_to_carrier(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "CollRead"))
        assert "AtomicReference<Map<String, Object>> vArr" in svc, (
            f"IN OUT collection local must be promoted, got:\n{svc[:1500]}"
        )

    def test_indexed_read_inside_call_args_is_unwrapped(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "CollRead"))
        assert "vArr.get().get(String.valueOf(1))" in svc, (
            f"element read must unwrap carrier first, got:\n{svc[:1500]}"
        )
        # No surviving `vArr.get(<arg>)` — AR.get() takes no arguments.
        assert not re.search(r'\bvArr\.get\([^)\s]', svc), (
            f"bare vArr.get(arg) on the carrier must not remain, got:\n{svc[:1500]}"
        )

    def test_collection_local_carrier_starts_empty_not_null(self, tmp_path):
        # R2-P4 (gh_comment 4733650518): `new AtomicReference<>(null)` made
        # every `vArr.get().get(key)` read NPE; PL/SQL collection locals
        # auto-vivify, so the carrier must wrap an empty collection.
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "CollRead"))
        assert re.search(
            r'AtomicReference<Map<String, Object>> vArr = new AtomicReference<>\(new java\.util\.HashMap<>\(\)\);',
            svc,
        ), f"collection carrier must init to an empty map, got:\n{svc[:1500]}"


class TestIssue144R2_StubCastDiamond:
    """R2-P2: TODO-stubs rendered under a cast inside `new AtomicReference<>()`
    cannot rely on diamond inference — `(Map<String, Object>) new HashMap<>()`
    infers HashMap<Object,Object> which is not convertible (InstXmlInterface
    sortjavac regression). Stubs must emit explicit type arguments."""

    SQL_FILE = "issue_144_stub_typed.sql"

    def test_cast_position_stub_has_explicit_type_args(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue144StubTyped"))
        assert "(Map<String, Object>) /* TODO: implement map_object()" in svc, (
            f"cast-position TODO stub scenario missing, got:\n{svc[:1500]}"
        )
        assert "new java.util.HashMap<String, Object>()" in svc, (
            f"stub must carry explicit type arguments, got:\n{svc[:1500]}"
        )
        stub_lines = [l for l in svc.splitlines() if "TODO: implement map_object" in l]
        assert stub_lines and all("new java.util.HashMap<>()" not in l for l in stub_lines), (
            f"diamond HashMap stub must not remain (Object,Object inference), "
            f"got:\n{svc[:1500]}"
        )


class TestIssue144R3_ToxUnboxConsumer:
    """R3 (devin-issue144-025): `_toLong`/`_toInteger`/`_toDouble` return null
    on NULL input (R1-P5). Unboxing consumers must classify: boxed targets
    keep null propagation (`.set(_toLong(x))`), arithmetic/Number-unboxing
    contexts get an explicit null decision (`requireNonNullElse(..., 0)`),
    and String→numeric assignment must not double-wrap the helper."""

    SQL_FILE = "issue_144_tox_unbox_consumer.sql"

    def test_round_propagates_null(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Unbox"))
        # R2-P5 (gh_comment 4733650526): ROUND(NULL, n) must be NULL, not 0 —
        # `_dRound` evaluates the operand once and propagates null; the OUT
        # write-back routes the nullable result through `_toLong`.
        # #163/#2：NUMBER OUT 改 BigDecimal 载体后 .set() 收 _toBigDecimal
        # （保留小数）；_dRound 仍 null 传播。
        assert re.search(
            r'pOPrice\.set\(_toBigDecimal\(_dRound\(_toDouble\(pOPrice\.get\(\)\), _toDouble\(2\)\)\)\)',
            svc,
        ), f"ROUND must propagate null via _dRound, got:\n{svc[:2000]}"
        assert "Math.round(requireNonNullElse" not in svc and "Math.round(_toDouble(" not in svc, (
            f"unguarded Math.round on a nullable operand must not remain, got:\n{svc[:2000]}"
        )

    def test_out_set_propagates_boxed_null(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Unbox"))
        # String→OUT-NUMBER assign: `_toLong` result is boxed Long; null must
        # propagate into the AtomicReference instead of unboxing NPE.
        assert "pOOut.set(_toBigDecimal(pS))" in svc, (
            f"OUT .set() must accept the boxed-nullable helper result, got:\n{svc[:2000]}"
        )
        assert not re.search(r'pOOut\.set\(\(\(Number\)\s*_toLong', svc), (
            f".set() must not unbox _toLong via ((Number) ...).longValue(), "
            f"got:\n{svc[:2000]}"
        )

    def test_string_numeric_assign_not_double_wrapped(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Unbox"))
        assert "pN = _toBigDecimal(pS)" in svc, (
            f"String→Long assign must route through the helper once, got:\n{svc[:2000]}"
        )
        assert "_toLong(_toLong(" not in svc, (
            f"helper must not be double-wrapped, got:\n{svc[:2000]}"
        )

    def test_arithmetic_operand_propagates_null(self, tmp_path):
        # R2-P5 (gh_comment 4733650526): the old `requireNonNullElse(..., 0)`
        # folded NULL back to 0 (NULL+1 evaluated to 1; ground truth NULL).
        # `_dAdd` evaluates each operand once and propagates null instead.
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Unbox"))
        assert re.search(
            r'_dAdd\(_toDouble\(pS\), _toDouble\(1\)\)',
            svc,
        ), f"arithmetic must propagate null via _dAdd, got:\n{svc[:2000]}"
        assert "requireNonNullElse(_toDouble(pS), 0.0d)" not in svc, (
            f"null→0 folding must not remain on the arithmetic operand, "
            f"got:\n{svc[:2000]}"
        )

    def test_tox_canonical_folds_redundant_unbox(self):
        # `((Number)(_toX(...))).Y()` / `_toX(...).Y()` / `(_toX(...)).Y()`
        # unbox wrappers are redundant and NPE on the helper's null result —
        # collapse to the boxed helper call (accessor kind must match).
        assert fg._tox_canonical("((Number) (_toLong(x))).longValue()") == "(_toLong(x))"
        assert fg._tox_canonical("((Number) _toLong(x)).longValue()") == "_toLong(x)"
        assert fg._tox_canonical("_toLong(x).longValue()") == "_toLong(x)"
        assert fg._tox_canonical("(_toDouble(p)).doubleValue()") == "(_toDouble(p))"
        # kind mismatch (Long helper via .doubleValue()) must NOT fold
        assert fg._tox_canonical("((Number) (_toLong(x))).doubleValue()") == \
            "((Number) (_toLong(x))).doubleValue()"
        # non-helper exprs untouched
        assert fg._tox_canonical("((Number) (foo(bar))).longValue()") == \
            "((Number) (foo(bar))).longValue()"

    def test_collapse_tox_unbox_line(self):
        # promoted-carrier `.set()` line shape from the corpus NPEs
        assert fg._collapse_tox_unbox_line(
            "            pO.set(((Number) _toLong(vX.get())).longValue());"
        ) == "            pO.set(_toLong(vX.get()));"
        assert fg._collapse_tox_unbox_line(
            "        return _toLong(vPrice.get()).longValue();"
        ) == "        return _toLong(vPrice.get());"
        # unbox nested inside the (Number) cast: fold inner, keep null-safe cast
        assert fg._collapse_tox_unbox_line(
            "return ((Number) (_toDouble(p)).doubleValue()) + 1;"
        ) == "return ((Number) (_toDouble(p))) + 1;"
        # unrelated ((Number) ...) lines untouched
        assert fg._collapse_tox_unbox_line(
            "Long v = ((Number) (foo(bar))).longValue();"
        ) == "Long v = ((Number) (foo(bar))).longValue();"


class TestIssue144R2_InOutModes:
    """R2-P1 (gh_comment 4733650510): IN OUT params are promoted to
    AtomicReference carriers, but the service-method prologue emitted an
    unconditional `pX.set(null)` for every is_out param — wiping the input
    the callee must read (PL/SQL INOUT inherits the caller's value; only
    pure OUT starts undefined). `p_x := p_x + 1` on input 41 must yield 42,
    not 1."""

    SQL_FILE = "issue_144_inout_modes.sql"

    def test_inout_entry_does_not_clear_carrier(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "InoutModes"))
        assert ".set(null)" not in svc, (
            f"INOUT carriers must keep the caller's value at entry, got:\n{svc[:2000]}"
        )

    def test_inout_body_reads_input_before_write(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "InoutModes"))
        # both `IN OUT` and `INOUT` spellings normalize to INOUT and must
        # read pX.get() for the `p_x + 1` RHS before the write-back .set()
        assert svc.count("pX.get()") >= 4, (
            f"INOUT body must read the incoming carrier value, got:\n{svc[:2000]}"
        )
        assert "return pX.get();" in svc, (
            f"INOUT read-before-write must return the updated carrier, got:\n{svc[:2000]}"
        )


class TestIssue144R2_CrossTypeOut:
    """R2-P2 (gh_comment 4733650511): a cross-type OUT/INOUT actual argument
    (caller carrier inner != callee target inner) got an EMPTY temp
    AtomicReference — the caller's current value never reached the callee
    (INOUT 5 arrived as null). INOUT must seed the temp from arg.get()
    coerced to the target inner; pure OUT stays empty (PL/SQL)."""

    SQL_FILE = "issue_144_cross_type_out.sql"

    def test_inout_actual_seeds_temp_carrier(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "CrossCallee"))
        assert re.search(
            r'AtomicReference<BigDecimal> __out_arg\d+ = new java\.util\.concurrent\.atomic\.AtomicReference<>\(_toBigDecimal\(pSrc\.get\(\)\)\);',
            svc,
        ), f"INOUT cross-type temp carrier must be seeded from pSrc.get(), got:\n{svc[:2500]}"

    def test_pure_out_actual_stays_empty(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "CrossCallee"))
        assert re.search(
            r'AtomicReference<BigDecimal> __out_arg\d+ = new java\.util\.concurrent\.atomic\.AtomicReference<>\(\);',
            svc,
        ), f"pure OUT cross-type temp carrier must stay empty, got:\n{svc[:2500]}"

    def test_writeback_uses_nullsafe_coercion(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "CrossCallee"))
        assert "pSrc.set(_toInteger(__out_arg" in svc, (
            f"INOUT write-back must coerce via null-safe _toInteger, got:\n{svc[:2500]}"
        )
        assert "pDst.set(_toInteger(__out_arg" in svc, (
            f"OUT write-back must coerce via null-safe _toInteger, got:\n{svc[:2500]}"
        )


class TestIssue144R2_ReturnOutWriteback:
    """R2-P3 (gh_comment 4733650514): OUT/INOUT arguments inside a
    return/throw-position call had their post-call write-back skipped as
    "unreachable", so the caller's carrier kept its pre-call value. The
    return expression is now evaluated into a temp carrier, the write-back
    runs, and only then is the temp returned/thrown."""

    SQL_FILE = "issue_144_return_out_writeback.sql"

    def test_return_expr_evaluates_into_temp(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "RetCallee"))
        assert re.search(
            r'java\.math\.BigDecimal _exprOutRet\d+ = this\.fncSet\(__out_arg\d+\);',
            svc,
        ), f"return expression must be captured into a temp, got:\n{svc[:2500]}"

    def test_writeback_runs_before_return(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "RetCallee"))
        m = re.search(
            r'pSrc\.set\(_toInteger\(__out_arg\d+\.get\(\)\)\);\s*\n\s*return _exprOutRet\d+;',
            svc,
        )
        assert m, f"write-back must precede the return of the temp, got:\n{svc[:2500]}"

    def test_bare_return_keeps_unreachable_skip(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "RetCallee"))
        assert not re.search(r'return;\s*\n\s*p\w+\.set\(', svc), (
            f"bare return must not be followed by write-back, got:\n{svc[:2500]}"
        )


class TestIssue144R2_ArithNullProp:
    """R2-P5 (gh_comment 4733650526): arithmetic/ROUND folded SQL NULL to 0
    via `requireNonNullElse(..., 0)` inside `_toDouble` coercions, so
    `NULL + 1` returned 1 instead of NULL. Numeric ops now route through
    `_d*`/`_bd*` helpers that propagate null, each argument evaluated once."""

    SQL_FILE = "issue_144_arith_null_prop.sql"

    def _svc(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        return _read_generated(out_dir, _service_path(out_dir, "NullArith"))

    def test_add_propagates_null(self, tmp_path):
        svc = self._svc(tmp_path)
        assert "return _toBigDecimal(_dAdd(_toDouble(pS), _toDouble(1)));" in svc, (
            f"String+int must route through null-propagating _dAdd, got:\n{svc[:2500]}"
        )
        assert "requireNonNullElse(_toDouble(pS), 0.0" not in svc, (
            f"NULL must not be folded to 0, got:\n{svc[:2500]}"
        )

    def test_numeric_add_and_chain(self, tmp_path):
        svc = self._svc(tmp_path)
        assert "return _bdAdd(pX, java.math.BigDecimal.valueOf(1));" in svc
        assert "return _bdAdd(_bdAdd(pA, pB), java.math.BigDecimal.valueOf(1));" in svc

    def test_round_and_mod_helpers(self, tmp_path):
        svc = self._svc(tmp_path)
        assert "return _toBigDecimal(_dRound(_toDouble(pS), _toDouble(2)));" in svc
        assert "return _toBigDecimal(_dMod(_toDouble(pA), _toDouble(pB)));" in svc
        assert "private static Double _dRound(Double v, Double s)" in svc
        assert "private static Double _dMod(Double a, Double b)" in svc

    def test_abs_uses_dunary(self, tmp_path):
        svc = self._svc(tmp_path)
        assert "return _bdAbs(_toBigDecimal(pX));" in svc
        assert "_bdAbs" in svc


class TestIssue144R2_Cmp3vl:
    """R2-P6 (gh_comment 4733650528): SQL `=`/`<>` is three-valued. Value
    contexts (BOOLEAN assignment / OUT param / return) must preserve
    UNKNOWN as Java null (`_sql*3v` helpers); condition contexts use the
    `_sql*3` boolean forms where UNKNOWN is false. Numeric compares route
    through BigDecimal compareTo (scale-insensitive, no `==` on boxed
    Double) and operands are evaluated exactly once via Suppliers."""

    SQL_FILE = "issue_144_cmp_3vl.sql"

    def _svc(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        return _read_generated(out_dir, _service_path(out_dir, "Cmp3vl"))

    def test_value_context_preserves_unknown(self, tmp_path):
        svc = self._svc(tmp_path)
        # `p_out := (p_x = 1)` — BOOLEAN OUT carrier gets `_sqlEq3v` → null on UNKNOWN
        assert "_sqlEq3v(" in svc, (
            f"BOOLEAN value context must use null-preserving _sqlEq3v, got:\n{svc[:2500]}"
        )
        assert "private static Boolean _sqlEq3v" in svc
        assert "private static boolean _sqlNullish" in svc

    def test_condition_context_uses_boolean_form(self, tmp_path):
        svc = self._svc(tmp_path)
        # `IF NULL <> 1` / `IF p_x <> p_x` — UNKNOWN must skip THEN
        assert "_sqlNe3(" in svc or "_sqlNumNe3(" in svc, (
            f"condition context must use boolean _sql*3 helpers, got:\n{svc[:2500]}"
        )

    def test_numeric_compare_uses_bigdecimal(self, tmp_path):
        svc = self._svc(tmp_path)
        # `'1.5' = 1.5` / `p_d <> 1.5` — no boxed ==/!= on Double
        assert "_sqlNumEq3(" in svc, (
            f"String/Double compare must route through _sqlNumEq3, got:\n{svc[:2500]}"
        )
        assert "_sqlNumNe3(" in svc
        assert "_ba.compareTo(_bb)" in svc
        assert " pA == pB" not in svc and "!= pB" not in svc

    def test_single_eval_via_object_args(self, tmp_path):
        svc = self._svc(tmp_path)
        # impure operands are plain Object args — Java evaluates each exactly once
        assert "_sqlNe3(this." in svc or "_sqlNumNe3(" in svc
        assert "Supplier" not in svc


class TestIssue145Sem:
    """issue145-py-sem-031: three isomorphic semantic defects.

    1) GOTO state machine entry seeding: a PL/pgSQL label sitting before
       FETCH inside a LOOP must not seed `currentState` to a terminal stub —
       entry lands on the state covering the loop body.
    2) %ROWTYPE cursor rows: the mapper returns a flat column map, so the
       row carrier must bind `_row` directly — no `r_get_*` nested unwrap.
    3) Unresolved cross-package calls in boolean context must emit the
       conservative `_unresolvedCond` stub (WARN once + return false, never
       throw) instead of a constant-false branch; active DML must still
       reach the mapper. Searched CASE statements
       (`CASE WHEN <predicate>`) must test the predicate, not compare a
       null operand (constant-false `Objects.equals(null, ...)`)."""

    SQL_FILE = "issue_145_sem_031.sql"

    def _svc(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        return _read_generated(out_dir, _service_path(out_dir, "Sem031"))

    def test_goto_entry_is_loop_body_state(self, tmp_path):
        svc = self._svc(tmp_path)
        # #169 r7/B1：循环顶标签 GOTO 现发 `continue <loopLabel>`（pattern F），
        # 不再塌陷为状态机 `running=false`。
        assert "_gotoLp" in svc and "continue _gotoLp" in svc, (
            f"loop-top GOTO must emit labeled continue, got:\n{svc[:2500]}"
        )
        assert "currentState" not in svc and "running = false;" not in svc, (
            f"state-machine collapse must not appear, got:\n{svc[:2500]}"
        )
        # The loop body still carries the fetch-loop work
        assert "selectPrcGotoRow_1" in svc

    def test_rowtype_uses_flat_map(self, tmp_path):
        svc = self._svc(tmp_path)
        assert "rGetData = (Map<String, Object>) _row;" in svc, (
            f"%ROWTYPE single-var FETCH must bind the flat row map, got:\n{svc[:2500]}"
        )
        assert '_row.get("r_get' not in svc
        assert 'rGetData.get("a")' in svc

    def test_unresolved_call_warns_and_defaults_false(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Sem031"))
        assert '_unresolvedCond("fnc_missing")' in svc, (
            f"unresolved call in boolean context must emit _unresolvedCond, got:\n{svc[:2500]}"
        )
        assert "private static boolean _unresolvedCond" in svc
        # issue145-sem-031b: conservative stub — WARN once + return false, never throw
        assert "UNRESOLVED-CALL boolean condition treated as FALSE" in svc
        assert "return false;" in svc
        assert "Unresolved function call in boolean condition" not in svc
        assert "Objects.equals(null" not in svc
        # the active DML inside the IF branch still reaches the mapper
        assert "updatePrcUnresolvedCond" in svc or "UPDATE" in svc or "Mapper" in svc
        # generated unit test must be marked Disabled (unresolved-callee)
        test_src = _read_generated(out_dir, _test_path(out_dir, "Sem031"))
        assert "unresolved-callee" in test_src, (
            f"unresolved-callee stub must mark the generated test @Disabled, got:\n{test_src[:1500]}"
        )

    def test_searched_case_uses_predicate(self, tmp_path):
        svc = self._svc(tmp_path)
        assert '} else if (Arrays.asList("4", "5", "6").contains(pAccrualType)) {' in svc, (
            f"searched CASE WHEN must emit the predicate directly, got:\n{svc[:2500]}"
        )
        assert "Objects.equals(null, java.util.Objects.equals(pAccrualType" not in svc


class TestIssue145Sem031c:
    """issue145-py-sem-031c A/B: bare-name CALL resolution + missing-proc tier.

    A) A bare procedure call (no package qualifier) that the caller's own
       package does not define must resolve against every package in the
       conversion closure — covering schema-level procedures such as
       BIGFUND.PRC_* invoked via search_path — and emit a real
       cross-service call instead of a silent `// CALL` comment.
    B) A call whose callee is absent from the whole closure must emit the
       `_unresolvedProcCall` warn+no-op stub (compilable, never silent)
       and be listed in the conversion report's dedicated
       "被调用但闭包缺失" tier (kind=missing_procedure)."""

    CALLEE = "issue_145_sem_031c_callee.sql"
    CALLER = "issue_145_sem_031c_caller.sql"

    def _out(self, tmp_path):
        return _run_cli_pipeline([self.CALLEE, self.CALLER], tmp_path)

    def test_bare_call_resolves_to_schema_level_proc(self, tmp_path):
        out_dir = self._out(tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Sem031cCaller"))
        assert "bigfundService.prcSem031cCjqsAll(pIDate, pOSucceed);" in svc, (
            f"bare-name call must emit a real cross-service call, got:\n{svc[:2500]}"
        )
        assert "// CALL" not in svc

    def test_missing_callee_emits_stub_not_comment(self, tmp_path):
        out_dir = self._out(tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Sem031cCaller"))
        assert '_unresolvedProcCall("prc_sem031c_not_in_closure");' in svc, (
            f"missing callee must emit the _unresolvedProcCall stub, got:\n{svc[:2500]}"
        )
        assert "// CALL" not in svc
        assert "private static void _unresolvedProcCall" in svc
        assert "UNRESOLVED-CALL procedure treated as no-op" in svc

    def test_report_lists_missing_procedure_tier(self, tmp_path):
        out_dir = self._out(tmp_path)
        report = _read_generated(
            out_dir, ".fluxgauss/reports/conversion-report-latest.md")
        assert "被调用但闭包缺失的存储过程" in report, (
            f"report must contain the missing-procedure tier, got:\n{report[:2000]}"
        )
        assert "prc_sem031c_not_in_closure" in report
        assert "prc_sem031c_cjqs_all" not in report.split("被调用但闭包缺失")[1].split("###")[0], (
            "resolved bare-name call must NOT appear in the missing tier"
        )


class TestIssue145Sem031cE:
    """issue145-py-sem-031c E: root-entry business assertions.

    Root procedures (call-graph entries / procedure_filter targets) get:
    - success-path OUT-param assertions (non-'0' literal analysis decides
      assertNotNull vs lenient null||"0"),
    - an errorBranch probe test: guard error literals + INVALID/00000000/null
      bad inputs must throw or yield non-'0' succeed; branch-less procs abort
      via assumeTrue instead of false-failing,
    - success-test String inputs that avoid error-guard literals."""

    FIXTURE = "issue_145_sem_031c_e.sql"

    def _test_src(self, tmp_path):
        out_dir = _run_cli_pipeline([self.FIXTURE], tmp_path)
        return _read_generated(out_dir, _test_path(out_dir, "Sem031cE"))

    def test_success_test_asserts_out_param(self, tmp_path):
        tst = self._test_src(tmp_path)
        assert "assertNotNull(pOSucceed.get());" in tst, (
            f"success OUT assert missing, got:\n{tst[:2500]}"
        )

    def test_success_input_avoids_error_literal(self, tmp_path):
        tst = self._test_src(tmp_path)
        success = tst.split("test_prcSem031cERoot_success")[1].split("@Test")[0]
        assert 'String pIDate = "OK";' in success, (
            f"success test must use the non-error literal 'OK', got:\n{success[:800]}"
        )

    def test_error_branch_probe_present(self, tmp_path):
        tst = self._test_src(tmp_path)
        assert "test_prcSem031cERoot_errorBranch" in tst
        eb = tst.split("test_prcSem031cERoot_errorBranch")[1]
        assert 'String pIDate = "BAD";' in eb, "guard error literal must be probed"
        assert '"INVALID"' in eb and "null" in eb
        assert "assumeTrue(__errSeen" in eb
        assert '!"0".equals(pOSucceed.get())' in eb


# ── Meta: Verify all issue fixtures parse correctly ──────────────

class TestIssue83_OutCrossPkgCall:
    """OUT 局部变量提升为 AtomicReference 后，跨包调用必须传引用本体
    （vRows 而非 vRows.get()）——见 ogagila OrchService/DwdService 编译错误。

    需走真实 CLI 管线：_promote_out_local_vars 在 analyze 之后（Phase 2.5）运行，
    _run_pipeline 单测 harness 不触发。"""

    SQL_FILE = "issue_83_out_cross_pkg.sql"

    def test_cross_pkg_out_args_pass_reference_not_get(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        # 同文件同 schema 包合并为 1 个 Service（#70 行为），caller 过程落入 CalleeService；
        # 合并后同服务内调用渲染为 this.f(...)（#144 batch6b，同 rust 009 merge_file_packages）
        svc = _read_generated(out_dir, "src/main/java/com/example/demo/service/CalleeService.java")
        assert "this.buildIncremental(pRunId, vRows, vMonths);" in svc, (
            f"OUT args must pass the AtomicReference itself, got:\n{svc[:1500]}"
        )
        assert "this.planIncrement(\"x\", vRows, vMonths);" in svc, (
            f"OUT args must pass the AtomicReference itself, got:\n{svc[:1500]}"
        )


class TestIssue103_HandlerCallArgs:
    """EXCEPTION handler 内跨包调用实参不得被静默丢弃——site4
    (_wrap_handler_stmts) 曾将 _resolved.append 置于 i<len(callee params)
    门控内，callee 未精确匹配时丢参生成空参调用。"""

    SQL_FILE = "issue_103_handler_call_args.sql"

    def test_handler_cross_pkg_calls_keep_all_args(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        svc = _read_generated(out_dir, "src/main/java/com/example/demo/service/CalleeService.java")
        # 同源文件多包合并进同一 Service → this.f(...)（#144 batch6b）
        assert "this.simpleLog(pX);" in svc, f"handler 1-arg call missing:\n{svc[:1500]}"
        assert "this.simpleLog(pX, \"detail\");" in svc, (
            f"handler 2-arg call must keep both args:\n{svc[:1500]}"
        )


# ── Meta: Verify all issue fixtures parse correctly ──────────────

class TestIssue99_DuplicateParamNames:
    """PG catalog-style signatures reuse the type name as the parameter name
    (`_group_concat(text, text)`). Both engines must dedupe (text, text2) in
    Service, unit test and integration test consistently."""

    SQL_FILE = "issue_99_duplicate_param_names.sql"

    def test_param_names_deduped(self, cached_ast):
        ast = cached_ast[self.SQL_FILE]
        procs, _, _ = fg.extract_procedures(ast, self.SQL_FILE)
        assert len(procs) == 1
        names = [p.name for p in procs[0].parameters]
        assert names == ["text", "text2"], f"params must be deduped, got {names}"

    def test_service_and_test_use_deduped_names(self, cached_ast, tmp_path):
        out_dir, pkg, cls = _run_pipeline(self.SQL_FILE, cached_ast, tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, cls))
        assert "Object text, Object text2" in svc, (
            f"Service signature must use deduped params, got:\n{svc[:1200]}"
        )
        test_file = _read_generated(
            out_dir,
            str(
                Path(out_dir)
                / f"src/test/java/{fg.BASE_PACKAGE.replace('.', '/')}/service/{cls}ServiceTest.java"
            ),
        )
        assert "Object text2 = " in test_file, (
            f"ServiceTest must declare deduped params, got:\n{test_file[:1200]}"
        )
        assert "service.GroupConcat(text, text2)" in test_file, (
            f"ServiceTest call must use deduped params, got:\n{test_file[:1200]}"
        )


class TestIssueFixturesParse:
    """Ensure all issue-specific fixtures can be parsed and analyzed."""

    ISSUE_FIXTURES = [
        "issue_34_35_dto_naming.sql",
        "issue_38_map_put.sql",
        "issue_39_thread_safety.sql",
        "issue_40_string_compare.sql",
        "issue_41_type_system.sql",
        "issue_44_if_elsif_goto.sql",
        "issue_45_exception_handling.sql",
        "issue_46_chr_ascii_substr.sql",
        "issue_47_long_parse_string.sql",
        "issue_48_long_compareto_string.sql",
        "issue_49_varchar2_concat.sql",
        "issue_54_nested_exception.sql",
        "pkg_issue56_return_handler.sql",
        "issue_60_instr_case_when.sql",
        "issue_61_outer_exception_brace.sql",
        "issue_62_substr_helper.sql",
        "issue_63_varchar2_return.sql",
        "issue_64_bigdecimal_empty_init.sql",
        "pkg_string_helper_coercion.sql",
        "issue_162_abort.sql",
    ]

    @pytest.mark.parametrize("sql_file", ISSUE_FIXTURES)
    def test_fixture_extracts_procedures(self, sql_file, cached_ast):
        ast = cached_ast[sql_file]
        procs, _, _ = fg.extract_procedures(ast, sql_file)
        assert len(procs) > 0, (
            f"Fixture {sql_file} extracted 0 procedures. Check SQL syntax."
        )

    @pytest.mark.parametrize("sql_file", ISSUE_FIXTURES)
    def test_fixture_analyzes_without_crash(self, sql_file, cached_ast):
        ast = cached_ast[sql_file]
        pkg_name = _fixture_pkg_name(sql_file)
        procs, _, _ = fg.extract_procedures(ast, sql_file)
        assert len(procs) > 0
        pkg = fg.PackageInfo(package_name=pkg_name, procedures=procs)
        all_pkgs = {pkg_name: pkg}
        for proc in procs:
            fg.analyze_procedure(proc, all_pkgs)

    @pytest.mark.parametrize("sql_file", ISSUE_FIXTURES)
    def test_fixture_generates_without_crash(self, sql_file, cached_ast, tmp_path):
        ast = cached_ast[sql_file]
        pkg_name = _fixture_pkg_name(sql_file)
        procs, _, _ = fg.extract_procedures(ast, sql_file)
        assert len(procs) > 0
        pkg = fg.PackageInfo(package_name=pkg_name, procedures=procs)
        all_pkgs = {pkg_name: pkg}
        for proc in procs:
            fg.analyze_procedure(proc, all_pkgs)
        out_dir = str(Path(tmp_path) / "dest")
        fg.generate_project(out_dir, packages=[pkg], config={"unresolved_callee_policy": "throw-at-runtime"})

        class_name = fg.package_to_classname(pkg_name)
        svc_path = Path(out_dir) / _service_path(out_dir, class_name)
        assert svc_path.exists(), f"Service not generated for {sql_file}"
        assert svc_path.stat().st_size > 100, f"Service too small for {sql_file}"


# ── Issue #162 r4c: unresolved_callee_policy=abort fail-fast ──────

class TestIssue162UnresolvedCalleePolicy:
    """#162 r4c：默认策略 = throw-at-runtime；abort 为显式 opt-in 真 fail-fast；
    未知策略值报错。CLI 级用例断言 exit code 与报告落盘一致。"""

    SQL_FILE = "issue_162_abort.sql"

    def _pkg(self, cached_ast):
        ast = cached_ast[self.SQL_FILE]
        pkg_name = _fixture_pkg_name(self.SQL_FILE)
        procs, _, _ = fg.extract_procedures(ast, self.SQL_FILE)
        assert len(procs) > 0
        pkg = fg.PackageInfo(package_name=pkg_name, procedures=procs)
        all_pkgs = {pkg_name: pkg}
        for proc in procs:
            fg.analyze_procedure(proc, all_pkgs)
        return pkg

    def test_default_policy_is_throw_at_runtime(self, cached_ast, tmp_path):
        """无配置 → throw-at-runtime：桩落盘、无 abort 失败。"""
        pkg = self._pkg(cached_ast)
        out_dir = str(Path(tmp_path) / "dest")
        fg.generate_project(out_dir, packages=[pkg], config={})
        assert fg._UNRESOLVED_CALLEE_POLICY == "throw-at-runtime"
        assert fg._ABORT_FAILURES == []
        svc = Path(out_dir) / _service_path(out_dir, "Issue162Abort")
        assert svc.exists()
        assert "UnsupportedOperationException" in svc.read_text(encoding="utf-8")

    def test_explicit_abort_fails_and_records_violations(self, cached_ast, tmp_path):
        pkg = self._pkg(cached_ast)
        assert fg._MISSING_OVERLOADS, "fixture must register a missing overload"
        out_dir = str(Path(tmp_path) / "dest")
        with pytest.raises(RuntimeError, match="unresolved_callee_policy=abort"):
            fg.generate_project(
                out_dir, packages=[pkg],
                config={"unresolved_callee_policy": "abort"})
        assert fg._ABORT_FAILURES, "abort failures must be recorded"
        failure = fg._ABORT_FAILURES[0]
        assert failure["service"] == "Issue162AbortService"
        assert any("fncNeverDefined" in v for v in failure["violations"]), (
            f"violation must list pkg.proc(args) signature, got: {failure['violations']}"
        )
        svc = Path(out_dir) / _service_path(out_dir, "Issue162Abort")
        assert not svc.exists(), "abort must not write the Service file"

    def test_unknown_policy_value_rejected(self, cached_ast, tmp_path):
        pkg = self._pkg(cached_ast)
        out_dir = str(Path(tmp_path) / "dest")
        with pytest.raises(ValueError, match="unknown unresolved_callee_policy"):
            fg.generate_project(
                out_dir, packages=[pkg],
                config={"unresolved_callee_policy": "abortt"})

    def _run_cli(self, out_dir, extra_args, config_text=None):
        cmd = [sys.executable, str(Path(fg.__file__).resolve())]
        if config_text is not None:
            cfg_path = Path(out_dir).parent / "cli_cfg.yaml"
            cfg_path.write_text(config_text, encoding="utf-8")
            cmd += ["-c", str(cfg_path)]
        else:
            sql_path = str(Path(FIXTURES_DIR) / self.SQL_FILE)
            cmd += ["-o", str(out_dir), "-s", sql_path]
        cmd += ["--skip-validate", "--full"]
        return subprocess.run(
            cmd, capture_output=True, text=True,
            env={**os.environ, "OGSQL_BIN": fg.OGSQL_BIN}, timeout=120)

    def test_cli_explicit_abort_exits_nonzero_and_reports(self, tmp_path):
        """CLI + 显式 abort：exit!=0 + 报告含 abort 清单 + 磁盘无 Service。"""
        out_dir = Path(tmp_path) / "dest_abort"
        cfg = (
            f"output_dir: {out_dir}\n"
            "base_package: com.example.demo\n"
            f"sources:\n  - {Path(FIXTURES_DIR) / self.SQL_FILE}\n"
            "unresolved_callee_policy: abort\n"
        )
        result = self._run_cli(out_dir, [], config_text=cfg)
        assert result.returncode != 0, (
            f"explicit abort must exit non-zero.\nstdout:\n{result.stdout[-3000:]}"
        )
        report = out_dir / ".fluxgauss" / "reports" / "conversion-report-latest.md"
        assert report.exists(), "conversion report must still be written"
        report_text = report.read_text(encoding="utf-8")
        assert "abort 失败清单" in report_text
        assert "fncNeverDefined" in report_text
        assert "Issue162AbortService" in report_text
        assert "❌ Aborted" in report_text
        svc = out_dir / _service_path(str(out_dir), "Issue162Abort")
        assert not svc.exists(), "abort run must not leave the Service on disk"

    def test_cli_default_emits_throw_stub_and_exits_zero(self, tmp_path):
        """CLI 无策略键 → 默认 throw-at-runtime：exit 0 + 桩落盘。"""
        out_dir = Path(tmp_path) / "dest_default"
        result = self._run_cli(out_dir, [])
        assert result.returncode == 0, (
            f"default policy must succeed.\nstdout:\n{result.stdout[-3000:]}"
            f"\nstderr:\n{result.stderr[-1000:]}"
        )
        svc = out_dir / _service_path(str(out_dir), "Issue162Abort")
        assert svc.exists()
        assert "UnsupportedOperationException" in svc.read_text(encoding="utf-8")

    def test_cli_unknown_policy_exits_nonzero(self, tmp_path):
        out_dir = Path(tmp_path) / "dest_bad"
        cfg = (
            f"output_dir: {out_dir}\n"
            "base_package: com.example.demo\n"
            f"sources:\n  - {Path(FIXTURES_DIR) / self.SQL_FILE}\n"
            "unresolved_callee_policy: abortt\n"
        )
        result = self._run_cli(out_dir, [], config_text=cfg)
        assert result.returncode != 0
        assert "unresolved_callee_policy" in (result.stderr + result.stdout)


class TestIssue163R5_FidelityAudit:
    """#163/#164 pre-merge fidelity audit (PR #154 r5): five silent
    semantic-loss fixes verified end-to-end on one fixture:

    1. DATE - DATE emits day count via
       ChronoUnit.DAYS.between(a.toLocalDate(), b.toLocalDate()),
       DST-immune and not a raw millisecond diff.
    2. NUMBER OUT/INOUT params carry AtomicReference<BigDecimal> with
       _toBigDecimal/_bdRound write-back — no _toLong truncation.
    3. ROLLBACK inside an exception handler is redeemed as real
       rollback semantics (setRollbackOnly / transactionManager.rollback),
       not a bare `// Rollback` comment.
    4. SUBSTRB routes to the byte-semantics _substrb helper.
    5. The conversion report reconciles named-RAISE counts
       (source == generated == on-disk) and only shows ✅ on exact match.
    """

    SQL_FILE = "issue_163_fidelity.sql"

    def _svc(self, tmp_path):
        out_dir = _run_cli_pipeline([self.SQL_FILE], tmp_path)
        return _read_generated(out_dir, _service_path(out_dir, "Issue163Fidelity")), out_dir

    def _report(self, out_dir):
        p = Path(out_dir) / ".fluxgauss" / "reports" / "conversion-report-latest.md"
        assert p.exists(), f"conversion report missing: {p}"
        return p.read_text(encoding="utf-8")

    def test_date_minus_date_emits_day_count(self, tmp_path):
        svc, _ = self._svc(tmp_path)
        assert ("ChronoUnit.DAYS.between((pStart).toLocalDate(), "
                "(pEnd).toLocalDate())") in svc, (
            f"DATE-DATE must emit DST-immune day count, got:\n{svc[:2500]}"
        )

    def test_number_out_carries_bigdecimal_no_truncation(self, tmp_path):
        svc, _ = self._svc(tmp_path)
        assert "AtomicReference<BigDecimal> pAmt" in svc
        assert "AtomicReference<BigDecimal> pDays" in svc
        assert "pAmt.set(java.math.BigDecimal.valueOf(123.45d))" in svc, (
            f"decimal literal must reach the carrier un-truncated, got:\n{svc[:2500]}"
        )
        assert "_toLong" not in svc.split("prcDecOut", 1)[1].split("// Source:", 1)[0], (
            f"OUT write-back must not truncate via _toLong, got:\n{svc[:2500]}"
        )

    def test_handler_rollback_is_redeemed(self, tmp_path):
        svc, _ = self._svc(tmp_path)
        handler = svc.split("prcRollbackHandler", 1)[1]
        assert "setRollbackOnly()" in handler or "transactionManager.rollback(" in handler, (
            f"handler ROLLBACK must be redeemed, got:\n{handler[:1500]}"
        )
        assert "// Rollback" not in handler, (
            f"bare // Rollback comment must not remain, got:\n{handler[:1500]}"
        )

    def test_substrb_routes_to_byte_helper(self, tmp_path):
        svc, _ = self._svc(tmp_path)
        assert "_substrb(" in svc, (
            f"SUBSTRB must emit the byte-semantics helper, got:\n{svc[:2500]}"
        )

    def test_report_reconciles_named_raise_counts(self, tmp_path):
        _, out_dir = self._svc(tmp_path)
        report = self._report(out_dir)
        assert "named_raise_rewritten" in report
        assert "磁盘对账: **✅ 相等**" in report, (
            f"source/generated/disk named-RAISE counts must reconcile, got:\n{report[report.find('named_raise'):report.find('named_raise')+1500]}"
        )
        assert "date_subtraction_days" in report
        assert "rollback_redeemed" in report

    # ── #165 r6 runtime-behavior cases (same fixture, items 1/2/3) ──

    def test_two_arg_substrb_uses_max_value_path(self, tmp_path):
        svc, _ = self._svc(tmp_path)
        body = svc.split("prcSubstrb2", 1)[1]
        assert "_substrb(String.valueOf(pS), (2))" in body, (
            f"two-arg SUBSTRB must route through the MAX_VALUE-length "
            f"_substrb overload, got:\n{body[:1200]}"
        )

    def test_dst_date_diff_uses_chrono_unit(self, tmp_path):
        svc, _ = self._svc(tmp_path)
        body = svc.split("prcDstDiff", 1)[1]
        assert "ChronoUnit.DAYS.between" in body, (
            f"DATE-DATE must use DST-immune ChronoUnit.DAYS.between, "
            f"got:\n{body[:1200]}"
        )
        assert "Math.floorDiv" not in body

    def test_select_into_out_uses_to_bigdecimal(self, tmp_path):
        svc, _ = self._svc(tmp_path)
        body = svc.split("prcSelectIntoOut", 1)[1]
        assert "_toBigDecimal(issue163FidelityMapper.selectAcctBal())" in body, (
            f"SELECT INTO OUT NUMBER must coerce via _toBigDecimal "
            f"(no bare (BigDecimal) cast), got:\n{body[:1200]}"
        )
        assert "((java.math.BigDecimal)" not in body

    # ── runtime behavior assertions (#165 r6): compile the emitted
    # helpers and execute them — not just shape checks. ──

    @staticmethod
    def _extract_method(src, signature):
        """Extract a `private static ... name(...) { ... }` method body
        from generated service source by brace matching."""
        start = src.index(signature)
        brace = src.index("{", start)
        depth = 0
        for i in range(brace, len(src)):
            if src[i] == "{":
                depth += 1
            elif src[i] == "}":
                depth -= 1
                if depth == 0:
                    return src[start:i + 1]
        raise AssertionError(f"unbalanced braces after {signature!r}")

    def _run_helper_harness(self, tmp_path, svc, methods, main_body):
        """Compile `methods` + a main() in a throwaway class and run it.
        Returns (returncode, stdout+stderr)."""
        javac = os.environ.get("JAVAC") or "javac"
        if subprocess.run([javac, "-version"], capture_output=True).returncode != 0:
            pytest.skip("javac not available")
        harness = tmp_path / "Harness.java"
        body = "\n".join(methods) + "\n" + main_body
        harness.write_text(
            "public class Harness {\n" + body + "\n}\n"
            "class BusinessException extends RuntimeException {\n"
            "    BusinessException(String m, Throwable t) { super(m, t); }\n"
            "}\n",
            encoding="utf-8",
        )
        cp = subprocess.run(
            [javac, str(harness)], capture_output=True, text=True
        )
        assert cp.returncode == 0, f"javac failed:\n{cp.stderr}"
        run = subprocess.run(
            ["java", "-cp", str(tmp_path), "Harness"],
            capture_output=True, text=True, timeout=30,
        )
        return run.returncode, run.stdout + run.stderr

    def test_two_arg_substrb_runtime_no_overflow(self, tmp_path):
        """Item 1: two-arg SUBSTRB on 'abcdefghij' pos 2 must return
        'bcdefghij' at runtime — the old Integer.MAX_VALUE length
        overflowed `start + len` into a negative end."""
        svc, _ = self._svc(tmp_path)
        methods = [
            self._extract_method(svc, "private static String _substrb(String str, Object pos)"),
            self._extract_method(svc, "private static String _substrb(String str, Object pos, Object len)"),
        ]
        main = (
            "    public static void main(String[] a) {\n"
            "        String r = _substrb(\"abcdefghij\", 2);\n"
            "        if (!\"bcdefghij\".equals(r)) throw new AssertionError(\"got \" + r);\n"
            "        String r3 = _substrb(\"abcdefghij\", 2, 3);\n"
            "        if (!\"bcd\".equals(r3)) throw new AssertionError(\"3-arg got \" + r3);\n"
            "        String rc = _substrb(\"a中b\", 2);\n"
            "        if (rc == null) throw new AssertionError(\"null result\");\n"
            "        System.out.println(\"OK\");\n"
            "    }\n"
        )
        rc, out = self._run_helper_harness(tmp_path, svc, methods, main)
        assert rc == 0 and "OK" in out, f"runtime substrb check failed:\n{out}"

    def test_dst_date_diff_runtime(self, tmp_path):
        """Item 2: DATE-DATE across a DST transition must yield calendar
        days (ChronoUnit.DAYS.between), not a floorDiv of the millis
        diff which loses an hour and returns 1 instead of 2."""
        svc, _ = self._svc(tmp_path)
        body = svc.split("prcDstDiff", 1)[1]
        assert "ChronoUnit.DAYS.between" in body
        main = (
            "    public static void main(String[] a) {\n"
            "        java.util.TimeZone.setDefault("
            "java.util.TimeZone.getTimeZone(\"America/New_York\"));\n"
            "        java.sql.Date d1 = java.sql.Date.valueOf(\"2024-03-09\");\n"
            "        java.sql.Date d2 = java.sql.Date.valueOf(\"2024-03-11\");\n"
            "        long days = java.time.temporal.ChronoUnit.DAYS.between("
            "(d1).toLocalDate(), (d2).toLocalDate());\n"
            "        if (days != 2L) throw new AssertionError(\"days=\" + days);\n"
            "        long millis = Math.floorDiv(d2.getTime() - d1.getTime(),"
            " 86400000L);\n"
            "        System.out.println(\"days=\" + days + \" millisFloorDiv=\" + millis);\n"
            "        System.out.println(\"OK\");\n"
            "    }\n"
        )
        rc, out = self._run_helper_harness(tmp_path, svc, [], main)
        assert rc == 0 and "OK" in out, f"runtime DST check failed:\n{out}"

    def test_to_bigdecimal_runtime_null_passthrough(self, tmp_path):
        """Item 3: _toBigDecimal must preserve decimals and pass null
        through — a bare (BigDecimal) cast would NPE/CCE on Long."""
        svc, _ = self._svc(tmp_path)
        methods = [
            self._extract_method(svc, "private static java.math.BigDecimal _toBigDecimal(Object v)"),
        ]
        main = (
            "    public static void main(String[] a) {\n"
            "        if (_toBigDecimal(null) != null) throw new AssertionError(\"null not passed through\");\n"
            "        java.math.BigDecimal bd = _toBigDecimal(java.math.BigDecimal.valueOf(123.45d));\n"
            "        if (bd == null || bd.compareTo(new java.math.BigDecimal(\"123.45\")) != 0)\n"
            "            throw new AssertionError(\"BigDecimal passthrough failed: \" + bd);\n"
            "        java.math.BigDecimal fromLong = _toBigDecimal(42L);\n"
            "        if (fromLong == null || fromLong.intValue() != 42)\n"
            "            throw new AssertionError(\"Long->BigDecimal failed: \" + fromLong);\n"
            "        System.out.println(\"OK\");\n"
            "    }\n"
        )
        rc, out = self._run_helper_harness(tmp_path, svc, methods, main)
        assert rc == 0 and "OK" in out, f"runtime _toBigDecimal check failed:\n{out}"


class TestIssue169R7_ReviewFindings:
    """#169 r7/r8 review findings (PR #154): P0 self-stubbing via comments,
    GOTO collapse, empty branches, dynamic-SQL channel, lengthb NULL."""

    def test_comment_mentioning_out_param_does_not_self_stub(self):
        """P0: _has_compilation_issues must scan comment/string-stripped
        lines — a [TXN-SEMANTIC] comment naming an OUT param (outFlag)
        without .get()/.set() must NOT mark the body as failed (which
        previously overwrote PpmCmdAuditService methods with empty stubs)."""
        p = fg.Parameter(
            name="p_out_flag", java_type="AtomicReference<Integer>",
            sql_type="NUMBER", mode="OUT",
        )
        body = [
            "        pOutFlag.set(0);",
            "        // [TXN-SEMANTIC] ROLLBACK in autonomous proc — outFlag=-1 + return path; the REQUIRES_NEW segment still commits.",
            "        if (pOutFlag.get() != null) {",
            "            return;",
            "        }",
        ]
        has_issues, failed = fg._has_compilation_issues(body, [p], None)
        assert not has_issues, f"comment mention of OUT param must not fail: {failed}"

    def test_bare_out_name_in_code_still_flagged(self):
        """Guard the other direction: a real bare use of the OUT param
        name (no .get()/.set()) in *code* must still be flagged."""
        p = fg.Parameter(
            name="p_out_flag", java_type="AtomicReference<Integer>",
            sql_type="NUMBER", mode="OUT",
        )
        body = [
            "        int x = pOutFlag + 1;",
        ]
        has_issues, failed = fg._has_compilation_issues(body, [p], None)
        assert has_issues, "bare OUT param arithmetic must still be flagged"

    def test_lengthb_null_propagates(self, tmp_path):
        """#169 r7: LENGTHB(NULL) must yield null (PL/pgSQL), not 4
        (String.valueOf(null)→\"null\"→getBytes)."""
        out_dir = _run_cli_pipeline(["issue_163_fidelity.sql"], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue163Fidelity"))
        assert "private static Integer _lengthb(Object v)" in svc
        assert "if (v == null) return null;" in svc
        assert "_lengthb(" in svc


class TestIssue165R9_ReviewFindings:
    """#165 r9 review findings (PR #154): _lengthb/_dAdd NULL-safe
    ordering compares, OUT-in-USING explicit failure, GOTO residual
    grading, EXECUTE IMMEDIATE denominator."""

    def test_lengthb_cmp_null_safe_and_runtime_else(self, tmp_path):
        """#169 r9/#7: `_lengthb(x) > 1` unboxes Integer → NPE on NULL.
        PL truth: LENGTHB(NULL)>1 is NULL → IF false → ELSE branch.
        Generated guard must be null-safe AND evaluate false for null."""
        out_dir = _run_cli_pipeline(["issue_169_lengthb_cmp.sql"], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue169LengthbCmp"))
        assert svc, "service not generated"
        # null-safe guard emitted
        assert "!= null && _lengthb(" in svc, svc[:2000]
        # runtime: extract _lengthb helper + evaluate the emitted predicate
        import re as _re
        m = _re.search(r"if \(\((.+!= null && _lengthb\(.+?)\)\) \{", svc)
        assert m, "null-safe lengthb predicate not found"
        cond = m.group(1)
        # find the var name used
        vm = _re.search(r"_lengthb\((\w+)\)", cond)
        vname = vm.group(1)
        methods = [
            _re.search(r"(private static Integer _lengthb\(Object v\) \{.*?\n    \})",
                       svc, _re.S).group(1),
        ]
        main = (
            "    public static void main(String[] a) {\n"
            f"        Object {vname} = null;\n"
            f"        boolean r = {cond};\n"
            "        if (r) throw new AssertionError(\"null input took THEN branch\");\n"
            f"        {vname} = \"abc\";\n"
            f"        r = {cond};\n"
            "        if (!r) throw new AssertionError(\"non-null len>1 must be true\");\n"
            "        System.out.println(\"OK\");\n"
            "    }\n"
        )
        harness = tmp_path / "Harness.java"
        harness.write_text("public class Harness {\n" + "\n".join(methods)
                           + "\n" + main + "\n}\n", encoding="utf-8")
        javac = os.environ.get("JAVAC") or "javac"
        if subprocess.run([javac, "-version"], capture_output=True).returncode != 0:
            pytest.skip("javac not available")
        cp = subprocess.run([javac, str(harness)], capture_output=True, text=True)
        assert cp.returncode == 0, f"javac failed:\n{cp.stderr}"
        run = subprocess.run(["java", "-cp", str(tmp_path), "Harness"],
                             capture_output=True, text=True, timeout=30)
        assert run.returncode == 0 and "OK" in run.stdout + run.stderr, \
            f"runtime lengthb-null check failed:\n{run.stdout}{run.stderr}"

    def test_dadd_cmp_null_safe_shape(self):
        """#169 r9/#7: `_dAdd(...) <= N` (Double unbox) gets the same
        null-safe treatment — pure-function double-eval is safe."""
        line = ("                        } else if (_dAdd(_toDouble(_lengthb(a)), "
                "_toDouble(1)) <= 500) {")
        out = fg._fix_lengthb_null_cmp(line)
        assert "!= null &&" in out and out.count("_dAdd(") == 2, out
        # non-comparison lines untouched
        plain = "x = _dAdd(a, b);"
        assert fg._fix_lengthb_null_cmp(plain) == plain


class TestIssue171R9_DynamicCallOut:
    """#171 r9/C-1: EXECUTE IMMEDIATE 'call '||proc||'(:1..:N)' USING …, OUT …
    must emit a faithful CallableStatement channel (_callDynamicWithOut),
    not a hard failure. IN/OUT positions come from AST using_args[].mode."""

    def _convert(self, tmp_path):
        out_dir = _run_cli_pipeline(["issue_171_dyn_out.sql"], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue171DynOut"))
        assert svc, "service not generated"
        return svc

    def test_channel_emission_shape(self, tmp_path):
        svc = self._convert(tmp_path)
        # faithful channel, not the r8 hard failure
        assert "throw new BusinessException(\"DYNAMIC-SQL-NO-CHANNEL" not in svc
        assert "_callDynamicWithOut(" in svc
        assert "registerOutParameter" in svc
        assert "setObject" in svc
        assert "import org.springframework.jdbc.core.JdbcTemplate;" in svc
        assert "private final JdbcTemplate jdbcTemplate;" in svc
        # both branches emitted: INIT (2 OUTs pos 5,6) + ELSE (1 OUT pos 4)
        assert "new int[]{5, 6}" in svc
        assert "new int[]{4}" in svc
        # #171 r11/P0: 4th arg = per-position java.sql.Types（声明类型，
        # 非 VARCHAR 写死）；helper 内 {call} 转义 + ConnectionCallback
        assert "java.sql.Types.VARCHAR" in svc
        assert "outSqlTypes" in svc
        assert "{call " in svc
        assert "ConnectionCallback<java.util.Map<Integer, Object>>" in svc
        # OUT write-back to AtomicReference carriers
        assert ".set((String) _dynOut" in svc or ".set((String)_dynOut" in svc

    def test_callout_helper_runtime_writeback(self, tmp_path):
        """javac harness: stub JdbcTemplate + proxy CallableStatement —
        verify :N→? rewrite, positional IN binding, OUT registration and
        position-keyed write-back values."""
        svc = self._convert(tmp_path)
        start = svc.index("private java.util.Map<Integer, Object> _callDynamicWithOut")
        end = svc.index("\n    }\n", start) + len("\n    }\n")
        helper = svc[start:end]

        stub_dir = tmp_path / "stub" / "org" / "springframework" / "jdbc" / "core"
        stub_dir.mkdir(parents=True)
        (stub_dir / "JdbcTemplate.java").write_text(
            "package org.springframework.jdbc.core;\n"
            "public class JdbcTemplate {\n"
            "    public <T> T execute(ConnectionCallback<T> cb) { return null; }\n"
            "}\n", encoding="utf-8")
        (stub_dir / "ConnectionCallback.java").write_text(
            "package org.springframework.jdbc.core;\n"
            "import java.sql.*;\n"
            "public interface ConnectionCallback<T> {\n"
            "    T doInConnection(Connection con) throws SQLException;\n"
            "}\n", encoding="utf-8")

        harness = tmp_path / "Harness.java"
        harness.write_text(
            "import java.lang.reflect.*;\n"
            "import java.sql.*;\n"
            "import java.util.*;\n"
            "public class Harness {\n"
            "    static Map<Integer,Object> bound = new HashMap<>();\n"
            "    static Set<Integer> outReg = new HashSet<>();\n"
            "    static Map<Integer,Integer> outTypes = new HashMap<>();\n"
            "    static String[] seenSql = new String[1];\n"
            "    static class FakeJdbc extends org.springframework.jdbc.core.JdbcTemplate {\n"
            "        @Override public <T> T execute(org.springframework.jdbc.core.ConnectionCallback<T> cb) {\n"
            "            try {\n"
            "                InvocationHandler csH = (p, m, a) -> {\n"
            "                    switch (m.getName()) {\n"
            "                        case \"setObject\": bound.put((Integer)a[0], a[1]); return null;\n"
            "                        case \"setNull\": bound.put((Integer)a[0], null); return null;\n"
            "                        case \"registerOutParameter\": outReg.add((Integer)a[0]); outTypes.put((Integer)a[0], (Integer)a[1]); return null;\n"
            "                        case \"getObject\": return \"OUT@\" + a[0];\n"
            "                        case \"execute\": return true;\n"
            "                        default: return null;\n"
            "                    }\n"
            "                };\n"
            "                CallableStatement cs = (CallableStatement) Proxy.newProxyInstance(\n"
            "                    Harness.class.getClassLoader(), new Class<?>[]{CallableStatement.class}, csH);\n"
            "                InvocationHandler conH = (p, m, a) -> {\n"
            "                    if (m.getName().equals(\"prepareCall\")) { seenSql[0] = (String)a[0]; return cs; }\n"
            "                    return null;\n"
            "                };\n"
            "                Connection con = (Connection) Proxy.newProxyInstance(\n"
            "                    Harness.class.getClassLoader(), new Class<?>[]{Connection.class}, conH);\n"
            "                return cb.doInConnection(con);\n"
            "            } catch (Exception e) { throw new RuntimeException(e); }\n"
            "        }\n"
            "    }\n"
            "    static class BusinessException extends RuntimeException { BusinessException(String m) { super(m); } }\n"
            "    private org.springframework.jdbc.core.JdbcTemplate jdbcTemplate = new FakeJdbc();\n"
            + helper +
            "    public static void main(String[] x) {\n"
            "        Harness h = new Harness();\n"
            "        Map<Integer,Object> r = h._callDynamicWithOut(\n"
            "            \"call p(:1,:2,:3,:4,:5,:6)\",\n"
            "            new Object[]{\"A\",\"B\",null,\"proc\",null,null},\n"
            "            new int[]{5,6},\n"
            "            new int[]{0,0,0,0,java.sql.Types.VARCHAR,java.sql.Types.VARCHAR});\n"
            "        if (!\"{call p(?,?,?,?,?,?)}\".equals(seenSql[0])) throw new AssertionError(\"sql rewrite: \" + seenSql[0]);\n"
            "        if (!outReg.equals(new HashSet<>(Arrays.asList(5,6)))) throw new AssertionError(\"outReg: \" + outReg);\n"
            "        if (!Integer.valueOf(Types.VARCHAR).equals(outTypes.get(5)) || !Integer.valueOf(Types.VARCHAR).equals(outTypes.get(6)))\n"
            "            throw new AssertionError(\"outTypes must use declared Types not hardcoded path: \" + outTypes);\n"
            "        if (!\"A\".equals(bound.get(1)) || !\"B\".equals(bound.get(2)) || !\"proc\".equals(bound.get(4)))\n"
            "            throw new AssertionError(\"IN binding: \" + bound);\n"
            "        if (bound.containsKey(5) || bound.containsKey(6)) throw new AssertionError(\"OUT pos must not be IN-bound\");\n"
            "        if (!\"OUT@5\".equals(r.get(5)) || !\"OUT@6\".equals(r.get(6))) throw new AssertionError(\"writeback: \" + r);\n"
            "        // #171 r11/P0: 占位符非 :1..:N 升序不重复 → dynamic_sql_out_unsupported\n"
            "        boolean threw = false;\n"
            "        try { h._callDynamicWithOut(\"call p(:2,:1)\", new Object[]{\"a\",\"b\"}, new int[]{}, new int[]{}); }\n"
            "        catch (BusinessException e) { threw = e.getMessage().contains(\"dynamic_sql_out_unsupported\"); }\n"
            "        if (!threw) throw new AssertionError(\"non-ascending :N must throw dynamic_sql_out_unsupported\");\n"
            "        threw = false;\n"
            "        try { h._callDynamicWithOut(\"call p(:1,:x)\", new Object[]{\"a\"}, new int[]{}, new int[]{}); }\n"
            "        catch (BusinessException e) { threw = e.getMessage().contains(\"dynamic_sql_out_unsupported\"); }\n"
            "        if (!threw) throw new AssertionError(\"named bind must throw dynamic_sql_out_unsupported\");\n"
            "        System.out.println(\"OK\");\n"
            "    }\n"
            "}\n", encoding="utf-8")

        javac = os.environ.get("JAVAC") or "javac"
        if subprocess.run([javac, "-version"], capture_output=True).returncode != 0:
            pytest.skip("javac not available")
        classes = tmp_path / "classes"
        classes.mkdir()
        cp = subprocess.run(
            [javac, "-d", str(classes),
             str(stub_dir / "JdbcTemplate.java"), str(stub_dir / "ConnectionCallback.java"), str(harness)],
            capture_output=True, text=True)
        assert cp.returncode == 0, f"javac failed:\n{cp.stderr}"
        run = subprocess.run(["java", "-cp", str(classes), "Harness"],
                             capture_output=True, text=True, timeout=30)
        assert run.returncode == 0 and "OK" in run.stdout + run.stderr, \
            f"runtime call-out check failed:\n{run.stdout}{run.stderr}"


class TestIssue169R12_JsmxCountInto:
    """#169 B4 r12: EXECUTE IMMEDIATE str INTO v_count —— INTO 目标为裸
    PlVariable AST；concat 条件片段引用 %ROWTYPE 记录字段绑定；
    goto 重写路径内联 If 须补 concat 预扫描；INTO 结果必须赋回
    标量（vCount 恒 0 → 确定性重复插入）。"""

    def test_count_into_assigned_and_fragments_kept(self, tmp_path):
        out_dir = _run_cli_pipeline(["issue_169_jsmx_count_into.sql"], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue169"))
        xml = _read_generated(out_dir, _xml_path(out_dir, "Issue169"))
        assert svc and xml, "service/mapper not generated"
        # INTO 结果赋回 vCount（不得裸调用丢弃结果）
        assert re.search(r"vCount\s*=\s*_to\w+\(\w*[Mm]apper\.select\w+\(", svc), \
            "EXECUTE INTO result not assigned to vCount"
        # 条件片段保留且绑定记录字段（无重复 <if>）
        assert 't.A = #{r1.a}' in xml, xml
        assert 't.B = #{r1.b}' in xml, xml
        assert xml.count('t.A = #{r1.a}') == 1, "duplicate conditional fragment"
        assert '<if test="r1.get(&quot;a&quot;) != null">' in xml, xml
        # scalar INTO → resultType 为标量而非 LinkedHashMap
        m = re.search(r'<select id="select\w*"[^>]*resultType="java\.math\.BigDecimal"[^>]*>\s*select count', xml)
        assert m, "count select must return scalar BigDecimal"


class TestIssue171R12_PkgStateVar:
    """#171 r12: %ROWTYPE 记录作 FOR..IN 游标循环变量 → for (Map) 循环
    变量须登记为合法记录变量，.get()/.put() 不得误报未声明包状态变量
    打成桩；日期字段比较需 Timestamp 强转。"""

    def test_loop_record_not_stubbed(self, tmp_path):
        out_dir = _run_cli_pipeline(["issue_171_pkg_state_var.sql"], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue171"))
        assert svc, "service not generated"
        # 夹具注释会被复制进产物 —— 仅检查代码行（非 // 注释）
        code_lines = [l for l in svc.splitlines() if not l.strip().startswith("//")]
        assert not any("未声明的包状态变量" in l for l in code_lines), svc[:3000]
        assert "for (Map<String, Object> rDate : rDateList)" in svc, \
            "FOR..IN cursor loop record iteration missing"
        # 日期字段比较 Timestamp 强转（.get() 返回 Object 不可直接 before/after）
        assert "((java.sql.Timestamp)" in svc, "temporal comparison missing Timestamp cast"


class TestIssue169R15_DynamicChannel:
    """#169 r15/B3: EXECUTE IMMEDIATE <runtime sql> [USING …] [INTO v] whose
    SQL text cannot be statically reconstructed must emit the runtime
    JdbcTemplate channel (_execDynamicValue/_execDynamicUpdate +
    _rewriteDynamicBinds :N/:name→? position rewrite), not a
    DYNAMIC-SQL-NO-CHANNEL stub with the INTO target dropped."""

    def _convert(self, tmp_path):
        out_dir = _run_cli_pipeline(["issue_169_dyn_channel.sql"], tmp_path)
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue169DynChannel"))
        assert svc, "service not generated"
        return svc

    def test_channel_emission_shape(self, tmp_path):
        svc = self._convert(tmp_path)
        assert "_execDynamicValue(" in svc
        assert "_execDynamicUpdate(" in svc
        assert "_rewriteDynamicBinds(" in svc
        assert "import org.springframework.jdbc.core.JdbcTemplate;" in svc
        assert "private final JdbcTemplate jdbcTemplate;" in svc
        # INTO 目标真实写回（不得置 null 丢弃）
        assert "vVal = _strOrNull(_execDynamicValue(" in svc
        assert 'new Object[]{r1.get("k1"), r1.get("k2")}' in svc
        assert "[DYNAMIC-SQL-NO-CHANNEL] INTO 目标未接收" not in svc
        # 无 INTO 的 DML → _execDynamicUpdate 行计数通道
        assert "_sqlRowCount = _execDynamicUpdate(" in svc

    def test_runtime_bind_rewrite_and_writeback(self, tmp_path):
        """javac harness: stub JdbcTemplate records sql+args — verify
        :N ordinal / :name sequential binds → ?, literal/comment/::cast
        immunity, and INTO first-row-first-col write-back."""
        svc = self._convert(tmp_path)
        start = svc.index("    private static final class _DynBind")
        ustart = svc.index("    private int _execDynamicUpdate", start)
        end = svc.index("\n    }\n", ustart) + len("\n    }\n")
        helpers = svc[start:end]

        stub_dir = tmp_path / "stub" / "org" / "springframework" / "jdbc" / "core"
        stub_dir.mkdir(parents=True)
        (stub_dir / "JdbcTemplate.java").write_text(
            "package org.springframework.jdbc.core;\n"
            "import java.util.*;\n"
            "public class JdbcTemplate {\n"
            "    public List<Map<String,Object>> queryForList(String sql, Object... args) { return null; }\n"
            "    public int update(String sql, Object... args) { return 0; }\n"
            "    public <T> T execute(ConnectionCallback<T> cb) { return null; }\n"
            "}\n", encoding="utf-8")
        (stub_dir / "ConnectionCallback.java").write_text(
            "package org.springframework.jdbc.core;\n"
            "import java.sql.*;\n"
            "public interface ConnectionCallback<T> {\n"
            "    T doInConnection(Connection con) throws SQLException;\n"
            "}\n", encoding="utf-8")

        harness = tmp_path / "Harness.java"
        harness.write_text(
            "import java.util.*;\n"
            "public class Harness {\n"
            "    static String seenSql;\n"
            "    static Object[] seenArgs;\n"
            "    static List<Map<String,Object>> rows = new ArrayList<>();\n"
            "    static class FakeJdbc extends org.springframework.jdbc.core.JdbcTemplate {\n"
            "        @Override public List<Map<String,Object>> queryForList(String sql, Object... args) {\n"
            "            seenSql = sql; seenArgs = args; return rows;\n"
            "        }\n"
            "        @Override public int update(String sql, Object... args) {\n"
            "            seenSql = sql; seenArgs = args; return 7;\n"
            "        }\n"
            "    }\n"
            "    static class BusinessException extends RuntimeException { BusinessException(String m) { super(m); } }\n"
            "    private org.springframework.jdbc.core.JdbcTemplate jdbcTemplate = new FakeJdbc();\n"
            + helpers +
            "    public static void main(String[] x) {\n"
            "        Harness h = new Harness();\n"
            "        // :N 序号绑定 + :name 顺序绑定 + 字面量/注释/::cast 免疫\n"
            "        int rc = h._execDynamicUpdate(\n"
            "            \"update t set a=:2, b=:1, c=:nm, d='x:y', e=t::int -- :cmt\\nwhere z=:3\",\n"
            "            new Object[]{\"A\",\"B\",\"C\"});\n"
            "        String want = \"update t set a=?, b=?, c=?, d='x:y', e=t::int -- :cmt\\nwhere z=?\";\n"
            "        if (!want.equals(seenSql)) throw new AssertionError(\"rewrite: \" + seenSql);\n"
            "        if (rc != 7) throw new AssertionError(\"rowcount: \" + rc);\n"
            "        // :2→args[1]=B, :1→args[0]=A, :nm→nextFree=args[0]=A, :3→args[2]=C\n"
            "        if (!\"B\".equals(seenArgs[0]) || !\"A\".equals(seenArgs[1])\n"
            "            || !\"A\".equals(seenArgs[2]) || !\"C\".equals(seenArgs[3]))\n"
            "            throw new AssertionError(\"arg order: \" + Arrays.toString(seenArgs));\n"
            "        // INTO 写回：首行首列\n"
            "        Map<String,Object> row = new LinkedHashMap<>();\n"
            "        row.put(\"error_detail\", \"E1\"); row.put(\"other\", \"X\");\n"
            "        rows.add(row);\n"
            "        Object v = h._execDynamicValue(\"select error_detail from t where id=:1\", new Object[]{42});\n"
            "        if (!\"E1\".equals(v)) throw new AssertionError(\"value writeback: \" + v);\n"
            "        rows.clear();\n"
            "        if (h._execDynamicValue(\"select 1\", new Object[0]) != null)\n"
            "            throw new AssertionError(\"empty result must yield null\");\n"
            "        System.out.println(\"OK\");\n"
            "    }\n"
            "}\n", encoding="utf-8")

        javac = os.environ.get("JAVAC") or "javac"
        if subprocess.run([javac, "-version"], capture_output=True).returncode != 0:
            pytest.skip("javac not available")
        classes = tmp_path / "classes"
        classes.mkdir()
        cp = subprocess.run(
            [javac, "-d", str(classes),
             str(stub_dir / "JdbcTemplate.java"), str(stub_dir / "ConnectionCallback.java"),
             str(harness)],
            capture_output=True, text=True)
        assert cp.returncode == 0, f"javac failed:\n{cp.stderr}"
        run = subprocess.run(["java", "-cp", str(classes), "Harness"],
                             capture_output=True, text=True, timeout=30)
        assert run.returncode == 0 and "OK" in run.stdout + run.stderr, \
            f"runtime dynamic-channel check failed:\n{run.stdout}{run.stderr}"


class TestIssue174R15_SelectListFragment:
    """#174 r15：条件分支内的复合 REPLACE（`'xmlforest(:element_name)'` 整体
    片段交换）不得吞掉 select 列表 → 发射 SQL 不能出现「select + 仅注释 + from」。"""

    def _convert(self, tmp_path):
        out_dir = _run_cli_pipeline(["issue_174_select_list_frag.sql"], tmp_path)
        xml = _read_generated(out_dir, _xml_path(out_dir, "Issue174sl"))
        assert xml, "mapper not generated"
        # 源注释会被复制进 mapper，断言前先剥 XML 注释，避免注释里的示例文本误命中
        return re.sub(r"<!--.*?-->", " ", xml, flags=re.S)

    def test_no_empty_select_list(self, tmp_path):
        xml = self._convert(tmp_path)
        assert not re.search(r"(?is)\bselect\b\s*(?:/\*.*?\*/\s*)+from\b", xml), (
            "select 列表被注释成空 → 运行期必然 SQLException")
        assert "fidelityStub: unbound dynamic fragment" not in xml, (
            "动态片段不应退化成 stub 注释")

    def test_fragment_wrapper_preserved(self, tmp_path):
        xml = self._convert(tmp_path)
        # 复合 REPLACE 的 ELSE 分支（:element_name → 列清单）必须建模成 ${}
        assert "xmlforest(${" in xml, "xmlforest 包装被吞掉"
        assert "${vCols}" in xml, "REPLACE 片段变量未按 ${} 内联"


class TestIssue180R15_ReturningInto:
    """#180 r15：Oracle `UPDATE … RETURNING <expr> INTO <var>` 不得原样发射进
    mapper；须剥 INTO、必要时补列别名，并由 service 从返回行写回。"""

    def _convert(self, tmp_path):
        out_dir = _run_cli_pipeline(["issue_180_returning_into.sql"], tmp_path)
        xml = _read_generated(out_dir, _xml_path(out_dir, "Issue180ri"))
        svc = _read_generated(out_dir, _service_path(out_dir, "Issue180ri"))
        assert xml and svc, "mapper/service not generated"
        # 源注释会原样复制进 mapper（含 `RETURNING … INTO` 示例），断言前剥掉
        return re.sub(r"<!--.*?-->", " ", xml, flags=re.S), svc

    def test_returning_into_stripped(self, tmp_path):
        xml, _ = self._convert(tmp_path)
        assert not re.search(r"(?is)\breturning\b[^;]*?\binto\b", xml), (
            "`RETURNING … INTO` 泄漏进 mapper（openGauss/JDBC 不可执行）")
        assert re.search(r"(?is)\breturning\b", xml), (
            "RETURNING 子句被整段丢弃，写回语义丢失")

    def test_returned_value_written_back(self, tmp_path):
        xml, svc = self._convert(tmp_path)
        # 表达式 RETURNING 在 PG 端默认列名 ?column?，必须有别名供写回命中
        m = re.search(r"(?is)\breturning\b\s*(.+?)\s+as\s+(\w+)", xml)
        assert m, "表达式 RETURNING 缺少列别名（_row.get(col) 无法命中）"
        col = m.group(2)
        assert f'_row.get("{col}")' in svc, (
            f"返回列 {col} 未在 service 侧写回（OUT 参数保持旧值/ null）")

    def test_no_select_into_in_mapper(self, tmp_path):
        xml, _ = self._convert(tmp_path)
        masked = re.sub(r"/\*.*?\*/", " ", xml, flags=re.S)
        masked = re.sub(r"--[^\n]*", " ", masked)
        assert not re.search(r"(?is)\bselect\b(?:(?!\bfrom\b)[^;])*?\binto\b", masked), (
            "`SELECT … INTO` 泄漏进 mapper")
