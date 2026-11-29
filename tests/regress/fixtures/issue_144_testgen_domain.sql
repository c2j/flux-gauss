-- Issue #144 batch7: mvn test 运行期失败分族回归。
-- 覆盖生成器侧可修族：
--  a) 参数枚举域字面量（Objects.equals/IF-ELSIF 守卫）→ 测试参取域内值
--  b) 行列枚举域字面量（_row.get("csbs_status") → contains("1","3")）→ mock 行取域内值
--  c) VARCHAR2 日期参数 → "20240101"（substr/to_date 语料惯例）
--  d) to_char(...,'fm000000000#') → DecimalFormat 合法掩码（fm 剥离 + #/0 重排）
--  e) replace() NULL 实参 → _oracleStrReplace（Oracle NULL 传播，非 NPE）
--  f) 未实现包函数 TODO-null 返回 → 成功测试跳过 assertNotNull
CREATE OR REPLACE PACKAGE issue_144_testgen_domain IS
    FUNCTION fnc_pick_day(
        p_mode       IN VARCHAR2,
        p_start_date IN VARCHAR2,
        p_end_date   IN VARCHAR2
    ) RETURN VARCHAR2;

    FUNCTION fnc_pad_seq(p_num IN NUMBER) RETURN VARCHAR2;
    FUNCTION fnc_fmt_seq(p_s IN VARCHAR2) RETURN VARCHAR2;
END issue_144_testgen_domain;
/

CREATE OR REPLACE PACKAGE BODY issue_144_testgen_domain IS
    FUNCTION fnc_pick_day(
        p_mode       IN VARCHAR2,
        p_start_date IN VARCHAR2,
        p_end_date   IN VARCHAR2
    ) RETURN VARCHAR2 IS
        v_day VARCHAR2(8);
        v_cnt NUMBER;
    BEGIN
        -- a) 参数枚举守卫：域字面量 'FAST'/'SLOW'
        IF p_mode = 'FAST' THEN
            v_day := p_start_date;
        ELSIF p_mode = 'SLOW' THEN
            v_day := p_end_date;
        ELSE
            v_day := '00000000';
        END IF;
        -- c) 日期串数值化：substr(p_start_date,5,2) 需要 YYYYMMDD 形态
        v_cnt := TO_NUMBER(SUBSTR(p_start_date, 5, 2));
        -- d) Oracle fm 掩码 → Java DecimalFormat
        -- e) replace 三参形态 → _oracleStrReplace
        RETURN TO_CHAR(v_cnt, 'fm000000000#') || '|' || REPLACE(v_day, ':x', v_day);
    END;

    FUNCTION fnc_pad_seq(p_num IN NUMBER) RETURN VARCHAR2 IS
    BEGIN
        RETURN TO_CHAR(p_num, 'fm000000000#');
    END;

    -- g) to_char 日期实参已是 Date 类型 → SimpleDateFormat.format(date)
    --    直取（不得走 Timestamp.valueOf(String.valueOf(date))——无时间部分）
    -- h) to_char(SEQ.NEXTVAL, 掩码) → 桩 null 不能喂 DecimalFormat.format
    FUNCTION fnc_fmt_seq(p_s IN VARCHAR2) RETURN VARCHAR2 IS
        v_d DATE;
    BEGIN
        v_d := TO_DATE(p_s, 'YYYY-MM-DD');
        RETURN TO_CHAR(v_d, 'YYYYMMDD') || '|' || TO_CHAR(seq_issue144tg_pad.NEXTVAL, 'fm000000000#');
    END;
END issue_144_testgen_domain;
/

CREATE OR REPLACE PACKAGE pkg_issue144tg_caller IS
    FUNCTION fnc_flow(p_id IN VARCHAR2) RETURN VARCHAR2;
    FUNCTION fnc_row_flow(p_id IN VARCHAR2) RETURN VARCHAR2;
    FUNCTION fnc_dom_node(p_node IN VARCHAR2) RETURN pkg_dbe_xml.domnode;
END pkg_issue144tg_caller;
/

CREATE OR REPLACE PACKAGE BODY pkg_issue144tg_caller IS
    -- a)+d) 同文件跨包调用（#70 合并 → this.fncPickDay）+ 域字面量参数
    FUNCTION fnc_flow(p_id IN VARCHAR2) RETURN VARCHAR2 IS
        v_msg VARCHAR2(100);
    BEGIN
        v_msg := issue_144_testgen_domain.fnc_pick_day('FAST', '20240101', '20241231');
        v_msg := issue_144_testgen_domain.fnc_pad_seq(7) || p_id || v_msg;
        RETURN v_msg;
    END;

    -- b) 行列枚举域：csbs_status ∈ {'1','3'} 守卫 + '9' 分支
    FUNCTION fnc_row_flow(p_id IN VARCHAR2) RETURN VARCHAR2 IS
        v_status VARCHAR2(10);
        v_msg    VARCHAR2(100);
    BEGIN
        SELECT t.csbs_status, t.note_text
          INTO v_status, v_msg
          FROM t_issue144tg t
         WHERE t.id = p_id;
        IF v_status IN ('1', '3') THEN
            v_msg := 'send';
        ELSIF v_status = '9' THEN
            v_msg := 'reject';
        ELSE
            v_msg := 'skip';
        END IF;
        RETURN v_msg;
    END;

    -- f) 未实现包函数 → TODO-null 桩返回，return 变量 → 跳过 assertNotNull
    --    （外部 record 类型 → Map<String,Object>，与语料 DBE_XMLDOM.DOMNODE 同构）
    FUNCTION fnc_dom_node(p_node IN VARCHAR2) RETURN pkg_dbe_xml.domnode IS
        v_node pkg_dbe_xml.domnode;
    BEGIN
        v_node := pkg_dbe_xml.dom_getnodes(p_node);
        RETURN v_node;
    END;
END pkg_issue144tg_caller;
/
