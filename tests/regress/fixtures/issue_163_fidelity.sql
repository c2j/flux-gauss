-- Issue #163/#164 pre-merge fidelity audit (PR #154 r5):
--  1. DATE - DATE must yield DAYS (PL/pgSQL), not millisecond diff.
--  2. NUMBER OUT params must carry BigDecimal end-to-end (no _toLong
--     truncation of decimals like 123.45).
--  3. ROLLBACK inside an exception handler must be redeemed as real
--     transaction rollback semantics, not left as a bare comment.
--  4. SUBSTRB is byte semantics and must route to _substrb, not _substr.

CREATE OR REPLACE PACKAGE pkg_issue163_fidelity IS
    PROCEDURE prc_date_diff(p_start IN DATE, p_end IN DATE, p_days OUT NUMBER);
    PROCEDURE prc_dec_out(p_amt OUT NUMBER);
    PROCEDURE prc_rollback_handler;
    PROCEDURE prc_substrb(p_s IN VARCHAR2, p_pos OUT NUMBER);
    PROCEDURE prc_named_raise;
END pkg_issue163_fidelity;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue163_fidelity IS
    PROCEDURE prc_date_diff(p_start IN DATE, p_end IN DATE, p_days OUT NUMBER) IS
    BEGIN
        p_days := p_end - p_start;
    END;

    PROCEDURE prc_dec_out(p_amt OUT NUMBER) IS
    BEGIN
        p_amt := 123.45;
    END;

    PROCEDURE prc_rollback_handler IS
    BEGIN
        UPDATE acct_bal SET bal = bal - 1 WHERE id = 1;
    EXCEPTION
        WHEN OTHERS THEN
            ROLLBACK;
    END;

    PROCEDURE prc_substrb(p_s IN VARCHAR2, p_pos OUT NUMBER) IS
        v_b VARCHAR2(20);
    BEGIN
        v_b := SUBSTRB(p_s, 2, 3);
        p_pos := LENGTHB(v_b);
    END;

    PROCEDURE prc_named_raise IS
        my_exc EXCEPTION;
    BEGIN
        RAISE my_exc;
    END;
END pkg_issue163_fidelity;
/
