CREATE OR REPLACE PACKAGE pkg_issue155 IS
    PROCEDURE prc_dyn_frag(p_i_operation_no IN VARCHAR2,
                           p_i_usage        IN VARCHAR2,
                           p_i_value        IN VARCHAR2);
END pkg_issue155;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue155 IS
    -- Issue #155: 字面量赋值的片段变量（v_sql_usage/v_sql_diff）在 concat 中
    -- 必须原样内联为 SQL 片段文本（` AND usage = 'T'`），不得再包一层引号
    -- 产生 `' AND usage = ''T'''` 残片；函数调用表达式（upper(TRIM(...))）
    -- 在标识符位置落成 ${expr_N} 并绑定等价 Java 表达式；复杂 USING 实参
    -- 合成 argN 绑定参数。
    PROCEDURE prc_dyn_frag(p_i_operation_no IN VARCHAR2,
                           p_i_usage        IN VARCHAR2,
                           p_i_value        IN VARCHAR2) IS
        v_table_name VARCHAR2(100);
        v_sql_usage  VARCHAR2(4000) := '';
        v_sql_diff   VARCHAR2(4000) := '';
        v_sql        VARCHAR2(4000) := '';
    BEGIN
        v_table_name := 't_issue155';
        v_sql_usage  := ' AND usage = ''T''';
        v_sql_diff   := ' AND grp = ''B''';
        v_sql := 'delete from ' || v_table_name ||
                 ' where id = :1' || v_sql_usage || v_sql_diff;
        EXECUTE IMMEDIATE v_sql USING upper(p_i_value);
        EXECUTE IMMEDIATE 'UPDATE ' || v_table_name || ' t SET t.' ||
                           upper(TRIM(p_i_value)) ||
                           ' = :1 WHERE id = :2' || v_sql_usage
            USING p_i_value, p_i_operation_no;
    END;
END pkg_issue155;
/
