-- Issue #144 R2-P2 (gh_comment 4733650511): a cross-type OUT/INOUT actual
-- argument (caller carrier inner type != callee target inner type) got an
-- EMPTY temp AtomicReference — the caller's current value was never
-- converted and seeded, so an INOUT arg reached the callee as null instead
-- of e.g. 5L. PL/SQL semantics: INOUT inherits the caller's value (seed the
-- temp from arg.get() coerced to the target inner type); pure OUT starts
-- undefined (empty carrier). Write-back coerces back through the null-safe
-- _toX helpers so a callee-written NULL does not NPE.

CREATE OR REPLACE PACKAGE pkg_cross_callee IS
    PROCEDURE prc_take(p_v IN OUT NUMBER);
END pkg_cross_callee;
/

CREATE OR REPLACE PACKAGE BODY pkg_cross_callee IS
    PROCEDURE prc_take(p_v IN OUT NUMBER) IS
    BEGIN
        p_v := p_v + 1;
    END;
END pkg_cross_callee;
/

CREATE OR REPLACE PACKAGE pkg_cross_caller IS
    PROCEDURE prc_drive(p_src IN OUT INTEGER, p_dst OUT INTEGER);
END pkg_cross_caller;
/

CREATE OR REPLACE PACKAGE BODY pkg_cross_caller IS
    PROCEDURE prc_drive(p_src IN OUT INTEGER, p_dst OUT INTEGER) IS
    BEGIN
        -- INOUT actual: temp carrier must be seeded with p_src's current
        -- value (5 → 5L) so the callee's `p_v + 1` sees 5, not NULL.
        pkg_cross_callee.prc_take(p_src);
        -- pure OUT actual: temp carrier stays empty (PL/SQL OUT does not
        -- inherit); the callee's write lands back via _toInteger.
        pkg_cross_callee.prc_take(p_dst);
    END;
END pkg_cross_caller;
/
