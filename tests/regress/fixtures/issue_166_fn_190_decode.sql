-- Issue #190：函数 DDL 侧同样不得改写 openGauss 原生的 DECODE。
--   * DECODE 原样保留（NULL-safe 由目标库负责，CASE 只在 A 模式等价）
--   * DECODE 参数里的 '' 必须保持字面量（不能被 rewrite_empty_strings 改成 NULL）
--   * DECODE 之外的 '' 仍按 Oracle 语义改写为 NULL
CREATE TABLE fn190_t (
  a VARCHAR2(10)
);

CREATE OR REPLACE FUNCTION fnc_190_decode_plain(p_a VARCHAR2)
  RETURN VARCHAR2 IS
BEGIN
  RETURN DECODE(p_a, '1', '指令一致', '未检测');
END;
/

CREATE OR REPLACE FUNCTION fnc_190_decode_empty_search(p_a VARCHAR2)
  RETURN VARCHAR2 IS
BEGIN
  RETURN DECODE(p_a, '', '空值分支', '其他');
END;
/

CREATE OR REPLACE FUNCTION fnc_190_decode_mixed(p_a VARCHAR2)
  RETURN VARCHAR2 IS
  v_out VARCHAR2(20);
BEGIN
  v_out := '';
  v_out := DECODE(p_a, '', 'x', '1', 'y', 'z');
  RETURN v_out;
END;
/

-- 函数只有被 mapper SQL 调用才会进入依赖图并落盘为 db/functions.sql。
CREATE OR REPLACE PROCEDURE prc_190_decode IS
  v_x VARCHAR2(20);
BEGIN
  SELECT fnc_190_decode_plain('1') INTO v_x FROM dual;
  SELECT fnc_190_decode_empty_search(v_x) INTO v_x FROM dual;
  SELECT fnc_190_decode_mixed(v_x) INTO v_x FROM dual;
END;
/
