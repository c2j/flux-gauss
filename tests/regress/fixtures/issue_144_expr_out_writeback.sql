-- Issue #144 R1-P4 (gh_comment 4731279909): `_plan_out_arg_expr` dropped the
-- pre/post lines of `_plan_out_arg`, so an OUT/INOUT argument inside an
-- expression-position call was wrapped in an anonymous inline carrier whose
-- write-back was discarded — the caller's variable kept its old value
-- (runtime probe: OUT_AFTER stayed NULL where PL/pgSQL yields the callee's
-- OUT value). Expression calls now record the plan on
-- proc.pending_expr_out_args and `_flush_pending_expr_out_args` splices the
-- temp-carrier declaration before / the write-back after the call line.

CREATE OR REPLACE PACKAGE pkg_wb_helper IS
    FUNCTION bump(p_x IN OUT NUMBER) RETURN NUMBER;
END pkg_wb_helper;
/

CREATE OR REPLACE PACKAGE BODY pkg_wb_helper IS
    FUNCTION bump(p_x IN OUT NUMBER) RETURN NUMBER IS
    BEGIN
        p_x := p_x + 1;
        RETURN p_x;
    END;
END pkg_wb_helper;
/

CREATE OR REPLACE PACKAGE pkg_wb_probe IS
    PROCEDURE prc(p_seed IN NUMBER, p_after OUT NUMBER);
    FUNCTION fnc(p_seed IN NUMBER) RETURN NUMBER;
END pkg_wb_probe;
/

CREATE OR REPLACE PACKAGE BODY pkg_wb_probe IS
    PROCEDURE prc(p_seed IN NUMBER, p_after OUT NUMBER) IS
        v_r NUMBER;
    BEGIN
        v_r := pkg_wb_helper.bump(p_seed);
        -- p_seed is an IN param at an IN OUT position: PL/pgSQL writes the
        -- callee's OUT value back into it, so p_after must see seed + 1.
        p_after := p_seed;
    END;

    FUNCTION fnc(p_seed IN NUMBER) RETURN NUMBER IS
    BEGIN
        -- RETURN-position call: the temp carrier is still declared, but no
        -- write-back line may be emitted (it would be unreachable).
        RETURN pkg_wb_helper.bump(p_seed);
    END;
END pkg_wb_probe;
/
