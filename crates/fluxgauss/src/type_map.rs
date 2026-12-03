/// SQL type name → Java type name
pub static SQL_TO_JAVA: &[(&str, &str)] = &[
    ("bigint", "Long"),
    ("biginteger", "Long"),
    ("integer", "Integer"),
    ("int", "Integer"),
    ("int4", "Integer"),
    ("int8", "Long"),
    ("smallint", "Integer"),
    ("serial", "Integer"),
    ("bigserial", "Long"),
    ("number", "Long"),
    ("numeric", "java.math.BigDecimal"),
    ("decimal", "java.math.BigDecimal"),
    ("real", "Float"),
    ("float4", "Float"),
    ("float8", "Double"),
    ("double precision", "Double"),
    ("double", "Double"),
    ("varchar", "String"),
    ("varchar2", "String"),
    ("character varying", "String"),
    ("char", "String"),
    ("text", "String"),
    ("string", "String"),
    ("boolean", "Boolean"),
    ("bool", "Boolean"),
    ("timestamp", "java.sql.Timestamp"),
    ("timestamp without time zone", "java.sql.Timestamp"),
    ("timestamp with time zone", "java.sql.Timestamp"),
    ("date", "java.sql.Date"),
    ("time", "java.sql.Time"),
    ("bytea", "byte[]"),
    ("blob", "byte[]"),
    ("clob", "String"),
    ("json", "String"),
    ("jsonb", "String"),
    ("uuid", "String"),
    ("record", "Map<String, Object>"),
    ("exception", "Throwable"),
    // XML 类型统一以 String 承载（GETSTRINGVAL 语义），与 _xmlConcat/_xmlElement
    // helper 的 String 返回值一致（PR #143 review，与 Python 侧对齐）。
    ("xmltype", "String"),
    ("xml", "String"),
];

/// SQL type name → MyBatis JdbcType
pub static SQL_TO_JDBC_TYPE: &[(&str, &str)] = &[
    ("bigint", "BIGINT"),
    ("biginteger", "BIGINT"),
    ("integer", "INTEGER"),
    ("int", "INTEGER"),
    ("int4", "INTEGER"),
    ("int8", "BIGINT"),
    ("smallint", "SMALLINT"),
    ("serial", "INTEGER"),
    ("bigserial", "BIGINT"),
    ("number", "NUMERIC"),
    ("numeric", "NUMERIC"),
    ("decimal", "DECIMAL"),
    ("real", "REAL"),
    ("float4", "REAL"),
    ("float8", "DOUBLE"),
    ("double precision", "DOUBLE"),
    ("double", "DOUBLE"),
    ("varchar", "VARCHAR"),
    ("varchar2", "VARCHAR"),
    ("character varying", "VARCHAR"),
    ("char", "CHAR"),
    ("text", "LONGVARCHAR"),
    ("string", "VARCHAR"),
    ("boolean", "BOOLEAN"),
    ("bool", "BOOLEAN"),
    ("timestamp", "TIMESTAMP"),
    ("timestamp without time zone", "TIMESTAMP"),
    ("timestamp with time zone", "TIMESTAMP"),
    ("date", "DATE"),
    ("time", "TIME"),
    ("bytea", "BINARY"),
    ("blob", "BLOB"),
    ("clob", "CLOB"),
    ("json", "VARCHAR"),
    ("jsonb", "VARCHAR"),
    ("uuid", "OTHER"),
    ("exception", "VARCHAR"),
];

/// Python `_CUSTOM_TYPE_PRESETS` 对偶：Oracle/OpenGauss array-type 与
/// RECORD/REF CURSOR 命名约定 → Java 类型。仅在精确 SQL_TO_JAVA 未命中后
/// 按 Python 同序兜底（short_name 精确 → 全名精确 → 子串包含）。
const CUSTOM_TYPE_PRESETS: &[(&str, &str)] = &[
    ("arrytype", "java.util.List<String>"),
    ("arrtype", "java.util.List<String>"),
    ("array_type", "java.util.List<String>"),
    ("arraytype", "java.util.List<String>"),
    ("str_array", "java.util.List<String>"),
    ("string_array", "java.util.List<String>"),
    ("varchar2_array", "java.util.List<String>"),
    ("varchar_array", "java.util.List<String>"),
    ("text_array", "java.util.List<String>"),
    ("char_array", "java.util.List<String>"),
    ("split_tbl", "java.util.List<String>"),
    ("split_array", "java.util.List<String>"),
    ("id_list", "java.util.List<String>"),
    ("string_list", "java.util.List<String>"),
    ("string_tbl", "java.util.List<String>"),
    ("tab_varchar2", "java.util.List<String>"),
    ("tab_varchar", "java.util.List<String>"),
    ("tab_text", "java.util.List<String>"),
    ("tab_char", "java.util.List<String>"),
    ("tab_string", "java.util.List<String>"),
    ("num_array", "java.util.List<java.math.BigDecimal>"),
    ("number_array", "java.util.List<java.math.BigDecimal>"),
    ("number_tbl", "java.util.List<java.math.BigDecimal>"),
    ("decimal_array", "java.util.List<java.math.BigDecimal>"),
    ("dec_array", "java.util.List<java.math.BigDecimal>"),
    ("int_array", "java.util.List<Integer>"),
    ("integer_array", "java.util.List<Integer>"),
    ("int_list", "java.util.List<Integer>"),
    ("integer_list", "java.util.List<Integer>"),
    ("integer_tbl", "java.util.List<Integer>"),
    ("tab_number", "java.util.List<java.math.BigDecimal>"),
    ("tab_integer", "java.util.List<Integer>"),
    ("tab_numeric", "java.util.List<java.math.BigDecimal>"),
    ("long_array", "java.util.List<Long>"),
    ("long_list", "java.util.List<Long>"),
    ("bigint_array", "java.util.List<Long>"),
    ("tab_bigint", "java.util.List<Long>"),
    ("date_array", "java.util.List<java.sql.Date>"),
    ("date_list", "java.util.List<java.sql.Date>"),
    ("date_tbl", "java.util.List<java.sql.Date>"),
    ("timestamp_array", "java.util.List<java.sql.Timestamp>"),
    ("timestamp_list", "java.util.List<java.sql.Timestamp>"),
    ("tab_date", "java.util.List<java.sql.Date>"),
    ("tab_timestamp", "java.util.List<java.sql.Timestamp>"),
    ("bool_array", "java.util.List<Boolean>"),
    ("boolean_array", "java.util.List<Boolean>"),
    ("raw_array", "java.util.List<byte[]>"),
    ("blob_array", "java.util.List<byte[]>"),
    ("byte_array", "java.util.List<byte[]>"),
    ("rec_type", "java.util.Map<String, Object>"),
    ("record_type", "java.util.Map<String, Object>"),
    ("obj_type", "java.util.Map<String, Object>"),
    ("row_type", "java.util.Map<String, Object>"),
    ("sys_refcursor", "java.util.List<java.util.Map<String, Object>>"),
    ("ref_cursor", "java.util.List<java.util.Map<String, Object>>"),
    ("refcursor", "java.util.List<java.util.Map<String, Object>>"),
    ("int4range", "Object"),
    ("int8range", "Object"),
    ("numrange", "Object"),
    ("tsrange", "Object"),
    ("tstzrange", "Object"),
    ("daterange", "Object"),
    ("jsonb_array", "java.util.List<String>"),
    ("json_array", "java.util.List<String>"),
    ("uuid_array", "java.util.List<String>"),
    // Corpus `varchar_table` (TABLE OF VARCHAR2 used as key→value map via
    // `.get("last")`/`.count`) — Python resolves it through the generic
    // `Map<String, Object>` fallback in `sql_type_to_java`; Rust keeps the
    // named-type fallback at `Object`, so pin the convention here to keep
    // decl/return/param sites consistent (fncSplitClob family).
    ("varchar_table", "java.util.Map<String, Object>"),
    // Corpus `numtabletype` (PKG_COMMON_XML_MANAGE/PKG_INST_XML_MANAGE
    // concat_numlist family — `.count`/`(i)`/`.extend`/`.last` collection
    // protocol, TYPE decl not in sources) — same generic Map fallback as
    // Python `sql_type_to_java`; Object typing produced `(List<?>)` casts
    // that CCE on the generated mock args.
    ("numtabletype", "java.util.Map<String, Object>"),
];

/// Look up Java type from SQL type name (case-insensitive).
///
/// Review #129 P0: normalize BEFORE the exact-match table lookup — raw
/// declarations carry precision parens and Oracle aliases
/// (`VARCHAR2(4000)`, `NUMERIC(18,2)`), which previously fell through to
/// `None` → `Object` and produced `List<Object>` where callers expected
/// `List<String>` (delivery-corpus compile break).
pub fn sql_type_to_java(sql_type: &str) -> Option<&'static str> {
    let normalized = crate::extract::normalize_sql_type(sql_type);
    let base = normalized.trim();

    if base.ends_with("[]") {
        return Some("java.util.List<String>");
    }

    if let Some((_, v)) = SQL_TO_JAVA.iter().find(|(k, _)| *k == base) {
        return Some(*v);
    }

    // Issue #144 R1-R1 follow-up (PR #145 L0): preset array/record/REF CURSOR
    // names resolve corpus-wide even when never CREATE TYPE'd —
    // `p_array IN VARCHAR2_ARRAY` previously stayed Object while the body
    // emitted `(List) p_array`, and generated tests passed a String arg.
    let short = base.rsplit('.').next().unwrap_or(base);
    if let Some((_, v)) = CUSTOM_TYPE_PRESETS.iter().find(|(k, _)| *k == short) {
        return Some(*v);
    }
    if let Some((_, v)) = CUSTOM_TYPE_PRESETS.iter().find(|(k, _)| *k == base) {
        return Some(*v);
    }
    CUSTOM_TYPE_PRESETS.iter().find(|(k, _)| short.contains(k) || base.contains(k)).map(|(_, v)| *v)
}

/// Look up JDBC type from SQL type name (case-insensitive)
pub fn sql_type_to_jdbc(sql_type: &str) -> Option<&'static str> {
    let normalized = sql_type.to_lowercase();
    SQL_TO_JDBC_TYPE.iter().find(|(k, _)| *k == normalized).map(|(_, v)| *v)
}

/// Infer SQL type from a column name (heuristic, mirrors Python _infer_type_from_column_name).
/// Used as fallback when %TYPE anchoring can't resolve the actual column type.
pub fn infer_sql_type_from_column_name(column_name: &str) -> &'static str {
    let col = column_name.to_lowercase();
    if col.contains("name")
        || col.contains("txt")
        || col.contains("text")
        || col.contains("info")
        || col.contains("desc")
        || col.contains("msg")
        || col.contains("remark")
        || col.contains("comment")
    {
        return "varchar";
    }
    if col.contains("id") || col.contains("no") || col.contains("seq") {
        if col.contains("num") {
            return "integer";
        }
        return "bigint";
    }
    if col.contains("amount")
        || col.contains("balance")
        || col.contains("price")
        || col.contains("qty")
        || col.contains("quantity")
        || col.contains("total")
        || col.contains("salary")
        || col.contains("pmll")
        || col.contains("rate")
        || col.contains("digits")
        || col.contains("scale")
        || col.contains("days")
    {
        return "numeric";
    }
    if col.contains("date") || col.contains("time") || col.contains("stamp") {
        return "timestamp";
    }
    if col.contains("flag")
        || col.contains("status")
        || col.contains("level")
        || col.contains("type")
        || col.contains("code")
    {
        return "varchar";
    }
    "varchar"
}

/// Map Java type back to JDBC type for MyBatis result mapping
pub fn java_type_to_jdbc(java_type: &str) -> &'static str {
    match java_type {
        "Long" | "long" => "BIGINT",
        "Integer" | "int" => "INTEGER",
        "Float" | "float" => "REAL",
        "Double" | "double" => "DOUBLE",
        "Boolean" | "boolean" => "BOOLEAN",
        "java.sql.Timestamp" => "TIMESTAMP",
        "java.sql.Date" => "DATE",
        "java.sql.Time" => "TIME",
        "java.math.BigDecimal" => "NUMERIC",
        "byte[]" => "BINARY",
        _ => "VARCHAR",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sql_type_to_java_basic() {
        assert_eq!(sql_type_to_java("bigint"), Some("Long"));
        assert_eq!(sql_type_to_java("varchar"), Some("String"));
        assert_eq!(sql_type_to_java("numeric"), Some("java.math.BigDecimal"));
        assert_eq!(sql_type_to_java("boolean"), Some("Boolean"));
    }

    #[test]
    fn test_sql_type_to_java_case_insensitive() {
        assert_eq!(sql_type_to_java("BIGINT"), Some("Long"));
        assert_eq!(sql_type_to_java("VarChar"), Some("String"));
        assert_eq!(sql_type_to_java("TIMESTAMP"), Some("java.sql.Timestamp"));
    }

    #[test]
    fn test_sql_type_to_java_unknown() {
        assert_eq!(sql_type_to_java("unknown_type"), None);
        assert_eq!(sql_type_to_java(""), None);
    }

    #[test]
    fn test_sql_type_to_java_normalizes_precision_and_aliases() {
        // Review #129 P0: raw declarations carry precision parens / Oracle
        // aliases — the lookup must normalize first or `TABLE OF
        // VARCHAR2(4000)` degrades to List<Object> and breaks generated
        // signatures (delivery-corpus compile failure).
        assert_eq!(sql_type_to_java("VARCHAR2(4000)"), Some("String"));
        assert_eq!(sql_type_to_java("varchar2(100)"), Some("String"));
        assert_eq!(sql_type_to_java("NUMERIC(18,2)"), Some("java.math.BigDecimal"));
        assert_eq!(sql_type_to_java("number(10,2)"), Some("Long"));
        assert_eq!(sql_type_to_java("INTEGER"), Some("Integer"));
    }

    #[test]
    fn test_sql_type_to_jdbc_basic() {
        assert_eq!(sql_type_to_jdbc("bigint"), Some("BIGINT"));
        assert_eq!(sql_type_to_jdbc("varchar"), Some("VARCHAR"));
        assert_eq!(sql_type_to_jdbc("numeric"), Some("NUMERIC"));
    }

    #[test]
    fn test_sql_type_to_jdbc_case_insensitive() {
        assert_eq!(sql_type_to_jdbc("INTEGER"), Some("INTEGER"));
        assert_eq!(sql_type_to_jdbc("Boolean"), Some("BOOLEAN"));
    }

    #[test]
    fn test_sql_type_to_jdbc_unknown() {
        assert_eq!(sql_type_to_jdbc("unknown"), None);
    }

    #[test]
    fn test_java_type_to_jdbc() {
        assert_eq!(java_type_to_jdbc("Long"), "BIGINT");
        assert_eq!(java_type_to_jdbc("String"), "VARCHAR");
        assert_eq!(java_type_to_jdbc("java.math.BigDecimal"), "NUMERIC");
        assert_eq!(java_type_to_jdbc("java.sql.Timestamp"), "TIMESTAMP");
        assert_eq!(java_type_to_jdbc("byte[]"), "BINARY");
    }

    #[test]
    fn test_all_sql_to_java_entries_unique() {
        let mut seen = std::collections::HashSet::new();
        for (k, _) in SQL_TO_JAVA {
            assert!(seen.insert(*k), "Duplicate SQL type key: {}", k);
        }
    }

    #[test]
    fn test_all_sql_to_jdbc_entries_unique() {
        let mut seen = std::collections::HashSet::new();
        for (k, _) in SQL_TO_JDBC_TYPE {
            assert!(seen.insert(*k), "Duplicate SQL type key: {}", k);
        }
    }
}
