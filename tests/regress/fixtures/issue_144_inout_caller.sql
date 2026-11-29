-- Issue #144 R1-P2: the parser reports `IN OUT` parameters with mode
-- "IN OUT", which `Parameter.is_out` (OUT/INOUT only) rejected — the param
-- stayed a plain local, assignments never reached the caller, and call-site
-- promotion treated it as IN. Mode is now normalized to INOUT so the full
-- carrier path applies: callee signature takes AtomicReference, caller-side
-- locals are promoted and post-call reads use .get() (write-back visible).

CREATE OR REPLACE PACKAGE pkg_inout_callee IS
    PROCEDURE prc_set(p_i_id IN NUMBER, p_o_msg IN OUT VARCHAR2, p_o_num IN OUT NUMBER);
END pkg_inout_callee;
/

CREATE OR REPLACE PACKAGE BODY pkg_inout_callee IS
    PROCEDURE prc_set(p_i_id IN NUMBER, p_o_msg IN OUT VARCHAR2, p_o_num IN OUT NUMBER) IS
    BEGIN
        p_o_msg := 'set-' || p_i_id;
        p_o_num := p_i_id * 10;
    END;
END pkg_inout_callee;
/

CREATE OR REPLACE PACKAGE pkg_inout_caller IS
    PROCEDURE prc_drive(p_x IN NUMBER);
END pkg_inout_caller;
/

CREATE OR REPLACE PACKAGE BODY pkg_inout_caller IS
    PROCEDURE prc_drive(p_x IN NUMBER) IS
        v_msg   VARCHAR2(500);
        v_num   NUMBER;
        v_after VARCHAR2(500);
    BEGIN
        v_msg := 'before';
        v_num := 1;
        pkg_inout_callee.prc_set(p_x, v_msg, v_num);
        -- IN OUT write-back: both locals must hold the callee's new values here
        v_after := v_msg;
        IF v_num > 5 THEN
            v_after := v_after || '-big';
        END IF;
    END;
END pkg_inout_caller;
/
