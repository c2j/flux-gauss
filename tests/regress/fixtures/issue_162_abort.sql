-- Issue #162 r4c: unresolved_callee_policy regression fixture.
-- prc_caller invokes fnc_never_defined, which has no same-package or
-- cross-package implementation -> missing-overload registration.
-- Default policy "abort" must fail the whole conversion (exit!=0, no
-- Service on disk, report lists the violation); "throw-at-runtime"
-- must emit an UnsupportedOperationException stub instead.

CREATE OR REPLACE PACKAGE issue_162_abort IS
    PROCEDURE prc_caller(p_in IN NUMBER);
END issue_162_abort;
/

CREATE OR REPLACE PACKAGE BODY issue_162_abort IS
    PROCEDURE prc_caller(p_in IN NUMBER) IS
        v_num NUMBER;
    BEGIN
        v_num := fnc_never_defined(p_in, 'x');
    END;
END issue_162_abort;
/
