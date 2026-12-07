-- Issue #169 r15/B3: EXECUTE IMMEDIATE <runtime sql> [USING …] [INTO v]
-- whose SQL text cannot be statically reconstructed (record field +
-- concat) must emit the runtime JdbcTemplate channel
-- (_execDynamicValue / _execDynamicUpdate + _rewriteDynamicBinds),
-- not a DYNAMIC-SQL-NO-CHANNEL stub with the INTO target dropped.

CREATE OR REPLACE PACKAGE issue_169_dyn_channel IS
  PROCEDURE run_query;
END issue_169_dyn_channel;

CREATE OR REPLACE PACKAGE BODY issue_169_dyn_channel IS
  PROCEDURE run_query IS
    v_val   VARCHAR2(200);
    v_cnt   NUMBER;
    CURSOR c1 IS SELECT sql_text, k1, k2 FROM t_dyn_src;
    r1      c1%ROWTYPE;
  BEGIN
    OPEN c1;
    LOOP
      FETCH c1 INTO r1;
      EXIT WHEN c1%NOTFOUND;
      BEGIN
        EXECUTE IMMEDIATE r1.sql_text || ' AND handle_date = :1'
            INTO v_val
            USING r1.k1, r1.k2;
        IF v_val IS NOT NULL THEN
          UPDATE t_dyn_dst SET note = v_val WHERE id = r1.k1;
        END IF;
      EXCEPTION WHEN OTHERS THEN
        v_val := '';
      END;
      BEGIN
        EXECUTE IMMEDIATE r1.sql_text || ' WHERE id = :2'
            USING r1.k1, r1.k2;
      EXCEPTION WHEN OTHERS THEN
        NULL;
      END;
    END LOOP;
    CLOSE c1;
  END run_query;
END issue_169_dyn_channel;
