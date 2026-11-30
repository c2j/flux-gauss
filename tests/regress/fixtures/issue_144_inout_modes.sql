-- Issue #144 R2-P1 (gh_comment 4733650510): IN OUT params are promoted to
-- AtomicReference carriers, but _build_service_method emitted an
-- unconditional carrier clear for every is_out param — wiping the input
-- value the callee is supposed to read (PL/SQL INOUT inherits the caller's
-- value; only pure OUT starts undefined). The entry block must clear pure
-- OUT carriers only. Covers both `IN OUT` and `INOUT` spellings with a
-- read-before-write body (`p_x := p_x + 1`) so the generated code proves
-- the input survives: input 41 must compute 42, not 1.

CREATE OR REPLACE PACKAGE pkg_inout_modes IS
    FUNCTION fnc_inout(p_x IN OUT NUMBER) RETURN NUMBER;
    FUNCTION fnc_inout_kw(p_x INOUT NUMBER) RETURN NUMBER;
END pkg_inout_modes;
/

CREATE OR REPLACE PACKAGE BODY pkg_inout_modes IS
    FUNCTION fnc_inout(p_x IN OUT NUMBER) RETURN NUMBER IS
    BEGIN
        p_x := p_x + 1;
        RETURN p_x;
    END;
    FUNCTION fnc_inout_kw(p_x INOUT NUMBER) RETURN NUMBER IS
    BEGIN
        p_x := p_x + 1;
        RETURN p_x;
    END;
END pkg_inout_modes;
/
