-- issue145-sem-031c E: root-entry business assertions.
-- prc_sem031c_e_root: p_o_succeed OUT ('0' success convention), INSERT
-- side effect, and an input-validation error branch ('BAD' -> '1').
CREATE TABLE IF NOT EXISTS sem031c_e_log (
    id          BIGINT,
    biz_date    VARCHAR(8),
    remark      VARCHAR(64)
);

CREATE OR REPLACE PACKAGE pkg_sem031c_e IS
    PROCEDURE prc_sem031c_e_root(p_i_date    VARCHAR2,
                                 p_o_succeed OUT VARCHAR2);
END pkg_sem031c_e;
/

CREATE OR REPLACE PACKAGE BODY pkg_sem031c_e IS
    PROCEDURE prc_sem031c_e_root(p_i_date    VARCHAR2,
                                 p_o_succeed OUT VARCHAR2) IS
    BEGIN
        p_o_succeed := '0';
        IF p_i_date = 'BAD' THEN
            p_o_succeed := '1';
            RETURN;
        END IF;
        IF p_i_date = 'OK' THEN
            p_o_succeed := '0';
        END IF;
        INSERT INTO sem031c_e_log (id, biz_date, remark)
        VALUES (1, p_i_date, 'e');
    END;
END pkg_sem031c_e;
/
