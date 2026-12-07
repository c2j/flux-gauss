-- #169 B4 / #171 r12: EXECUTE IMMEDIATE ... INTO 目标为裸 PlVariable AST
-- 形态；concat-chain 条件片段引用 %ROWTYPE 记录字段（#{r1.a}）时
-- mapper 参数已绑定，<if> 片段不得被误拒；goto 重写路径内联 If 需补
-- concat 预扫描；INTO 结果必须赋回标量变量（vCount 恒 0 → 重复插入）。
CREATE OR REPLACE PACKAGE pkg_issue169 IS
  PROCEDURE p_jsmx;
END pkg_issue169;

CREATE OR REPLACE PACKAGE BODY pkg_issue169 IS
  PROCEDURE p_jsmx IS
    v_count   NUMBER := 0;
    str       VARCHAR2(4000);
    CURSOR c1 IS SELECT a, b, c FROM t_jsmx_src;
    r1        c1%ROWTYPE;
  BEGIN
    OPEN c1;
    LOOP
      FETCH c1 INTO r1;
      EXIT WHEN c1%NOTFOUND;
      BEGIN
        str := 'select count(1) from t_jsmx_his t where ';
        IF r1.a IS NOT NULL THEN
          str := str || 't.A = ''' || r1.a || ''' and ';
        END IF;
        IF r1.b IS NOT NULL THEN
          str := str || 't.B = ' || r1.b || ' and ';
        END IF;
        str := str || 't.C = ''0''';
        EXECUTE IMMEDIATE str INTO v_count;
        IF v_count = 0 THEN
          INSERT INTO t_jsmx_his (a, b, c) VALUES (r1.a, r1.b, r1.c);
        END IF;
      END;
      GOTO finish;
    END LOOP;
    <<finish>>
    CLOSE c1;
  END p_jsmx;
END pkg_issue169;
