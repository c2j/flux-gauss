-- PR#154 r14: concat 引号桥接回归 —— fidelityStub / 值位置函数片段
-- 前后引号必须配对（bridge/merge 两态），否则产出落单引号、展开即语法错误。
CREATE OR REPLACE PACKAGE pkg_quote_balance AS
  PROCEDURE prc_stub_frag;
  PROCEDURE prc_func_frag(p_x IN VARCHAR2);
END pkg_quote_balance;
/
CREATE OR REPLACE PACKAGE BODY pkg_quote_balance AS
  TYPE arr IS TABLE OF VARCHAR2(10);

  PROCEDURE prc_stub_frag IS
    v_paramlist arr;
    v_sql       VARCHAR2(4000) := '';
    v_result    VARCHAR2(4000) := '';
  BEGIN
    v_sql := 'select f(' || '''' || 'op' || '''' || ',' || '''' || 'dt' || '''';
    FOR i IN 1 .. v_paramlist.count LOOP
      v_sql := v_sql || ',' || '''' || v_paramlist(i) || '''';
    END LOOP;
    v_sql := v_sql || ') from sys_dummy';
    EXECUTE IMMEDIATE v_sql INTO v_result;
  END;

  PROCEDURE prc_func_frag(p_x IN VARCHAR2) IS
    str  VARCHAR2(4000) := '';
    v_sql VARCHAR2(4000);
  BEGIN
    str := str || 't.MMBZ = ''' || nvl(p_x, '0') || ''' and ';
    v_sql := 'select * from t_jsmx where 1=1 ' || str || ' and rownum < 10';
    EXECUTE IMMEDIATE v_sql;
  END;
END pkg_quote_balance;
/
