-- Issue #192 (round 2): PL variables without DEFAULT initialise to NULL,
-- explicit DEFAULT NULL stays NULL, SELECT INTO / EXECUTE IMMEDIATE INTO
-- NULL their targets on zero rows, and boolean/numeric conditions and
-- arithmetic propagate NULL instead of unboxing or coercing to zero.

CREATE OR REPLACE PACKAGE pkg_issue192 IS
    FUNCTION fnc_probe(p_amt NUMBER) RETURN NUMBER;
    PROCEDURE prc_flags;
    PROCEDURE prc_guard(p_id NUMBER);
END pkg_issue192;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue192 IS
    FUNCTION fnc_probe(p_amt NUMBER) RETURN NUMBER IS
        v_bal    NUMBER;          -- no DEFAULT -> NULL
        v_cnt    INTEGER;         -- no DEFAULT -> NULL
        v_flag   BOOLEAN;         -- no DEFAULT -> NULL
        v_z      NUMBER := NULL;  -- explicit NULL default stays NULL
        v_seen   NUMBER;
    BEGIN
        -- Zero-row scalar SELECT INTO must NULL the target (mapper null).
        SELECT balance INTO v_bal FROM acct WHERE id = -1;
        IF v_bal IS NULL THEN
            v_cnt := v_cnt + 1;   -- NULL + 1 -> NULL (not 1)
        END IF;
        -- Boolean condition on a possibly-NULL flag: TRUE.equals guard.
        v_flag := p_amt > 100;
        IF v_flag THEN
            v_cnt := 0;
        END IF;
        -- Ordering comparison on nullable BigDecimal operands.
        IF v_bal > p_amt THEN
            v_seen := 1;
        END IF;
        -- Explicit NULL default + arithmetic null propagation.
        v_z := v_z + v_bal;
        RETURN NVL(v_cnt, -1);
    END;

    PROCEDURE prc_flags IS
        v_n INTEGER;
    BEGIN
        EXECUTE IMMEDIATE 'SELECT 1 FROM sys_dummy WHERE 1 = 0' INTO v_n;
        IF v_n IS NULL THEN
            NULL;
        END IF;
    END;

    -- Original issue #192 repro: zero-row SELECT INTO must NULL the target
    -- so `IS NULL THEN RAISE` fires (previously the var kept BigDecimal.ZERO
    -- / stale value and the guard never triggered).
    PROCEDURE prc_guard(p_id NUMBER) IS
        v_old VARCHAR2(100);
    BEGIN
        SELECT emp_name INTO v_old FROM emp WHERE id = p_id;
        IF v_old IS NULL THEN
            RAISE EXCEPTION 'employee name missing for id ' || p_id;
        END IF;
    END;
END pkg_issue192;
/
