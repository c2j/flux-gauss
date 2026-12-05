CREATE TABLE t_i176_177 (id NUMBER, v VARCHAR2(100));

CREATE OR REPLACE PACKAGE pkg_i176_177 IS
    PROCEDURE prc_map_fill(p_id IN NUMBER, p_m IN OUT map_object);
    PROCEDURE prc_map_local(p_id IN NUMBER);
    PROCEDURE prc_loop_escape(p_id IN NUMBER);
END pkg_i176_177;
/

CREATE OR REPLACE PACKAGE BODY pkg_i176_177 IS
    -- #177: map_object IN OUT param — member assign + ad_item + map_value
    -- must reach the AtomicReference carrier, never `.get()`-unwrap it.
    PROCEDURE prc_map_fill(p_id IN NUMBER, p_m IN OUT map_object) IS
        v_k VARCHAR2(100);
    BEGIN
        p_m.k1 := 'direct';
        map_object.ad_item(p_m, 'k2', 'v2');
        v_k := map_object.map_value(p_m, 'k1');
        p_id := p_id + 1;
    END prc_map_fill;

    -- #177: local map_object with declare-init, promoted to
    -- AtomicReference via the OUT-arg call + COMMIT segmentation.
    PROCEDURE prc_map_local(p_id IN NUMBER) IS
        v_map map_object := map_object.map_object();
        v_x   VARCHAR2(100);
        v_n   NUMBER;
    BEGIN
        map_object.ad_item(v_map, 'a', '1');
        prc_map_fill(p_id, v_map);
        v_x := map_object.map_value(v_map, 'k1');
        v_n := map_object.count(v_map);
        v_map.k9 := 'tail';
        INSERT INTO t_i176_177 (id, v) VALUES (p_id, v_x);
        COMMIT;
        map_object.ad_item(v_map, 'b', '2');
    END prc_map_local;

    -- #176: labeled break inside a COMMIT-segmented body — the emitted
    -- segment must keep an escaping terminator (or fail closed to
    -- unsegmented), never ship a `while (true)` dead loop.
    PROCEDURE prc_loop_escape(p_id IN NUMBER) IS
        v_i NUMBER := 0;
        v_hit NUMBER := 0;
    BEGIN
        <<main_loop>>
        LOOP
            v_i := v_i + 1;
            IF v_i > 3 THEN
                EXIT main_loop;
            END IF;
            INSERT INTO t_i176_177 (id, v) VALUES (p_id, 'iter' || v_i);
            IF v_i = 2 THEN
                COMMIT;
            END IF;
        END LOOP;
        SELECT COUNT(*) INTO v_hit FROM t_i176_177 WHERE id = p_id;
        p_id := v_hit;
    END prc_loop_escape;
END pkg_i176_177;
/
