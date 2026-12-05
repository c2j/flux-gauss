-- #171 r12: 包级/过程级 %ROWTYPE 记录作 FOR..IN 游标循环变量时，
-- 生成的 for (Map<String,Object> rX : rXList) 循环变量必须登记为
-- 合法记录变量 —— .get()/.put() 编译检查不得误报"未声明的包状态变量"
-- 而把整个过程打成桩；记录日期字段比较需 Timestamp 强转。
CREATE OR REPLACE PACKAGE pkg_issue171 IS
  PROCEDURE p_rpt;
END pkg_issue171;

CREATE OR REPLACE PACKAGE BODY pkg_issue171 IS
  PROCEDURE p_rpt IS
    CURSOR c_date IS
      SELECT deposit_type, begin_date, end_date, inst_num
        FROM t_date_src
       WHERE status = '1';
    r_date   c_date%ROWTYPE;
    v_cnt    NUMBER := 0;
  BEGIN
    FOR r_date IN c_date LOOP
      IF r_date.deposit_type IN ('1', '2') THEN
        IF r_date.begin_date < r_date.end_date THEN
          v_cnt := v_cnt + 1;
        END IF;
      END IF;
    END LOOP;
    IF v_cnt > 0 THEN
      INSERT INTO t_date_dst (inst_num, cnt) VALUES (r_date.inst_num, v_cnt);
    END IF;
  END p_rpt;
END pkg_issue171;
