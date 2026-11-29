-- Issue #144 R1-P5 (gh_comment 4731279911): two defects in numeric
-- comparison emission.
--  (a) Boxed Long/Integer operands were compared with `==`/`!=` (Java
--      reference equality — two Long.valueOf(1000) are != ) in CASE
--      operand/statement forms, and `!Objects.equals` inverted SQL UNKNOWN
--      (`NULL <> 1` must stay false, not become true). Equality on boxed
--      numerics now emits strict SQL three-valued comparison:
--      `(!isNull(l) && !isNull(r) && [!]Objects.equals(l, r))`.
--  (b) `_toLong`/`_toInteger`/`_toDouble` mapped SQL NULL to 0, turning
--      UNKNOWN into a definite true/false (`NULL <> 0` → true). They now
--      return null like `_toBigDecimal` already did.

CREATE OR REPLACE PACKAGE pkg_boxed IS
    PROCEDURE prc(p_n IN NUMBER, p_s IN VARCHAR2);
END pkg_boxed;
/

CREATE OR REPLACE PACKAGE BODY pkg_boxed IS
    PROCEDURE prc(p_n IN NUMBER, p_s IN VARCHAR2) IS
        v_a     NUMBER;
        v_b     NUMBER;
        v_i     INTEGER;
        v_j     INTEGER;
        v_d     DOUBLE PRECISION;
        v_r     NUMBER;
        v_flag  NUMBER;
        v_n2    NUMBER;
    BEGIN
        v_a := 1000;
        v_b := 1000;
        v_i := 7;
        v_j := 7;
        -- boxed Long = boxed Long (value equality, not reference)
        IF v_a = v_b THEN v_flag := 1; END IF;
        -- boxed Long <> boxed Long
        IF v_a <> v_b THEN v_flag := 2; END IF;
        -- boxed Integer = boxed Integer
        IF v_i = v_j THEN v_flag := 3; END IF;
        -- boxed Long = integer literal
        IF v_a = 1000 THEN v_flag := 4; END IF;
        -- CASE operand Long WHEN variable Long
        v_r := CASE v_a WHEN v_b THEN 1 ELSE 0 END;
        -- CASE operand Long WHEN integer literal
        v_r := CASE v_a WHEN 1000 THEN 1 ELSE 0 END;
        -- searched CASE: Long = Integer (mixed boxed kinds)
        v_r := CASE WHEN v_a = v_i THEN 1 ELSE 0 END;
        -- String param numerically compared (via _toInteger)
        IF p_s = 5 THEN v_flag := 5; END IF;
        -- String param vs DOUBLE (via _toDouble) and String→NUMBER assign
        -- (via _toLong): all three coercion helpers must map NULL→null.
        v_d := 1.5;
        IF p_s = v_d THEN v_flag := 8; END IF;
        v_n2 := p_s;
        -- NULL literal: UNKNOWN must not become true/false via 0-mapping
        v_a := NULL;
        IF v_a = 1 THEN v_flag := 6; END IF;
        IF v_a <> 1 THEN v_flag := 7; END IF;
    END;
END pkg_boxed;
/
