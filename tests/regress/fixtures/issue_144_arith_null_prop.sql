-- Issue #144 R2-P5 (gh_comment 4733650526): `_toLong`/`_toInteger`/
-- `_toDouble` correctly return null on NULL input, but the R3 consumer
-- guards folded that null back to 0 — `NULL + 1` evaluated to 1 and
-- `ROUND(NULL, 2)` to 0, while openGauss ground truth is NULL for both.
-- Arithmetic and numeric functions must PROPAGATE null: the `_d*`/`_bd*`
-- helpers evaluate each operand exactly once and return null when any
-- operand is null; only explicit NVL/COALESCE coalesces.

CREATE OR REPLACE PACKAGE pkg_null_arith IS
    FUNCTION fnc_add_str(p_s VARCHAR2) RETURN NUMBER;
    FUNCTION fnc_add_num(p_x NUMBER) RETURN NUMBER;
    FUNCTION fnc_chain(p_a NUMBER, p_b NUMBER) RETURN NUMBER;
    FUNCTION fnc_round(p_s VARCHAR2) RETURN NUMBER;
    FUNCTION fnc_abs(p_x NUMBER) RETURN NUMBER;
    FUNCTION fnc_mod(p_a NUMBER, p_b NUMBER) RETURN NUMBER;
END pkg_null_arith;
/

CREATE OR REPLACE PACKAGE BODY pkg_null_arith IS
    FUNCTION fnc_add_str(p_s VARCHAR2) RETURN NUMBER IS
    BEGIN
        RETURN p_s + 1;
    END;
    FUNCTION fnc_add_num(p_x NUMBER) RETURN NUMBER IS
    BEGIN
        RETURN p_x + 1;
    END;
    FUNCTION fnc_chain(p_a NUMBER, p_b NUMBER) RETURN NUMBER IS
    BEGIN
        RETURN p_a + p_b + 1;
    END;
    FUNCTION fnc_round(p_s VARCHAR2) RETURN NUMBER IS
    BEGIN
        RETURN ROUND(p_s, 2);
    END;
    FUNCTION fnc_abs(p_x NUMBER) RETURN NUMBER IS
    BEGIN
        RETURN ABS(p_x);
    END;
    FUNCTION fnc_mod(p_a NUMBER, p_b NUMBER) RETURN NUMBER IS
    BEGIN
        RETURN MOD(p_a, p_b);
    END;
END pkg_null_arith;
/
