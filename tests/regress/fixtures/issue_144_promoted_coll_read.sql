-- Issue #144 R2-P1: a promoted collection carrier (AtomicReference<Map<..>>)
-- keeps indexed element reads `v_arr(key)` valid only after unwrapping the
-- carrier — `AR.get(arg)` has no such overload. Reads nested inside call
-- argument lists (this./Service. call lines) hit the promoted-read patcher's
-- skip patterns and previously escaped the `var.get(key)` →
-- `var.get().get(key)` rewrite (BigfundService vBicArray, sortjavac errors).

CREATE OR REPLACE PACKAGE pkg_coll_read IS
    TYPE num_table IS TABLE OF NUMBER;
    PROCEDURE prc_fill(p_arr IN OUT num_table, p_tag IN VARCHAR2);
    PROCEDURE prc_consume(p_a IN NUMBER, p_b IN VARCHAR2);
    PROCEDURE prc_drive;
END pkg_coll_read;
/

CREATE OR REPLACE PACKAGE BODY pkg_coll_read IS
    PROCEDURE prc_fill(p_arr IN OUT num_table, p_tag IN VARCHAR2) IS
    BEGIN
        p_arr(1) := 10;
        p_arr(2) := 20;
    END;

    PROCEDURE prc_consume(p_a IN NUMBER, p_b IN VARCHAR2) IS
    BEGIN
        NULL;
    END;

    PROCEDURE prc_drive IS
        v_arr num_table;
        v_tag VARCHAR2(10);
        v_after NUMBER;
    BEGIN
        v_tag := 'x';
        prc_fill(v_arr, v_tag);
        -- indexed read inside a call argument list: carrier must be
        -- unwrapped before the keyed element access
        prc_consume(v_arr(1), v_tag);
        v_after := v_arr(2);
    END;
END pkg_coll_read;
/
