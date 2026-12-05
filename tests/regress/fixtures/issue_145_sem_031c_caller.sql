-- issue145-sem-031c A: bare-name procedure calls inside a package body.
-- prc_sem031c_cjqs calls BIGFUND.PRC_SEM031C_CJQS_ALL without a package
-- qualifier (search_path resolution) — must emit a real cross-service call.
-- prc_sem031c_missing calls a procedure absent from the whole closure —
-- must emit the _unresolvedProcCall stub, never a silent comment.
CREATE OR REPLACE PACKAGE pkg_sem031c_caller IS
    PROCEDURE prc_sem031c_cjqs(p_i_date    VARCHAR2,
                               p_o_succeed OUT VARCHAR2);
    PROCEDURE prc_sem031c_missing(p_i_date    VARCHAR2,
                                  p_o_succeed OUT VARCHAR2);
END pkg_sem031c_caller;
/

CREATE OR REPLACE PACKAGE BODY pkg_sem031c_caller IS
    PROCEDURE prc_sem031c_cjqs(p_i_date    VARCHAR2,
                               p_o_succeed OUT VARCHAR2) IS
    BEGIN
        prc_sem031c_cjqs_all(p_i_date, p_o_succeed);
    END;

    PROCEDURE prc_sem031c_missing(p_i_date    VARCHAR2,
                                  p_o_succeed OUT VARCHAR2) IS
    BEGIN
        prc_sem031c_not_in_closure(p_i_date, p_o_succeed);
    END;
END pkg_sem031c_caller;
/
