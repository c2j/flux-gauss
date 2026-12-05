"""Quote-balance regression guard for generated Mapper.xml (PR#154 r14).

r13→r14 引入三处落单引号回归（`'...fidelityStub */'` / `nvl(...)' and`），
展开即语法错误且肉眼难发现。本测试对每个 fixture 现转产物做引号状态机
扫描：SQL 文本内 `'` 必须成对（`''` 为转义对，不切换状态），且对全部已
提交 golden/py + golden/ru 的 Mapper.xml.golden 做同样扫描，防止错误
语义被 --regress-save 固化成基线。
"""
import html
import re
from pathlib import Path

import pytest

from tests.regress.conftest import GOLDEN_DIR, _fixture_sql_files, _fixture_pkg_name
from tests.regress.test_golden import _generate_for_package

_STMT_RE = re.compile(r"<(select|insert|update|delete)\b[^>]*>(.*?)</\1>", re.S)


def _unbalanced_spans(text: str) -> list:
    """Return statement bodies whose single quotes are unbalanced.

    `''` inside a literal is an escaped quote (does not toggle state);
    a trailing odd `'` leaves the scanner inside a quote.
    """
    bad = []
    for m in _STMT_RE.finditer(text):
        body = html.unescape(m.group(2))
        in_q = False
        i = 0
        while i < len(body):
            if body[i] == "'":
                if in_q and i + 1 < len(body) and body[i + 1] == "'":
                    i += 2
                    continue
                in_q = not in_q
            i += 1
        if in_q:
            bad.append(m.group(0)[:120])
    return bad


class TestMapperXmlQuoteBalance:
    """Fresh conversion output must have balanced quotes in every DML statement."""

    @pytest.mark.parametrize("sql_file", _fixture_sql_files())
    def test_fresh_output_quote_balance(self, sql_file, cached_ast_by_pkg, tmp_path):
        pkg_name = _fixture_pkg_name(sql_file)
        output = _generate_for_package(sql_file, cached_ast_by_pkg, str(tmp_path))
        xml = output.get("Mapper.xml")
        if xml is None:
            pytest.skip(f"{pkg_name}: no Mapper.xml emitted")
        bad = _unbalanced_spans(xml)
        assert not bad, f"{pkg_name}: unbalanced quotes in {len(bad)} statement(s): {bad[:2]}"


class TestGoldenQuoteBalance:
    """Committed goldens must stay balanced — catches bad baselines at rest."""

    @pytest.mark.parametrize("golden", sorted(Path(GOLDEN_DIR).glob("*/*/Mapper.xml.golden")))
    def test_golden_quote_balance(self, golden):
        bad = _unbalanced_spans(golden.read_text(encoding="utf-8"))
        assert not bad, f"{golden}: unbalanced quotes in {len(bad)} statement(s): {bad[:2]}"
