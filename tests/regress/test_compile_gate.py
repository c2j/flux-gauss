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


def _ogsql_bin() -> str | None:
    """CI exports OGSQL_BIN pointing at the downloaded artifact — honor it
    (and validate it is an executable file) before falling back to PATH."""
    env = os.environ.get("OGSQL_BIN", "").strip()
    if env:
        p = Path(env)
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)
        return None
    return _tool("ogsql")


def _gate_tools() -> dict[str, str]:
    """Resolve the compile-gate toolchain. In CI a missing tool is a hard
    failure (fail-on-skip) — a silently skipped gate is what let R1-P1's
    `((Number) (pN * 2))` regression through review."""
    tools = {"mvn": _tool("mvn"), "java": _tool("java"), "ogsql": _ogsql_bin()}
    missing = [k for k, v in tools.items() if not v]
    if missing and (os.environ.get("CI") or os.environ.get("GITHUB_ACTIONS")):
        pytest.fail(f"compile gate tools missing in CI: {missing}")
    if missing:
        pytest.skip(f"compile gate needs mvn + JDK + ogsql (missing: {missing})")
    return tools  # type: ignore[return-value]


def _compile_error_files(output: str) -> list[str]:
    import re
    files = set()
    for line in output.splitlines():
        if "ERROR" in line and ".java" in line:
            files.update(re.findall(r"(?:^|/)src/main/java/\S*?\.java", line))
    return sorted(files)


def _check_report_status_vs_disk(report_path: Path, dest: Path) -> None:
    """#162 r4c 不变式(3)：mapping 表状态列 ↔ 磁盘 class 文件一致性。

    - `✅` 行：对应 `` `XxxService.method()` `` 的 Service.java 必须存在；
    - `❌ Aborted`/`❌ Missing` 行：对应 Service.java 必须不存在；
    - `⚠️ Stub` 行：Service.java 必须存在（stub 过程仍落盘）。
    """
    import re
    text = report_path.read_text(encoding="utf-8")
    ok_re = re.compile(r"`(\w+Service)\.\w+\(\)`")
    violations = []
    for line in text.splitlines():
        if not line.startswith("|") or "Service." not in line:
            continue
        m = ok_re.search(line)
        if not m:
            continue
        svc = m.group(1)
        svc_file = svc + ".java"
        hits = [p for p in dest.rglob(svc_file)
                if "/service/" in str(p)]
        exists = bool(hits)
        if "| ✅ |" in line and not exists:
            violations.append(f"✅ row but {svc_file} missing on disk: {line[:120]}")
        elif ("❌ Aborted" in line or "❌ Missing" in line) and exists:
            violations.append(f"❌ row but {svc_file} exists on disk: {line[:120]}")
        elif "⚠️ Stub" in line and not exists:
            violations.append(f"⚠️ Stub row but {svc_file} missing on disk: {line[:120]}")
    assert not violations, (
        "report status column inconsistent with disk:\n" + "\n".join(violations[:20])
    )


@pytest.mark.compile_gate
class TestFixtureCorpusCompiles:
    """Every non-excluded fixture's generated Java must compile."""

    def test_fixture_corpus_mvn_compile(self, tmp_path):
        tools = _gate_tools()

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
            # #162 r4c：compile gate 只验证产物可编译 —— 未解析 callee 用
            # throw-at-runtime 桩（编译期合法、运行期显式抛错）；abort 策略的
            # fail-fast 行为由 TestIssue162AbortPolicy 单独覆盖。
            "unresolved_callee_policy": "throw-at-runtime",
        }
        cfg_path = tmp_path / "compile_gate.yaml"
        cfg_path.write_text(yaml.safe_dump(cfg), encoding="utf-8")

        conv = subprocess.run(
            [sys.executable, str(REPO_ROOT / "converter" / "flux_gauss.py"),
             "-c", str(cfg_path), "--skip-validate", "--full"],
            capture_output=True, text=True, cwd=REPO_ROOT,
            env={**os.environ, "OGSQL_BIN": tools["ogsql"]},
            timeout=CONVERT_TIMEOUT,
        )
        assert conv.returncode == 0, (
            f"conversion failed:\n{conv.stdout[-1500:]}\n{conv.stderr[-1500:]}"
        )

        dest = tmp_path / "dest"
        assert (dest / "pom.xml").is_file(), "converter did not emit pom.xml"

        # #162 r4c 不变式(3)：报告 mapping 表状态列 ↔ 磁盘 class 文件一致。
        # 每个 ✅ 行的 java_service 必须有对应 Service.java 落盘；
        # 每个 ❌ Aborted/Missing 行的 Service.java 必须不存在。
        report = dest / ".fluxgauss" / "reports" / "conversion-report-latest.md"
        assert report.is_file(), "conversion report missing"
        _check_report_status_vs_disk(report, dest)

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

    def test_uncompilable_set_is_still_broken_baseline(self, tmp_path):
        """Excluded fixtures must (a) still exist and (b) still break the
        build IN CORPUS CONTEXT — standalone conversion is not equivalent
        (issue_108_cross_pkg_caller compiles alone but fails once merged
        with its sibling fixture's package). Converts ALL fixtures and
        asserts mvn still fails with errors attributable to the excluded
        set; if everything compiles, the exclusions are stale."""
        for name in UNCOMPILABLE_FIXTURES:
            assert (FIXTURES_DIR / name).is_file(), (
                f"{name} listed as uncompilable baseline but fixture is gone — "
                "update UNCOMPILABLE_FIXTURES"
            )

        tools = _gate_tools()
        import yaml
        fixtures = sorted(FIXTURES_DIR.glob("*.sql"))
        assert fixtures, "no fixtures found"
        dest = tmp_path / "dest_all"
        cfg = {
            "output_dir": str(dest),
            "base_package": "com.example.demo",
            "sources": [str(p) for p in fixtures],
            "unresolved_callee_policy": "throw-at-runtime",
        }
        cfg_path = tmp_path / "compile_gate_all.yaml"
        cfg_path.write_text(yaml.safe_dump(cfg), encoding="utf-8")
        conv = subprocess.run(
            [sys.executable, str(REPO_ROOT / "converter" / "flux_gauss.py"),
             "-c", str(cfg_path), "--skip-validate", "--full"],
            capture_output=True, text=True, cwd=REPO_ROOT,
            env={**os.environ, "OGSQL_BIN": tools["ogsql"]},
            timeout=CONVERT_TIMEOUT,
        )
        assert conv.returncode == 0, f"conversion failed:\n{conv.stderr[-800:]}"
        assert (dest / "pom.xml").is_file(), "converter did not emit pom.xml"
        mvn = subprocess.run(
            ["mvn", "compile", "-batch-mode"],
            cwd=dest, capture_output=True, text=True, timeout=MVN_TIMEOUT,
        )
        output = mvn.stdout + mvn.stderr
        assert mvn.returncode != 0 or _compile_error_files(output), (
            "all fixtures now compile — UNCOMPILABLE_FIXTURES is stale, "
            "remove the fixed entries so they rejoin the gate corpus"
        )
        stems = [name[:-4].replace("_", "").lower() for name in UNCOMPILABLE_FIXTURES]
        err_files = _compile_error_files(output)
        assert any(
            any(s in f.replace("_", "").lower() for s in stems) for f in err_files
        ), (
            "mvn failed but no error file maps to an excluded fixture — "
            "the baseline breakage may come from elsewhere; error files: "
            + "\n".join(err_files[:10])
        )
