-- Issue #161/#156: SELECT … INTO with a string-producing expression into a
-- numeric target must emit explicit _toLong/_toBigDecimal/_toInteger coercion
-- (null passthrough, parse failure → BusinessException), not silently drop the
-- assignment. Covers the AasNominalService.fncGetInstseq P0 shape: a
-- to_char(now(),'yyyyMMdd') || lpad(nextval…) concatenation into NUMBER(16).

CREATE OR REPLACE PACKAGE pkg_issue161 IS
    FUNCTION fnc_get_instseq RETURN NUMBER;
    FUNCTION fnc_get_seq2(p_d_fmt VARCHAR2) RETURN NUMBER;
END pkg_issue161;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue161 IS
    FUNCTION fnc_get_instseq RETURN NUMBER IS
        v_data_seq NUMBER(16);
    BEGIN
        SELECT to_char(now(),'yyyyMMdd') || lpad(substr(SEQ_NOMINAL_CYCLE.nextval,0,8),'8','0')
          INTO v_data_seq
          FROM sys_dummy;
        RETURN v_data_seq;
    END;

    FUNCTION fnc_get_seq2(p_d_fmt VARCHAR2) RETURN NUMBER IS
        v_cnt NUMBER;
        v_txt VARCHAR2(64);
    BEGIN
        SELECT COUNT(*) INTO v_cnt FROM sys_dummy;
        SELECT 'SEQ-' || p_d_fmt INTO v_txt FROM sys_dummy;
        v_cnt := v_cnt + 1;
        RETURN v_cnt;
    END;
END pkg_issue161;
/
