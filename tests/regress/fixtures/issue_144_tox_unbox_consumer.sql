-- Issue #144 R3 (devin-issue144-025): `_toLong`/`_toInteger`/`_toDouble`
-- return null on NULL input (R1-P5 three-valued logic). Unboxing consumers
-- must classify and guard: boxed targets keep null propagation, arithmetic
-- / Number-unboxing contexts get an explicit null decision.
--  (a) ROUND/ABS/CEIL etc. unbox the coercion result inside Math.pow
--      arithmetic — a NULL input must not NPE. Emission wraps the helper
--      in java.util.Objects.requireNonNullElse with a 0 default.
--  (b) OUT-param `.set(_toLong(x))` keeps the boxed null so SQL NULL
--      propagates to the caller's AtomicReference.
--  (c) String→numeric arithmetic operand keeps an explicit null→0 default,
--      consistent with sibling `: 0L` masking.

CREATE OR REPLACE PACKAGE pkg_unbox IS
    PROCEDURE prc_unbox(p_o_price IN OUT NUMBER,
                        p_o_out   OUT NUMBER,
                        p_s       IN  VARCHAR2,
                        p_n       IN  NUMBER);
END pkg_unbox;
/

CREATE OR REPLACE PACKAGE BODY pkg_unbox IS
    PROCEDURE prc_unbox(p_o_price IN OUT NUMBER,
                        p_o_out   OUT NUMBER,
                        p_s       IN  VARCHAR2,
                        p_n       IN  NUMBER) IS
        v_r   NUMBER;
        v_d   DOUBLE PRECISION;
    BEGIN
        -- (a) unboxing arithmetic consumer on an OUT carrier read
        p_o_price := round(p_o_price, 2);
        -- (a2) same shape on a String param (parse path → _toDouble)
        v_d := round(p_s, 1);
        -- (b) boxed .set() target: String→NUMBER assign must propagate null
        p_o_out := p_s;
        -- (c) String→numeric arithmetic operand
        v_r := p_s + 1;
        -- plain read-back must not double-wrap the coercion helper
        p_n := p_s;
    END;
END pkg_unbox;
/
