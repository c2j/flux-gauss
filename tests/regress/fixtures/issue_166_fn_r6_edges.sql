-- issue166 r6 external-review edges for the Oracle→openGauss function-DDL
-- translator (sql_fn_dep):
--   * '' inside || concat / DECODE NULL-ish search must keep literal/IS NULL
--   * ROWNUM: numeric-literal predicate → LIMIT (+semantic annotation when
--     sibling predicates remain); non-literal → FUNCTION_DEPLOYMENT_GAP
--   * reserved-word variable `result` must not rename same-named columns
CREATE TABLE r6_t (
  result VARCHAR2(10),
  a      NUMBER
);

CREATE OR REPLACE FUNCTION fnc_r6_concat(p_a VARCHAR2)
  RETURN VARCHAR2 IS
BEGIN
  RETURN p_a || '';
END;
/

CREATE OR REPLACE FUNCTION fnc_r6_decode(p_a VARCHAR2)
  RETURN VARCHAR2 IS
BEGIN
  RETURN DECODE(p_a, '', 'x', 'y');
END;
/

CREATE OR REPLACE FUNCTION fnc_r6_rownum_lit
  RETURN NUMBER IS
  v_x NUMBER;
BEGIN
  SELECT COUNT(*) INTO v_x FROM r6_t WHERE a = 1 AND rownum = 1;
  RETURN v_x;
END;
/

-- Dynamic ROWNUM (non-literal RHS) must stay FUNCTION_DEPLOYMENT_GAP —
-- never emit `row_number() over () <= p_a` in WHERE.
CREATE OR REPLACE FUNCTION fnc_r6_rownum_dyn(p_a NUMBER)
  RETURN NUMBER IS
  v_x NUMBER;
BEGIN
  SELECT COUNT(*) INTO v_x FROM r6_t WHERE rownum <= p_a;
  RETURN v_x;
END;
/

-- `result` is both a declared variable and a column of r6_t: the SELECT
-- list keeps the column name, the INTO target becomes v_result.
CREATE OR REPLACE FUNCTION fnc_r6_reserved_col
  RETURN VARCHAR2 IS
  result VARCHAR2(10);
BEGIN
  SELECT result INTO result FROM r6_t;
  RETURN result;
END;
/

-- r7: non-comparison ROWNUM predicate forms must all fail closed —
-- BETWEEN / IN / bare ROWNUM in predicate position have no faithful
-- row_number()/LIMIT form.
CREATE OR REPLACE FUNCTION fnc_r7_rownum_between
  RETURN NUMBER IS
  v_x NUMBER;
BEGIN
  SELECT COUNT(*) INTO v_x FROM r6_t WHERE rownum BETWEEN 1 AND 5;
  RETURN v_x;
END;
/

CREATE OR REPLACE FUNCTION fnc_r7_rownum_in
  RETURN NUMBER IS
  v_x NUMBER;
BEGIN
  SELECT COUNT(*) INTO v_x FROM r6_t WHERE rownum IN (1, 2);
  RETURN v_x;
END;
/

CREATE OR REPLACE FUNCTION fnc_r7_rownum_pred
  RETURN NUMBER IS
  v_x NUMBER;
BEGIN
  SELECT COUNT(*) INTO v_x FROM r6_t WHERE a = rownum;
  RETURN v_x;
END;
/

-- r7: `result` variable vs a table absent from the DDL schema — the
-- region's columns are unknowable, so bare refs keep their names and a
-- manual-review note is emitted instead of guessing.
CREATE OR REPLACE FUNCTION fnc_r7_reserved_unknown
  RETURN VARCHAR2 IS
  result VARCHAR2(10);
BEGIN
  SELECT result INTO result FROM r7_unknown_t WHERE result = 'x';
  RETURN result;
END;
/

CREATE OR REPLACE PROCEDURE prc_r6_main IS
  v_x VARCHAR2(100);
  v_n NUMBER;
BEGIN
  SELECT fnc_r6_concat('a') INTO v_x FROM dual;
  SELECT fnc_r6_decode(v_x) INTO v_x FROM dual;
  SELECT fnc_r6_rownum_lit() INTO v_n FROM dual;
  SELECT fnc_r6_rownum_dyn(3) INTO v_n FROM dual;
  SELECT fnc_r6_reserved_col() INTO v_x FROM dual;
  SELECT fnc_r7_rownum_between() INTO v_n FROM dual;
  SELECT fnc_r7_rownum_in() INTO v_n FROM dual;
  SELECT fnc_r7_rownum_pred() INTO v_n FROM dual;
  SELECT fnc_r7_reserved_unknown() INTO v_x FROM dual;
END;
/
