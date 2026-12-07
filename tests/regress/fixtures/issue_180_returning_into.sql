-- Issue #180 r15: Oracle `UPDATE … RETURNING <expr> INTO <var>` 曾被原样发射进
-- mapper（`RETURNING(-1)*t.group_id INTO #{vGroupId}`）→ openGauss/JDBC 不可
-- 执行。断言：mapper 只保留 `RETURNING <expr> AS <col>`（无 INTO），service
-- 侧从返回行写回目标变量。

CREATE OR REPLACE TABLE dat_retn_src (
    inst_num        NUMBER,
    inst_group_num  NUMBER,
    group_id        NUMBER,
    data_type       VARCHAR2(4)
);

CREATE OR REPLACE PACKAGE pkg_issue180ri IS
    PROCEDURE prc_retn_into(p_inst_num IN NUMBER, p_group_id IN OUT NUMBER);
END pkg_issue180ri;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue180ri IS
    PROCEDURE prc_retn_into(p_inst_num IN NUMBER, p_group_id IN OUT NUMBER) IS
        v_cnt NUMBER;
    BEGIN
        UPDATE dat_retn_src t
           SET t.group_id = (-1) * t.group_id
         WHERE t.inst_num = p_inst_num
           AND t.data_type = '1'
           AND EXISTS (SELECT '1' FROM dat_retn_src s
                        WHERE s.inst_group_num = t.group_id)
        RETURNING (-1) * t.group_id INTO p_group_id;
        SELECT COUNT(1) INTO v_cnt FROM dat_retn_src t
         WHERE t.group_id = p_group_id;
    END prc_retn_into;
END pkg_issue180ri;
/
