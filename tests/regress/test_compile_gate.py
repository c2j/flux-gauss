"""Compile gate: the regress fixture corpus must convert to a project that
`mvn compile` accepts (PR #145 review R1-P1 — e.g. `((Number) (pN * 2))`
cast binding produced `Number * int` compile errors that goldens had
frozen).

Converts all fixtures (minus the documented uncompilable baselines below)
into ONE Maven project and requires zero javac errors. Marked
``compile_gate``; needs ogsql + JDK + Maven, skips gracefully without them.
"""
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[2]
FIXTURES_DIR = Path(__file__).resolve().parent / "fixtures"

# Fixtures whose packages emit known-uncompilable code — frozen golden
# baselines for older issues (#46/#63/#72/#99/#108), unrelated to the
# reviewed changes. Verified broken standalone, not collision artifacts.
# If one starts compiling, remove it from this set.
UNCOMPILABLE_FIXTURES = {
    "issue_99_duplicate_param_names.sql": "duplicate-param probe emits {'Parameter': n} literals",
    "issue_108_cross_pkg_caller.sql": "cross-package caller stub gaps",
    "issue_46_chr_ascii_substr.sql": "pkg_issue46_functions CHR/ASCII char<->Integer coercion",
    "issue_63_varchar2_return.sql": "pkg_issue63_ret '+' operand / generic bound",
    "issue_72b_math_string_args.sql": "pkg_issue72b Math.abs/round(String) unresolved",
}

CONVERT_TIMEOUT = 600
MVN_TIMEOUT = 600


def _tool(name: str) -> str | None:
    return shutil.which(name)


def _compile_error_files(output: str) -> list[str]:
    import re
    files = set()
    for line in output.splitlines():
        if "ERROR" in line and ".java" in line:
            files.update(re.findall(r"(?:^|/)src/main/java/\S*?\.java", line))
    return sorted(files)


@pytest.mark.compile_gate
class TestFixtureCorpusCompiles:
    """Every non-excluded fixture's generated Java must compile."""

    def test_fixture_corpus_mvn_compile(self, tmp_path):
        if not (_tool("mvn") and _tool("java") and _tool("ogsql")):
            pytest.skip("compile gate needs mvn + JDK + ogsql on PATH")

        fixtures = sorted(
            p for p in FIXTURES_DIR.glob("*.sql")
            if p.name not in UNCOMPILABLE_FIXTURES
        )
        assert fixtures, "no compilable fixtures found"

        import yaml
        cfg = {
            "output_dir": str(tmp_path / "dest"),
            "base_package": "com.example.demo",
            "sources": [str(p) for p in fixtures],
        }
        cfg_path = tmp_path / "compile_gate.yaml"
        cfg_path.write_text(yaml.safe_dump(cfg), encoding="utf-8")

        conv = subprocess.run(
            [sys.executable, str(REPO_ROOT / "converter" / "flux_gauss.py"),
             "-c", str(cfg_path), "--skip-validate", "--full"],
            capture_output=True, text=True, cwd=REPO_ROOT,
            env={**os.environ, "OGSQL_BIN": _tool("ogsql") or ""},
            timeout=CONVERT_TIMEOUT,
        )
        assert conv.returncode == 0, (
            f"conversion failed:\n{conv.stdout[-1500:]}\n{conv.stderr[-1500:]}"
        )

        dest = tmp_path / "dest"
        assert (dest / "pom.xml").is_file(), "converter did not emit pom.xml"

        mvn = subprocess.run(
            ["mvn", "compile", "-batch-mode"],
            cwd=dest, capture_output=True, text=True, timeout=MVN_TIMEOUT,
        )
        output = mvn.stdout + mvn.stderr
        bad_files = _compile_error_files(output)
        assert mvn.returncode == 0 and not bad_files, (
            f"mvn compile failed for {len(bad_files)} generated files:\n"
            + "\n".join(bad_files[:20])
            + "\n\n" + "\n".join(
                l for l in output.splitlines() if "ERROR" in l and ".java" in l
            )[:3000]
        )

    def test_uncompilable_set_is_still_broken_baseline(self):
        """Every excluded fixture must still exist (guards against silent
        fixture renames leaving the exclusion list stale)."""
        for name in UNCOMPILABLE_FIXTURES:
            assert (FIXTURES_DIR / name).is_file(), (
                f"{name} listed as uncompilable baseline but fixture is gone — "
                "update UNCOMPILABLE_FIXTURES"
            )
