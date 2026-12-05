-- Issue #171 r9/C-1: EXECUTE IMMEDIATE 'call '||proc||'(:1..:N)' USING …, OUT …
-- must emit a faithful CallableStatement channel (_callDynamicWithOut),
-- not a hard failure. OUT positions come from AST using_args[].mode.

CREATE OR REPLACE PACKAGE issue_171_dyn_out IS
    PROCEDURE call_proc(p_operation_no IN VARCHAR2, p_data_date IN VARCHAR2,
                        p_inst_num IN NUMBER, p_type IN VARCHAR2, p_proc IN VARCHAR2,
                        p_o_succeed OUT VARCHAR2, p_o_map OUT VARCHAR2);
END issue_171_dyn_out;
/

CREATE OR REPLACE PACKAGE BODY issue_171_dyn_out IS
    PROCEDURE call_proc(p_operation_no IN VARCHAR2, p_data_date IN VARCHAR2,
                        p_inst_num IN NUMBER, p_type IN VARCHAR2, p_proc IN VARCHAR2,
                        p_o_succeed OUT VARCHAR2, p_o_map OUT VARCHAR2) IS
        v_sql VARCHAR2(4000);
    BEGIN
        IF p_type = 'INIT' THEN
            v_sql := 'call ' || p_proc || '(:1,:2,:3,:4,:5,:6)';
            EXECUTE IMMEDIATE v_sql
              USING p_operation_no, p_data_date, p_inst_num, p_proc,
                    OUT p_o_succeed, OUT p_o_map;
        ELSE
            v_sql := 'call ' || p_proc || '(:1,:2,:3,:4)';
            EXECUTE IMMEDIATE v_sql
              USING p_operation_no, p_data_date, p_inst_num, OUT p_o_succeed;
        END IF;
    END call_proc;
END issue_171_dyn_out;
/
