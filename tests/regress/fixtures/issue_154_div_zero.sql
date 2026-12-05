-- Issue #154 r2: `_bdDiv`/`_dDiv`/`_dMod` must guard division by zero.
-- openGauss raises a division-by-zero error; the generated helpers must not
-- throw ArithmeticException (DepositUtil unit test red). A zero divisor now
-- yields NULL (fidelityStub semantics) instead of crashing the conversion
-- runtime path.

CREATE OR REPLACE PACKAGE pkg_div_zero IS
    FUNCTION fnc_div(p_a NUMBER, p_b NUMBER) RETURN NUMBER;
    FUNCTION fnc_mod_zero(p_a NUMBER, p_b NUMBER) RETURN NUMBER;
    FUNCTION fnc_div_mixed(p_a NUMBER, p_b INTEGER) RETURN NUMBER;
END pkg_div_zero;
/

CREATE OR REPLACE PACKAGE BODY pkg_div_zero IS
    FUNCTION fnc_div(p_a NUMBER, p_b NUMBER) RETURN NUMBER IS
    BEGIN
        RETURN p_a / p_b;
    END;
    FUNCTION fnc_mod_zero(p_a NUMBER, p_b NUMBER) RETURN NUMBER IS
    BEGIN
        RETURN MOD(p_a, p_b);
    END;
    FUNCTION fnc_div_mixed(p_a NUMBER, p_b INTEGER) RETURN NUMBER IS
    BEGIN
        RETURN p_a / p_b;
    END;
END pkg_div_zero;
/
