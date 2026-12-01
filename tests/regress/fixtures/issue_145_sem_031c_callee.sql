-- issue145-sem-031c A: schema-level (BIGFUND.) standalone procedure —
-- mirrors extracted/019_PROCEDURE/*.sql shape. Callers invoke it by bare
-- name relying on search_path resolution.
CREATE OR REPLACE PROCEDURE BIGFUND.PRC_SEM031C_CJQS_ALL(p_i_date    VARCHAR2,
                                                         p_o_succeed OUT VARCHAR2) IS
BEGIN
    p_o_succeed := '0';
END;
/
