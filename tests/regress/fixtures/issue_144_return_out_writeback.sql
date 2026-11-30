-- Issue #144 R2-P3 (gh_comment 4733650514): an OUT/INOUT argument inside a
-- RETURN-position call lost its write-back — the flush skipped post lines
-- on `return`/`throw` as "unreachable", so the caller's carrier kept its
-- pre-call value while the callee had already written a new one. The return
-- expression is now evaluated into a temp, the write-back runs, and only
-- then is the temp returned. This fixture uses a cross-type INOUT actual
-- (Integer carrier → NUMBER target) so the temp-carrier write-back is
-- runtime-observable: callee sets p_o := 5 and returns 6; the caller's
-- p_src must observe 5 after the call while fnc_drive returns 6.

CREATE OR REPLACE PACKAGE pkg_ret_callee IS
    FUNCTION fnc_set(p_o OUT NUMBER) RETURN NUMBER;
END pkg_ret_callee;
/

CREATE OR REPLACE PACKAGE BODY pkg_ret_callee IS
    FUNCTION fnc_set(p_o OUT NUMBER) RETURN NUMBER IS
    BEGIN
        p_o := 5;
        RETURN 6;
    END;
END pkg_ret_callee;
/

CREATE OR REPLACE PACKAGE pkg_ret_caller IS
    FUNCTION fnc_drive(p_src IN OUT INTEGER) RETURN NUMBER;
END pkg_ret_caller;
/

CREATE OR REPLACE PACKAGE BODY pkg_ret_caller IS
    FUNCTION fnc_drive(p_src IN OUT INTEGER) RETURN NUMBER IS
    BEGIN
        -- p_src (Integer carrier) at an OUT NUMBER position needs a temp
        -- carrier + write-back; the call sits in RETURN position.
        RETURN pkg_ret_callee.fnc_set(p_src);
    END;
END pkg_ret_caller;
/
