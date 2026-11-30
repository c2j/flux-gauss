"""
Tests for _expr_to_java and related expression conversion functions.

Covers: ColumnRef, Literal, BinaryOp, FunctionCall, InList, IsNull, Between,
_infer_expr_type, _coerce_java_arg.
"""
import pytest
import converter.flux_gauss as fg


@pytest.fixture
def proc():
    return fg.ProcedureInfo(
        name="pkg_test.proc_a", package="pkg_test", proc_name="proc_a",
        is_function=False, return_type=None, parameters=[],
        body={}, sql_text="",
        local_vars={"x": "Integer", "v_name": "String", "flag": "Boolean",
                     "amount": "java.math.BigDecimal"},
    )


class TestExprToJavaColumnRef:
    def test_simple_var(self):
        result = fg._expr_to_java({"ColumnRef": ["my_var"]})
        assert result == "myVar"

    def test_var_with_proc_type(self, proc):
        result = fg._expr_to_java({"ColumnRef": ["v_name"]}, proc)
        assert result == "vName"

    def test_integer_var(self, proc):
        result = fg._expr_to_java({"ColumnRef": ["x"]}, proc)
        assert result == "x"


class TestExprToJavaLiteral:
    def test_integer(self):
        result = fg._expr_to_java({"Literal": {"Integer": 42}})
        assert result == "42"

    def test_string(self):
        result = fg._expr_to_java({"Literal": {"String": "hello"}})
        assert result == '"hello"'

    def test_null(self):
        result = fg._expr_to_java({"Literal": {"Null": None}})
        assert result == "null"

    def test_float(self, proc):
        result = fg._expr_to_java({"Literal": {"Float": 3.14}}, proc)
        assert "3.14" in result

    def test_boolean_true(self):
        result = fg._expr_to_java({"Literal": {"Boolean": True}})
        assert result == "true"

    def test_boolean_false(self):
        result = fg._expr_to_java({"Literal": {"Boolean": False}})
        assert result == "false"


class TestExprToJavaBinaryOp:
    def test_equality(self, proc):
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "=", "left": {"ColumnRef": ["x"]}, "right": {"Literal": {"Integer": 1}}}},
            proc,
        )
        # x is Integer: boxed-vs-literal must use null-safe strict 3VL
        # Objects.equals (mirrors the Rust engine's boxed comparison path).
        assert result == ("(!java.util.Objects.isNull(x) && !java.util.Objects.isNull(1)"
                          " && java.util.Objects.equals(x, 1))")

    def test_string_concat(self, proc):
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "||", "left": {"Literal": {"String": "a"}}, "right": {"Literal": {"String": "b"}}}},
            proc,
        )
        assert result == '"a" + "b"'

    def test_and(self, proc):
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "AND", "left": {"ColumnRef": ["flag"]}, "right": {"ColumnRef": ["flag"]}}},
            proc,
        )
        assert "&&" in result

    def test_or(self, proc):
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "OR", "left": {"ColumnRef": ["flag"]}, "right": {"ColumnRef": ["flag"]}}},
            proc,
        )
        assert "||" in result

    def test_not_equal(self, proc):
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "<>", "left": {"ColumnRef": ["x"]}, "right": {"Literal": {"Integer": 0}}}},
            proc,
        )
        assert result == ("(!java.util.Objects.isNull(x) && !java.util.Objects.isNull(0)"
                          " && !java.util.Objects.equals(x, 0))")

    def test_greater_than(self, proc):
        result = fg._expr_to_java(
            {"BinaryOp": {"op": ">", "left": {"ColumnRef": ["x"]}, "right": {"Literal": {"Integer": 0}}}},
            proc,
        )
        assert ">" in result


class TestExprToJavaUnaryOp:
    def test_not(self):
        result = fg._expr_to_java({"UnaryOp": {"op": "NOT", "expr": {"ColumnRef": ["flag"]}}})
        assert result == "!flag"

    def test_negation(self, proc):
        result = fg._expr_to_java({"UnaryOp": {"op": "-", "expr": {"ColumnRef": ["x"]}}}, proc)
        assert "-" in result


class TestExprToJavaIsNull:
    def test_is_null(self):
        result = fg._expr_to_java({"IsNull": {"expr": {"ColumnRef": ["x"]}, "negated": False}})
        assert result == "x == null"

    def test_is_not_null(self):
        result = fg._expr_to_java({"IsNull": {"expr": {"ColumnRef": ["x"]}, "negated": True}})
        assert result == "x != null"


class TestExprToJavaInList:
    def test_in_list(self):
        result = fg._expr_to_java(
            {"InList": {"expr": {"ColumnRef": ["status"]}, "list": [{"Literal": {"String": "A"}}, {"Literal": {"String": "B"}}], "negated": False}},
        )
        assert "Arrays.asList" in result
        assert '"A"' in result
        assert '"B"' in result
        assert ".contains(" in result

    def test_not_in(self):
        result = fg._expr_to_java(
            {"InList": {"expr": {"ColumnRef": ["status"]}, "list": [{"Literal": {"String": "A"}}], "negated": True}},
        )
        assert "!" in result


class TestExprToJavaBetween:
    def test_between(self, proc):
        result = fg._expr_to_java(
            {"Between": {"expr": {"ColumnRef": ["x"]}, "low": {"Literal": {"Integer": 1}}, "high": {"Literal": {"Integer": 10}}, "negated": False}},
            proc,
        )
        assert ">=" in result
        assert "<=" in result

    def test_not_between(self, proc):
        result = fg._expr_to_java(
            {"Between": {"expr": {"ColumnRef": ["x"]}, "low": {"Literal": {"Integer": 1}}, "high": {"Literal": {"Integer": 10}}, "negated": True}},
            proc,
        )
        assert "!" in result


class TestExprToJavaFunctionCall:
    def test_upper(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["upper"], "args": [{"ColumnRef": ["v_name"]}]}}, proc,
        )
        assert "toUpperCase" in result

    def test_lower(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["lower"], "args": [{"ColumnRef": ["v_name"]}]}}, proc,
        )
        assert "toLowerCase" in result

    def test_floor(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["floor"], "args": [{"ColumnRef": ["amount"]}]}}, proc,
        )
        assert "Math.floor" in result

    def test_abs(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["abs"], "args": [{"ColumnRef": ["x"]}]}}, proc,
        )
        assert "Math.abs" in result

    def test_length(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["length"], "args": [{"ColumnRef": ["v_name"]}]}}, proc,
        )
        assert ".length()" in result

    def test_instr(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["instr"], "args": [{"ColumnRef": ["v_name"]}, {"Literal": {"String": "."}}]}}, proc,
        )
        assert "indexOf" in result
        assert "+ 1" in result

    def test_nvl(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["nvl"], "args": [{"ColumnRef": ["x"]}, {"Literal": {"Integer": 0}}]}}, proc,
        )
        assert "!=" in result or "? :" in result

    def test_now(self, proc):
        result = fg._expr_to_java({"FunctionCall": {"name": ["now"], "args": []}}, proc)
        assert "System.currentTimeMillis" in result

    def test_gen_random_uuid(self, proc):
        result = fg._expr_to_java({"FunctionCall": {"name": ["gen_random_uuid"], "args": []}}, proc)
        assert "UUID" in result

    def test_coalesce(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["coalesce"], "args": [{"ColumnRef": ["x"]}, {"Literal": {"Integer": 0}}]}}, proc,
        )
        assert "requireNonNullElse" in result or "Objects" in result

    def test_mod(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["mod"], "args": [{"ColumnRef": ["x"]}, {"Literal": {"Integer": 2}}]}}, proc,
        )
        assert "_dMod(" in result

    def test_sqrt(self, proc):
        result = fg._expr_to_java(
            {"FunctionCall": {"name": ["sqrt"], "args": [{"ColumnRef": ["x"]}]}}, proc,
        )
        assert "Math.sqrt" in result

    def test_random(self, proc):
        result = fg._expr_to_java({"FunctionCall": {"name": ["random"], "args": []}}, proc)
        assert "Math.random" in result

    def test_pi(self, proc):
        result = fg._expr_to_java({"FunctionCall": {"name": ["pi"], "args": []}}, proc)
        assert "Math.PI" in result


class TestExtractEpoch:
    def test_extract_epoch_from_timestamp_diff(self):
        proc = fg.ProcedureInfo(
            name="pkg_ads.build_screen_today", package="pkg_ads",
            proc_name="build_screen_today", is_function=False, return_type=None,
            parameters=[], body={}, sql_text="",
            local_vars={"v_t0": "java.sql.Timestamp", "o_ms": "java.math.BigDecimal"},
        )
        ast = {
            "SpecialFunction": {
                "name": "extract",
                "args": [
                    {"ColumnRef": ["EPOCH"]},
                    {"Parenthesized": {"BinaryOp": {
                        "left": {"FunctionCall": {"name": ["clock_timestamp"], "args": []}},
                        "op": "-",
                        "right": {"PlVariable": ["v_t0"]},
                    }}},
                ],
            }
        }
        result = fg._expr_to_java(ast, proc)
        assert "getTime()" in result
        assert "/ 1000.0" in result
        assert "EXTRACT EPOCH" not in result
        assert "LocalDate.parse" not in result

    def test_extract_epoch_from_date(self):
        proc = fg.ProcedureInfo(
            name="pkg_test.proc_a", package="pkg_test", proc_name="proc_a",
            is_function=False, return_type=None, parameters=[], body={}, sql_text="",
            local_vars={"v_d": "java.sql.Date"},
        )
        ast = {"SpecialFunction": {"name": "extract", "args": [
            {"ColumnRef": ["EPOCH"]}, {"ColumnRef": ["v_d"]}]}}
        result = fg._expr_to_java(ast, proc)
        assert "getTime()" in result
        assert "/ 1000.0" in result
        assert "EXTRACT EPOCH" not in result


class TestInferExprType:
    def test_integer_literal(self, proc):
        assert fg._infer_expr_type({"Literal": {"Integer": 42}}, proc) == "Integer"

    def test_string_literal(self, proc):
        assert fg._infer_expr_type({"Literal": {"String": "hi"}}, proc) == "String"

    def test_float_literal(self, proc):
        result = fg._infer_expr_type({"Literal": {"Float": 3.14}}, proc)
        assert result in ("Double", "Float")

    def test_var_from_local_vars(self, proc):
        assert fg._infer_expr_type({"ColumnRef": ["x"]}, proc) == "Integer"
        assert fg._infer_expr_type({"ColumnRef": ["v_name"]}, proc) == "String"

    def test_bd_var(self, proc):
        assert fg._infer_expr_type({"ColumnRef": ["amount"]}, proc) == "java.math.BigDecimal"


class TestCoerceJavaArg:
    def test_empty_to_long(self):
        result = fg._coerce_java_arg("", "Long")
        assert result == "" or "0" in result

    def test_empty_to_integer(self):
        result = fg._coerce_java_arg("", "Integer")
        assert result == "" or "0" in result

    def test_bd_to_string(self):
        result = fg._coerce_java_arg("BigDecimal.valueOf(10)", "String")
        assert ".toString()" in result

    def test_passthrough(self):
        result = fg._coerce_java_arg("someVar", "String")
        assert result == "someVar"

    def test_null_to_long_stays_null(self):
        result = fg._coerce_java_arg("null", "Long")
        assert result == "null"

    def test_get_to_long_null_safe(self):
        result = fg._coerce_java_arg("oRows.get()", "Long")
        assert "== null" in result
        assert "((Number) (null))" not in result

    def test_get_to_integer_null_safe(self):
        result = fg._coerce_java_arg("oRows.get()", "Integer")
        assert "== null" in result


class TestIntervalAndTypeCast:
    def _proc(self):
        return fg.ProcedureInfo(
            name="pkg_orch.run_monthly", package="pkg_orch",
            proc_name="run_monthly", is_function=False, return_type=None,
            parameters=[], body={}, sql_text="",
            local_vars={
                "v_from": "java.sql.Date",
                "p_months_ahead": "Integer",
            },
        )

    def test_date_plus_interval_month(self):
        proc = self._proc()
        ast = {"BinaryOp": {"op": "+", "left": {"ColumnRef": ["v_from"]},
            "right": {"TypeCast": {"type_name": {"Custom": [["interval"], []]}, "expr": {"Literal": {"String": "1 month"}}}}}}
        result = fg._expr_to_java(ast, proc)
        assert "plusMonths" in result
        assert "1 month" not in result

    def test_timestamp_plus_concat_interval(self):
        proc = self._proc()
        ast = {"BinaryOp": {"op": "+",
            "left": {"FunctionCall": {"name": ["date_trunc"], "args": [{"Literal": {"String": "month"}}, {"FunctionCall": {"name": ["now"], "args": []}}]}},
            "right": {"TypeCast": {"type_name": {"Interval": None},
                "expr": {"Parenthesized": {"BinaryOp": {"op": "||",
                    "left": {"Parenthesized": {"BinaryOp": {"op": "+", "left": {"ColumnRef": ["p_months_ahead"]}, "right": {"Literal": {"Integer": 1}}}}},
                    "right": {"Literal": {"String": " month"}}}}}}}}}
        result = fg._expr_to_java(ast, proc)
        assert "plusMonths" in result
        assert " month" not in result

    def test_type_cast_date_on_date_plus_interval(self):
        proc = self._proc()
        ast = {"TypeCast": {"type_name": "Date",
            "expr": {"Parenthesized": {"BinaryOp": {"op": "+", "left": {"ColumnRef": ["v_from"]},
                "right": {"TypeCast": {"type_name": {"Custom": [["interval"], []]}, "expr": {"Literal": {"String": "1 month"}}}}}}}}}
        result = fg._expr_to_java(ast, proc)
        assert "java.sql.Date" in result
        assert "1 month" not in result

    def test_standalone_interval_no_marker_leak(self):
        proc = self._proc()
        ast = {"TypeCast": {"type_name": {"Custom": [["interval"], []]}, "expr": {"Literal": {"String": "1 month"}}}}
        result = fg._expr_to_java(ast, proc)
        assert "__FG_" not in result
        assert "* 30L" in result

    def test_type_cast_date_on_timestamp_diff_no_double_gettime(self):
        proc = fg.ProcedureInfo(
            name="pkg_test.proc_a", package="pkg_test", proc_name="proc_a",
            is_function=False, return_type=None, parameters=[], body={}, sql_text="",
            local_vars={"v_t0": "java.sql.Timestamp"},
        )
        ast = {"TypeCast": {"type_name": "Date",
            "expr": {"Parenthesized": {"BinaryOp": {"op": "-",
                "left": {"FunctionCall": {"name": ["clock_timestamp"], "args": []}},
                "right": {"PlVariable": ["v_t0"]}}}}}}
        result = fg._expr_to_java(ast, proc)
        assert ".getTime()).getTime()" not in result

    def test_date_minus_day_interval(self):
        proc = self._proc()
        ast = {"BinaryOp": {"op": "-", "left": {"ColumnRef": ["v_from"]},
            "right": {"TypeCast": {"type_name": {"Custom": [["interval"], []]}, "expr": {"Literal": {"String": "1 day"}}}}}}
        result = fg._expr_to_java(ast, proc)
        assert "Duration.ofDays" in result
        assert ".toMillis()" in result


class TestBoxedNumCompare:
    """Mirrors Rust expr::boxed_num_kind/boxed_literal — Objects.equals must
    compare equal Java types or `Long = 0` is always false."""

    def _proc_with(self, **local_vars):
        return fg.ProcedureInfo(
            name="pkg_test.proc_a", package="pkg_test", proc_name="proc_a",
            is_function=False, return_type=None, parameters=[], body={}, sql_text="",
            local_vars=local_vars,
        )

    def _eq(self, left_ref, right_lit, proc, op="="):
        return fg._expr_to_java(
            {"BinaryOp": {"op": op, "left": {"ColumnRef": [left_ref]},
                          "right": {"Literal": {"Integer": right_lit}}}},
            proc,
        )

    def test_long_var_equals_int_literal(self):
        proc = self._proc_with(v_flag="Long")
        assert self._eq("v_flag", 0, proc) == (
            "(!java.util.Objects.isNull(vFlag) && !java.util.Objects.isNull(0L)"
            " && java.util.Objects.equals(vFlag, 0L))")

    def test_long_var_not_equals_int_literal(self):
        proc = self._proc_with(v_flag="Long")
        assert self._eq("v_flag", 1, proc, op="!=") == (
            "(!java.util.Objects.isNull(vFlag) && !java.util.Objects.isNull(1L)"
            " && !java.util.Objects.equals(vFlag, 1L))")

    def test_double_and_float_vars_keep_compareto_path(self):
        # Intentional divergence from Rust: Double/Float stay on
        # compareTo/Double.compare because Objects.equals breaks
        # -0.0 == 0.0 (SQL treats them equal, Double.equals does not).
        proc = self._proc_with(v_dbl="Double", v_flt="Float")
        assert self._eq("v_dbl", 0, proc) == "Double.compare(vDbl, Double.valueOf(0)) == 0"
        assert self._eq("v_flt", 0, proc) == "vFlt == Float.valueOf(0)"

    def test_literal_on_left(self):
        proc = self._proc_with(v_flag="Long")
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "=",
                          "left": {"Literal": {"Integer": 3}},
                          "right": {"ColumnRef": ["v_flag"]}}},
            proc,
        )
        assert result == (
            "(!java.util.Objects.isNull(3L) && !java.util.Objects.isNull(vFlag)"
            " && java.util.Objects.equals(3L, vFlag))")

    def test_same_kind_boxed_vars_use_objects_equals(self):
        # `Long == Long` is reference equality — wrong outside Integer cache.
        proc = self._proc_with(v_a="Long", v_b="Long")
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "=",
                          "left": {"ColumnRef": ["v_a"]},
                          "right": {"ColumnRef": ["v_b"]}}},
            proc,
        )
        assert result == (
            "(!java.util.Objects.isNull(vA) && !java.util.Objects.isNull(vB)"
            " && java.util.Objects.equals(vA, vB))")

    def test_mixed_boxed_kinds_nullsafe_widen(self):
        # Long vs Integer var: kinds differ → Integer side is widened to Long
        # via a null-guarded ternary (plain `.longValue()` would NPE under the
        # Objects.isNull guard), then strict 3VL Objects.equals applies.
        proc = self._proc_with(v_a="Long", v_b="Integer")
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "=",
                          "left": {"ColumnRef": ["v_a"]},
                          "right": {"ColumnRef": ["v_b"]}}},
            proc,
        )
        assert "compareTo" not in result
        assert "Objects.equals" in result
        assert "vB == null ? null" in result

    def test_atomic_reference_long_inner_type(self):
        proc = self._proc_with(v_flag="AtomicReference<Long>")
        result = fg._expr_to_java(
            {"BinaryOp": {"op": "=",
                          "left": {"ColumnRef": ["v_flag"]},
                          "right": {"Literal": {"Integer": 0}}}},
            proc,
        )
        assert "Objects.equals" in result and "0L" in result


class TestExprToJavaNoProcContext:
    """proc=None context: package-level variable defaults.

    extract_procedures() evaluates package-var DEFAULT expressions via
    _expr_to_java(default_expr, None) — there is no ProcedureInfo yet.
    Regression: a package var initialized by a type-constructor call
    (e.g. `g_cache t_nested_table := t_nested_table()`) crashed with
    AttributeError on proc.source_file, dropping the whole file.
    """

    def test_unresolved_function_call_no_proc(self):
        expr = {"FunctionCall": {"name": ["t_nested_table"], "args": []}}
        result = fg._expr_to_java(expr, None)
        assert "t_nested_table" in result

    def test_function_call_with_column_ref_arg_no_proc(self):
        expr = {"FunctionCall": {
            "name": ["pkg_fn"],
            "args": [{"ColumnRef": ["v_x"]}],
        }}
        result = fg._expr_to_java(expr, None)
        assert isinstance(result, str)

    def test_infer_expr_type_column_ref_no_proc(self):
        assert fg._infer_expr_type({"ColumnRef": ["v_x"]}, None) == "Object"

    def test_binary_op_add_no_proc(self):
        """BinaryOp read left_type/right_type unconditionally; proc=None must
        not raise UnboundLocalError (package var `g_x := 1+2` case)."""
        expr = {"BinaryOp": {
            "op": "+",
            "left": {"Literal": {"Integer": 1}},
            "right": {"Literal": {"Integer": 2}},
        }}
        result = fg._expr_to_java(expr, None)
        assert result == "_dAdd(_toDouble(1), _toDouble(2))"

    def test_binary_op_concat_no_proc(self):
        expr = {"BinaryOp": {
            "op": "||",
            "left": {"Literal": {"String": "a"}},
            "right": {"Literal": {"String": "b"}},
        }}
        result = fg._expr_to_java(expr, None)
        assert result == '"a" + "b"'

    def test_infer_expr_type_function_call_no_proc(self):
        expr = {"FunctionCall": {
            "name": ["fn"],
            "args": [{"ColumnRef": ["v_x"]}],
        }}
        fg._infer_expr_type(expr, None)  # must not raise

    def test_extract_package_body_var_default_function_call(self):
        """End-to-end: package var with FunctionCall default must not crash
        extract_procedures (previously raised AttributeError)."""
        ast = {"statements": [{"CreatePackageBody": {
            "name": ["pkg_a"],
            "items": [{"Variable": {
                "name": "g_cache",
                "data_type": {"TypeName": "t_nested_table"},
                "default": {"FunctionCall": {"name": ["t_nested_table"], "args": []}},
            }}],
        }}]}
        procs, pkg_vars, _ = fg.extract_procedures(ast, source_file="pkg_a.sql")
        assert "g_cache" in pkg_vars
