-- Issue #190：openGauss 原生支持 Oracle (+) 外连接标记。
-- 转换器不得把 `t.col(+)` 剥成 `t.col`（那会把外连接静默改成内连接）。
-- 该 fixture 同时守住 mapper golden 的端到端形态（P0-1）。
CREATE TABLE oj190_a (
  id   NUMBER,
  name VARCHAR2(20)
);

CREATE TABLE oj190_b (
  id   NUMBER,
  code VARCHAR2(20)
);

CREATE OR REPLACE PACKAGE pkg_oj190 AS
  PROCEDURE prc_copy;
END pkg_oj190;
/

CREATE OR REPLACE PACKAGE BODY pkg_oj190 AS
  PROCEDURE prc_copy IS
  BEGIN
    INSERT INTO oj190_a(id, name)
    SELECT a.id, b.code
      FROM oj190_a a, oj190_b b
     WHERE a.id = b.id(+)
       AND b.code(+) = 'X';
  END prc_copy;
END pkg_oj190;
/
