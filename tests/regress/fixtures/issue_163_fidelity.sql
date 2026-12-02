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
    PROCEDURE prc_substrb2(p_s IN VARCHAR2, p_out OUT VARCHAR2);
    PROCEDURE prc_dst_diff(p_out OUT NUMBER);
    PROCEDURE prc_select_into_out(p_out OUT NUMBER);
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

    -- #165 r6 runtime cases:
    --  5. two-arg SUBSTRB hits the Integer.MAX_VALUE length path (was AIOOBE).
    --  6. DATE-DATE across a DST boundary must use ChronoUnit (floorDiv gave 1).
    --  7. SELECT INTO an OUT NUMBER param must coerce via _toBigDecimal,
    --     not a bare (BigDecimal) cast on the mapper Object return.
    PROCEDURE prc_substrb2(p_s IN VARCHAR2, p_out OUT VARCHAR2) IS
        v_b VARCHAR2(20);
    BEGIN
        v_b := SUBSTRB(p_s, 2);
        p_out := v_b;
    END;

    PROCEDURE prc_dst_diff(p_out OUT NUMBER) IS
        v_a DATE;
        v_b DATE;
    BEGIN
        v_a := DATE '2024-03-09';
        v_b := DATE '2024-03-11';
        p_out := v_b - v_a;
    END;

    PROCEDURE prc_select_into_out(p_out OUT NUMBER) IS
    BEGIN
        SELECT bal INTO p_out FROM acct_bal WHERE id = 1;
    END;
END pkg_issue163_fidelity;
/
