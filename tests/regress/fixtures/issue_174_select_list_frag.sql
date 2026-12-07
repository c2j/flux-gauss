-- Issue #174 r15: 条件分支内的复合 REPLACE（'xmlforest(:element_name)' 整体
-- 片段交换）曾被无条件套用到共享模板，把 select 列表里的 xmlforest(...) 包装
-- 吞掉并注释成 `select /* fidelityStub ... */ from`（空 select 列表 → 运行期
-- 必炸）。断言：发射 SQL 的 select 列表不得只剩注释。

CREATE OR REPLACE TABLE dat_sel_frag (
    inst_num        NUMBER,
    inst_data_date  VARCHAR2(20),
    usage           VARCHAR2(10),
    col_a           VARCHAR2(20),
    col_b           VARCHAR2(20)
);

CREATE OR REPLACE PACKAGE pkg_issue174sl IS
    PROCEDURE prc_sel_frag(p_inst_num IN NUMBER, p_date IN VARCHAR2);
END pkg_issue174sl;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue174sl IS
    PROCEDURE prc_sel_frag(p_inst_num IN NUMBER, p_date IN VARCHAR2) IS
        v_sql       VARCHAR2(4000);
        v_cols      VARCHAR2(4000);
        v_xml       VARCHAR2(4000);
    BEGIN
        v_cols := 'col_a, col_b';
        v_sql := 'select xmlforest(:element_name) from dat_sel_frag t '
              || 'where t.inst_num = :1 and t.inst_data_date = :2 and t.usage = ''T''';
        IF v_cols IS NULL THEN
            v_sql := REPLACE(v_sql, 'xmlforest(:element_name)', 'null');
        ELSE
            v_sql := REPLACE(v_sql, ':element_name', v_cols);
        END IF;
        EXECUTE IMMEDIATE v_sql INTO v_xml USING p_inst_num, p_date;
    END prc_sel_frag;
END pkg_issue174sl;
/
