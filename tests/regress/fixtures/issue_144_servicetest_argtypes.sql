-- ============================================================
-- Regression fixture for Issue #144 batch 6 (ServiceTest mock
-- argument literal types): numeric DEFAULT literals must be
-- rendered with the Java type's suffix (Long→0L, Double→0.0d,
-- BigDecimal→new BigDecimal(...)) instead of a bare int literal
-- that fails testCompile (int无法转换为Long etc.).
-- ============================================================

CREATE OR REPLACE PACKAGE issue_144_servicetest_argtypes IS
    PROCEDURE prc_argtypes_defaults(
        p_cnt      IN INTEGER   DEFAULT 3,
        p_par_day  IN NUMBER    DEFAULT 0,
        p_par_kind IN NUMBER    DEFAULT 7,
        p_rate     IN NUMBER    DEFAULT 1.5,
        p_amt      IN DOUBLE PRECISION DEFAULT 4,
        p_dec      IN NUMERIC DEFAULT 2.75,
        p_flag     IN VARCHAR2  DEFAULT '9',
        p_result   OUT VARCHAR2
    );
END issue_144_servicetest_argtypes;
/

CREATE OR REPLACE PACKAGE BODY issue_144_servicetest_argtypes IS

    PROCEDURE prc_argtypes_defaults(
        p_cnt      IN INTEGER   DEFAULT 3,
        p_par_day  IN NUMBER    DEFAULT 0,
        p_par_kind IN NUMBER    DEFAULT 7,
        p_rate     IN NUMBER    DEFAULT 1.5,
        p_amt      IN DOUBLE PRECISION DEFAULT 4,
        p_dec      IN NUMERIC DEFAULT 2.75,
        p_flag     IN VARCHAR2  DEFAULT '9',
        p_result   OUT VARCHAR2
    ) IS
        v_cnt NUMBER;
    BEGIN
        v_cnt := p_cnt + p_par_day + p_par_kind;
        INSERT INTO t_issue144_argtypes (col_a, col_b)
        VALUES (v_cnt, p_rate);
        p_result := 'ok';
    EXCEPTION
        WHEN OTHERS THEN
            p_result := 'err';
    END;

END issue_144_servicetest_argtypes;
/
