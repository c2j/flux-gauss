-- issue145-py-sem-031: three semantic defects
-- 1) GOTO state machine entry seeding (loop-top <<label>> before FETCH)
-- 2) %ROWTYPE cursor row must use the flat mapper Map (no r_get_* unwrap)
-- 3) unresolved cross-package call in boolean context must not degrade to
--    a constant-false branch nor comment out active DML
CREATE OR REPLACE PACKAGE pkg_sem031 AS
  PROCEDURE prc_goto_row(p_i_date IN VARCHAR2, p_o_succeed OUT VARCHAR2);
  PROCEDURE prc_unresolved_cond(p_i_date IN VARCHAR2, p_o_succeed OUT VARCHAR2);
  PROCEDURE prc_searched_case(p_accrual_type IN VARCHAR2, p_o_succeed OUT VARCHAR2);
END pkg_sem031;
/
CREATE OR REPLACE PACKAGE BODY pkg_sem031 AS
  PROCEDURE prc_goto_row(p_i_date IN VARCHAR2, p_o_succeed OUT VARCHAR2) IS
    CURSOR c_get_data IS SELECT a, b FROM dual;
    r_get_data c_get_data%ROWTYPE;
    v_step_no VARCHAR2(10) := '';
  BEGIN
    p_o_succeed := '0';
    v_step_no := '1';
    OPEN c_get_data;
    LOOP
      <<error_row>>
      FETCH c_get_data INTO r_get_data;
      EXIT WHEN c_get_data%NOTFOUND;
      IF r_get_data.a = 'x' THEN
        v_step_no := 'bad';
        GOTO error_row;
      END IF;
      IF r_get_data.b = 'y' THEN
        v_step_no := 'skip';
        GOTO skip_row;
      END IF;
      IF r_get_data.a = 'z' THEN
        GOTO error_row;
      END IF;
      v_step_no := r_get_data.a;
      <<skip_row>>
      NULL;
    END LOOP;
    CLOSE c_get_data;
    p_o_succeed := v_step_no;
  END prc_goto_row;

  PROCEDURE prc_unresolved_cond(p_i_date IN VARCHAR2, p_o_succeed OUT VARCHAR2) IS
    v_flag VARCHAR2(10) := '0';
  BEGIN
    p_o_succeed := '0';
    -- cross-package function absent from sources -> unresolved TODO stub
    IF pkg_missing.fnc_missing(p_i_date) = '1' THEN
      UPDATE some_table SET col = 'x' WHERE id = p_i_date;
      v_flag := '1';
    ELSE
      v_flag := '0';
    END IF;
    p_o_succeed := v_flag;
  END prc_unresolved_cond;

  PROCEDURE prc_searched_case(p_accrual_type IN VARCHAR2, p_o_succeed OUT VARCHAR2) IS
    v_start_date VARCHAR2(10) := '20240101';
  BEGIN
    p_o_succeed := '0';
    -- searched CASE (no operand): WHEN holds a full predicate, not a match value
    CASE
      WHEN p_accrual_type = '1' THEN
        v_start_date := '20240102';
      WHEN p_accrual_type IN ('4', '5', '6') THEN
        v_start_date := '20240103';
      ELSE
        v_start_date := '20240104';
    END CASE;
    p_o_succeed := v_start_date;
  END prc_searched_case;
END pkg_sem031;
/
