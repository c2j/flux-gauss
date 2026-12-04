CREATE OR REPLACE PACKAGE pkg_issue155 IS
    PROCEDURE prc_dyn_frag(p_i_operation_no IN VARCHAR2,
                           p_i_usage        IN VARCHAR2,
                           p_i_value        IN VARCHAR2);
    PROCEDURE prc_branch_val_frag(p_flag IN BOOLEAN,
                                  p_id    IN VARCHAR2);
    PROCEDURE prc_mixed_bind(p_a  IN VARCHAR2,
                             p_id IN VARCHAR2);
    PROCEDURE prc_lit_value;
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

    -- Issue #155 r4 阻塞1：分支内**值变量**（v_val := 'Y'）不得标记为
    -- sql_fragment_vars —— concat 值位置内联保留引号 `'Y'`；同分支
    -- **片段变量**（v_frag := ' AND grp = ''B'''）仍发 ${vFrag} 参数。
    PROCEDURE prc_branch_val_frag(p_flag IN BOOLEAN,
                                  p_id    IN VARCHAR2) IS
        v_val  VARCHAR2(10) := 'X';
        v_frag VARCHAR2(4000) := '';
        v_sql  VARCHAR2(4000) := '';
    BEGIN
        IF p_flag THEN
            v_val  := 'Y';
            v_frag := ' AND grp = ''B''';
        END IF;
        v_sql := 'select * from t_issue155 where code = ' || v_val || v_frag ||
                 ' and id = :1';
        EXECUTE IMMEDIATE v_sql USING p_id;
    END;

    -- Issue #155 r4 阻塞3：`:1` 位置绑定 + `:p_id` 命名绑定混用——
    -- `:1` → USING[0]（p_a），`:p_id` 按名字映射 USING[1]（p_id），
    -- 两个实参都必须传递，`:p_id` 不得错绑 p_a。
    PROCEDURE prc_mixed_bind(p_a  IN VARCHAR2,
                             p_id IN VARCHAR2) IS
        v_sql VARCHAR2(4000) := '';
    BEGIN
        v_sql := 'select * from t_issue155 where id = :1 and tag = :p_id';
        EXECUTE IMMEDIATE v_sql USING p_a, p_id;
    END;

    -- Issue #155 r4 阻塞2：顶层字面量赋值作**值**内联——
    -- `code = 'X'`（保留引号），不得退化为 `code = X`。
    PROCEDURE prc_lit_value IS
        v_val VARCHAR2(10) := '';
        v_sql VARCHAR2(4000) := '';
    BEGIN
        v_val := 'X';
        v_sql := 'select * from t_issue155 where code = ' || v_val;
        EXECUTE IMMEDIATE v_sql;
    END;
END pkg_issue155;
/
