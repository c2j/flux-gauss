CREATE OR REPLACE PACKAGE issue_169_lengthb_cmp AS
  PROCEDURE prc_len_cmp(p_in VARCHAR2, p_out OUT VARCHAR2);
END issue_169_lengthb_cmp;
/
CREATE OR REPLACE PACKAGE BODY issue_169_lengthb_cmp AS
  PROCEDURE prc_len_cmp(p_in VARCHAR2, p_out OUT VARCHAR2) IS
    v_x VARCHAR2(100);
  BEGIN
    v_x := p_in;
    IF LENGTHB(v_x) > 1 THEN
      p_out := 'long';
    ELSE
      p_out := 'short';
    END IF;
  END prc_len_cmp;
END issue_169_lengthb_cmp;
/
