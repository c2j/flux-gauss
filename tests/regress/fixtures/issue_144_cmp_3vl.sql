-- Issue #144 R2-P6 (gh_comment 4733650526-adjacent / review matrix row):
-- SQL `=`/`<>` is three-valued — `NULL = 1` is UNKNOWN, not false, and
-- `NULL <> 1` in an IF condition must skip the THEN branch. The previous
-- emission folded the compare to a Java boolean (`Objects.equals`,
-- `!=` on boxed numerics, literal `==`), so UNKNOWN became false/true and
-- boxed `Double ==` was a reference compare. Value contexts (assignments,
-- OUT params, returns) must preserve UNKNOWN as Java null via the
-- `_sql*3v` helpers; condition contexts use the `_sql*3` boolean forms.
-- Numeric compares use BigDecimal compareTo so scale does not matter
-- (`'1.5' = 1.50` is true) and operands are evaluated exactly once.

CREATE OR REPLACE PACKAGE pkg_cmp_3vl IS
    FUNCTION fnc_eq_out(p_x NUMBER, p_out OUT BOOLEAN) RETURN NUMBER;
    FUNCTION fnc_ne_iff(p_x NUMBER) RETURN NUMBER;
    FUNCTION fnc_str_dbl(p_s VARCHAR2) RETURN NUMBER;
    FUNCTION fnc_dbl_null(p_d DOUBLE) RETURN NUMBER;
    FUNCTION fnc_lit() RETURN NUMBER;
    FUNCTION fnc_dd(p_a DOUBLE, p_b DOUBLE) RETURN NUMBER;
    FUNCTION fnc_sd(p_s VARCHAR2, p_d DOUBLE) RETURN NUMBER;
    FUNCTION fnc_eq_str(p_s VARCHAR2, p_t VARCHAR2) RETURN NUMBER;
END pkg_cmp_3vl;
/

CREATE OR REPLACE PACKAGE BODY pkg_cmp_3vl IS
    FUNCTION fnc_eq_out(p_x NUMBER, p_out OUT BOOLEAN) RETURN NUMBER IS
    BEGIN
        p_out := (p_x = 1);
        RETURN p_x;
    END;
    FUNCTION fnc_ne_iff(p_x NUMBER) RETURN NUMBER IS
        v_r NUMBER := 0;
    BEGIN
        IF NULL <> 1 THEN
            v_r := 1;
        END IF;
        IF p_x <> p_x THEN
            v_r := v_r + 10;
        END IF;
        -- impure operand (same-package call) must be evaluated exactly once
        IF fnc_lit() <> 5 THEN
            v_r := v_r + 100;
        END IF;
        RETURN v_r;
    END;
    FUNCTION fnc_str_dbl(p_s VARCHAR2) RETURN NUMBER IS
    BEGIN
        IF p_s = 1.5 THEN
            RETURN 1;
        END IF;
        RETURN 0;
    END;
    FUNCTION fnc_dbl_null(p_d DOUBLE) RETURN NUMBER IS
    BEGIN
        IF p_d <> 1.5 THEN
            RETURN 1;
        END IF;
        RETURN 0;
    END;
    FUNCTION fnc_lit() RETURN NUMBER IS
    BEGIN
        IF '1.5' = 1.5 THEN RETURN 1; END IF;
        IF 'x' <> 2.5 THEN RETURN 2; END IF;
        RETURN 0;
    END;
    FUNCTION fnc_dd(p_a DOUBLE, p_b DOUBLE) RETURN NUMBER IS
    BEGIN
        IF p_a = p_b THEN RETURN 1; END IF;
        IF p_a <> p_b THEN RETURN 2; END IF;
        RETURN 0;
    END;
    FUNCTION fnc_sd(p_s VARCHAR2, p_d DOUBLE) RETURN NUMBER IS
    BEGIN
        IF p_s = p_d THEN RETURN 1; END IF;
        RETURN 0;
    END;
    FUNCTION fnc_eq_str(p_s VARCHAR2, p_t VARCHAR2) RETURN NUMBER IS
        v_b BOOLEAN;
    BEGIN
        v_b := (p_s = p_t);
        IF v_b IS NULL THEN
            RETURN -1;
        END IF;
        IF v_b THEN
            RETURN 1;
        END IF;
        RETURN 0;
    END;
END pkg_cmp_3vl;
/
