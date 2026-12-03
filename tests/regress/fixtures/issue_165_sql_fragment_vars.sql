CREATE OR REPLACE PACKAGE pkg_issue165frag IS
    -- Issue #165 / PR#170 r4 parity: three sql_fragment_vars defect
    -- families plus builtin USING args.
    -- 1) branch-internal VALUE vars must not be misjudged as SQL
    --    fragments (${vVal} inlining),
    -- 2) top-level literal assignments must inline bare content,
    -- 3) named EXECUTE ... USING binds must not restart at position 1,
    -- 4) builtin args (SYSDATE/SYSTIMESTAMP) inline as SQL literals,
    -- 5) 'create table' inside a string literal must not register DDL.
    PROCEDURE branch_val(p_flag IN VARCHAR2);
    PROCEDURE top_val(p_flag IN VARCHAR2);
    PROCEDURE frag_lit(p_flag IN VARCHAR2);
    PROCEDURE mixed_bind(p_a IN VARCHAR2, p_b IN VARCHAR2);
    PROCEDURE builtin_bind(p_id IN NUMBER);
    PROCEDURE ddl_literal(p_name IN VARCHAR2);
    PROCEDURE cursor_param(p_flag IN VARCHAR2);
END pkg_issue165frag;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue165frag IS
    PROCEDURE branch_val(p_flag IN VARCHAR2) IS
        v_sql VARCHAR2(4000);
        v_val VARCHAR2(100);
    BEGIN
        v_sql := 'DELETE FROM issue165_t WHERE 1=1';
        IF p_flag = 'Y' THEN
            v_val := 'Y';
            v_sql := v_sql || ' AND code = ' || v_val;
        END IF;
        EXECUTE IMMEDIATE v_sql;
    END branch_val;

    PROCEDURE top_val(p_flag IN VARCHAR2) IS
        v_sql VARCHAR2(4000);
        v_val VARCHAR2(100);
    BEGIN
        v_sql := 'DELETE FROM issue165_t WHERE 1=1';
        v_val := 'X';
        v_sql := v_sql || ' AND code = ' || v_val;
        EXECUTE IMMEDIATE v_sql;
    END top_val;

    PROCEDURE frag_lit(p_flag IN VARCHAR2) IS
        v_sql VARCHAR2(4000);
        v_frag VARCHAR2(4000);
    BEGIN
        v_sql := 'DELETE FROM issue165_t WHERE 1=1';
        v_frag := ' AND usage = ''T''';
        v_sql := v_sql || v_frag;
        EXECUTE IMMEDIATE v_sql;
    END frag_lit;

    PROCEDURE mixed_bind(p_a IN VARCHAR2, p_b IN VARCHAR2) IS
        v_sql VARCHAR2(4000);
    BEGIN
        v_sql := 'UPDATE issue165_t SET a = :1, b = :b WHERE id = :2';
        EXECUTE IMMEDIATE v_sql USING p_a, p_b;
    END mixed_bind;

    PROCEDURE builtin_bind(p_id IN NUMBER) IS
        v_sql VARCHAR2(4000);
    BEGIN
        v_sql := 'UPDATE issue165_t SET ts = SYSTIMESTAMP WHERE id = :p_id';
        EXECUTE IMMEDIATE v_sql USING p_id;
    END builtin_bind;

    PROCEDURE ddl_literal(p_name IN VARCHAR2) IS
        v_sql VARCHAR2(4000);
    BEGIN
        -- 'create table' inside a string literal must not be parsed as DDL.
        v_sql := 'CREATE TABLE issue165_fake (id NUMBER)';
        EXECUTE IMMEDIATE v_sql;
    END ddl_literal;

    -- 6) cursor 参数 OPEN 实参非形参（局部变量/字面量/记录字段）必须
    --    生成绑定而非裸列名（BigfundMapper v_tuple_name 族）。
    PROCEDURE cursor_param(p_flag IN VARCHAR2) IS
        CURSOR c_cur(v_code VARCHAR2, v_kind VARCHAR2) IS
            SELECT id, code FROM issue165_t
            WHERE code = v_code AND usage = v_kind;
        v_code VARCHAR2(10) := 'C1';
    BEGIN
        OPEN c_cur(v_code, 'T');
        CLOSE c_cur;
    END cursor_param;
END pkg_issue165frag;
/

CREATE TABLE issue165_t (
    id      NUMBER PRIMARY KEY,
    code    VARCHAR2(10),
    usage   VARCHAR2(10),
    a       VARCHAR2(100),
    b       VARCHAR2(100),
    ts      TIMESTAMP
);
