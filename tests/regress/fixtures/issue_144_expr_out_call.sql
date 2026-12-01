-- Issue #144 R1-P3 (gh_comment 4731279902): the OUT-promotion walker only
-- inspected direct ProcedureCall/Perform/Assignment-FunctionCall statement
-- shapes. A call buried in an expression — IF condition, RETURN expression,
-- BinaryOp operand, or nested call argument — left its OUT-position local
-- unpromoted, so the generated call passed a plain value where the callee
-- signature requires AtomicReference (mvn compile failure). The walker now
-- scans the full expression AST for FunctionCall/ProcedureCall nodes.

CREATE OR REPLACE PACKAGE pkg_expr_helper IS
    FUNCTION bump(p_x IN OUT NUMBER) RETURN NUMBER;
    FUNCTION wrap(p_a IN NUMBER, p_b IN OUT NUMBER) RETURN NUMBER;
END pkg_expr_helper;
/

CREATE OR REPLACE PACKAGE BODY pkg_expr_helper IS
    FUNCTION bump(p_x IN OUT NUMBER) RETURN NUMBER IS
    BEGIN
        p_x := p_x + 1;
        RETURN p_x;
    END;

    FUNCTION wrap(p_a IN NUMBER, p_b IN OUT NUMBER) RETURN NUMBER IS
    BEGIN
        p_b := p_a * 2;
        RETURN p_b;
    END;
END pkg_expr_helper;
/

CREATE OR REPLACE PACKAGE pkg_expr_out IS
    PROCEDURE prc_cond(p_n IN NUMBER);
    FUNCTION fnc_ret(p_n IN NUMBER) RETURN NUMBER;
END pkg_expr_out;
/

CREATE OR REPLACE PACKAGE BODY pkg_expr_out IS
    PROCEDURE prc_cond(p_n IN NUMBER) IS
        v_out  NUMBER;
        v_flag NUMBER;
    BEGIN
        v_out  := 0;
        v_flag := 0;
        -- OUT call inside an IF condition (BinaryOp operand)
        IF pkg_expr_helper.bump(v_out) > 0 THEN
            v_flag := 1;
        END IF;
        -- OUT call nested inside another call's argument list
        v_flag := pkg_expr_helper.wrap(p_n, v_out);
    END;

    FUNCTION fnc_ret(p_n IN NUMBER) RETURN NUMBER IS
        v_out NUMBER;
    BEGIN
        v_out := 0;
        -- OUT call inside a RETURN expression
        RETURN pkg_expr_helper.bump(v_out) + p_n;
    END;
END pkg_expr_out;
/
