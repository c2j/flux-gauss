CREATE OR REPLACE TABLE dat_ident_kw (
    fund_code        VARCHAR2(20),
    account_code_in  VARCHAR2(20),
    data_source_all  VARCHAR2(20),
    region_of        VARCHAR2(20)
);

CREATE OR REPLACE PACKAGE pkg_issue174ik IS
    PROCEDURE prc_ident_kw(p_in_fund_code IN VARCHAR2);
END pkg_issue174ik;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue174ik IS
    -- r12 IT 实证：_fix_reconstructed_sql 的 `([a-z0-9_])(KW)(\b)` 兜底
    -- 会把大写标识符尾部的 `_IN`/`_ALL`/`_OF` 等关键字后缀误拆成
    -- `ACCOUNT_CODE_ IN`（Report096 selectPrcRptYhckyw_150 真库
    -- syntax error）。标识符内关键字后缀必须保持整体。
    PROCEDURE prc_ident_kw(p_in_fund_code IN VARCHAR2) IS
        CURSOR c_ident IS
            SELECT t1.ACCOUNT_CODE_IN,
                   t1.DATA_SOURCE_ALL,
                   t1.REGION_OF
              FROM dat_ident_kw t1
             WHERE t1.fund_code = p_in_fund_code
               AND t1.data_source_all = 'DATA_SOURCE_ALL';
        v_cnt NUMBER := 0;
    BEGIN
        FOR r_ident IN c_ident LOOP
            v_cnt := v_cnt + 1;
        END LOOP;
    END;
END pkg_issue174ik;
/
