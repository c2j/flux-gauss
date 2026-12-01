"""Issue #152：动态 SQL 保真缺陷修复的回归测试。

A. nvl/coalesce 等函数不得落入字符串字面量（`= 'nvl(...)'` 恒不匹配）；
   无法忠实改写的函数调用落成 `NULL /* fidelityStub */` 并计入报告，
   不再静默产出 `/* FunctionCall:x */` 残缺谓词。
B. 绿灯口径四类计数（verified / unverified(disabled) / asserted /
   not-asserted）与按过程聚合的保真信号。
"""
import converter.flux_gauss as fg


def _proc(**kw):
    base = dict(
        name="pkg_test.proc_a", package="pkg_test", proc_name="proc_a",
        is_function=False, return_type=None, parameters=[],
        body={}, sql_text="",
    )
    base.update(kw)
    return fg.ProcedureInfo(**base)


def _concat(*nodes):
    """把节点列表折叠成左结合的 BinaryOp(||) 树。"""
    expr = nodes[0]
    for n in nodes[1:]:
        expr = {"BinaryOp": {"op": "||", "left": expr, "right": n}}
    return expr


def _lit(s):
    return {"Literal": {"String": s}}


def _func(name, *args):
    return {"FunctionCall": {"name": [name], "args": list(args)}}


class TestNvlLiteralDegradation:
    """#152 A：'t.MMBZ = ''' || nvl(x,'0') || ''' and ' 不得生成 '= 'nvl(...'。"""

    def test_nvl_between_quotes_becomes_sql_expression(self):
        proc = _proc()
        expr = _concat(
            _lit("select * from t where t.MMBZ = '"),
            _func("nvl", {"PlVariable": ["mmbz"]}, _lit("0")),
            _lit("' and t.sub_no = '0'"),
        )
        result = fg._reconstruct_sql_from_concat(expr, proc)
        assert result is not None
        template, _params = result
        # 函数必须是裸 SQL 表达式，不得被相邻字面量引号包死
        assert "= nvl(" in template
        assert "'nvl(" not in template
        assert "nvl(#{mmbz}, '0')" in template

    def test_nvl_value_position_without_quotes_unchanged(self):
        proc = _proc()
        expr = _concat(
            _lit("update t set c = "),
            _func("nvl", {"PlVariable": ["mmbz"]}, _lit("0")),
            _lit(" where id = 1"),
        )
        result = fg._reconstruct_sql_from_concat(expr, proc)
        assert result is not None
        template, _params = result
        assert "nvl(#{mmbz}, '0')" in template


class TestFidelityStubFallback:
    """#152 A2：无法忠实改写 → NULL /* fidelityStub */ + 计入 FIDELITY_STUBS。"""

    def test_unknown_function_emits_fidelity_stub(self):
        saved = list(fg.FIDELITY_STUBS)
        fg.FIDELITY_STUBS.clear()
        try:
            proc = _proc()
            expr = _concat(
                _lit("select * from t where "),
                _func("mystery_fn", {"PlVariable": ["x"]}),
                _lit(" = 1"),
            )
            result = fg._reconstruct_sql_from_concat(expr, proc)
            assert result is not None
            template, _params = result
            assert "NULL /* fidelityStub */" in template
            assert "/* FunctionCall:" not in template
            assert any(fn == "mystery_fn" for _pid, fn, _ctx, _src in fg.FIDELITY_STUBS)
        finally:
            fg.FIDELITY_STUBS[:] = saved

    def test_stub_inside_quotes_becomes_bare_null(self):
        """'..' || 未知函数 || '..' 形态：stub 不得被吞进字符串字面量。"""
        saved = list(fg.FIDELITY_STUBS)
        fg.FIDELITY_STUBS.clear()
        try:
            proc = _proc()
            expr = _concat(
                _lit("select f('a','"),
                _func("mystery_fn", {"PlVariable": ["x"]}),
                _lit("') from sys_dummy"),
            )
            result = fg._reconstruct_sql_from_concat(expr, proc)
            assert result is not None
            template, _params = result
            assert "'NULL" not in template
            assert "NULL /* fidelityStub */" in template
        finally:
            fg.FIDELITY_STUBS[:] = saved


class TestCollectionElemIdentifier:
    """#152 A：标识符位置的数组元素访问 arr(idx) → ${ph} 原文替换。"""

    def test_array_elem_column_name(self):
        proc = _proc()
        proc.local_vars["v_colum_key"] = "List<String>"
        expr = _concat(
            _lit("SELECT * FROM t WHERE "),
            _func("v_colum_key", {"PlVariable": ["n"]}),
            _lit(" = 'x'"),
        )
        result = fg._reconstruct_sql_from_concat(expr, proc)
        assert result is not None
        template, _params = result
        assert "${vFuncExpr" in template
        assert "/* FunctionCall:" not in template
        exprs = getattr(proc, "_dot_access_exprs", {})
        assert any(".get(" in v for v in exprs.values())


class TestGreenlightAccounting:
    """#152 B1：四类计数 — disabled 不计 verified，断言判定含 JUnit/Mockito。"""

    def _stats(self, kind="mock"):
        fg.TEST_GREENLIGHT[kind].update(
            {"verified": 0, "unverified_disabled": 0,
             "asserted": 0, "not_asserted": 0, "not_asserted_items": []})
        return fg.TEST_GREENLIGHT[kind]

    def test_disabled_fq_annotation_counted_unverified(self):
        stats = self._stats()
        methods = [
            '    @org.junit.jupiter.api.Disabled("cannot terminate while loop")\n    @Test\n    void test_a() {\n        assertTrue(true);\n    }',
            '    @Test\n    void test_b() {\n        assertEquals(1, 1);\n    }',
            '    @Test\n    void test_c() {\n        service.foo();\n    }',
        ]
        fg._greenlight_account(methods, "mock")
        assert stats["unverified_disabled"] == 1
        assert stats["verified"] == 2
        assert stats["asserted"] == 1
        assert stats["not_asserted"] == 1
        assert stats["not_asserted_items"] == ["test_c"]

    def test_imported_disabled_annotation_counted_unverified(self):
        stats = self._stats("itest")
        methods = [
            '    @Disabled("auto-generated itest cannot terminate while loop")\n    @Test\n    void test_a() {\n    }',
        ]
        fg._greenlight_account(methods, "itest")
        assert stats["unverified_disabled"] == 1
        assert stats["verified"] == 0
