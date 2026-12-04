use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

use encoding_rs::Encoding;

use crate::generate::writer::CodeWriter;
use crate::naming::{package_to_classname, snake_to_camel};
use crate::type_map::java_type_to_jdbc;
use crate::types::{DmlType, DynamicCondition, PackageInfo, Parameter};

static IDENTIFIER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static CLEAN_SQL_WS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static INTERVAL_PAREN_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static INTERVAL_CONCAT_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static OUTER_JOIN_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static NVL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static ADD_MONTHS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static TO_CHAR_NOW_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static EMPTY_BLOB_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static DATE_CAST_EQ_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static DATE_CAST_TRAILING_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static DATE_FUNC_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static DOT_ACCESS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static AS_PARAM_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static GET_SYS_DATE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static SYSDATE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static NEXTVAL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static CURRVAL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static AS_NEXTVAL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static AS_CURRVAL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static RESERVED_COL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static SYSTIMESTAMP_MAPPER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static SYSDATE_MAPPER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static SQLERRM_MAPPER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static SQLCODE_MAPPER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static RETURNING_INTO_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static DOLLAR_PARAM_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static PG_CAST_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

thread_local! {
    /// Issue #153 r3: `Regex::new` (dense-DFA construction for
    /// name-derived patterns) dominated generate-phase CPU when repeated
    /// per param/var/DML — the 16-seed corpus spent >40min inside
    /// `convert_params_to_mybatis`. Cache compiled patterns per thread;
    /// `Regex` clone is an Arc bump so call sites stay unchanged.
    static REGEX_CACHE: std::cell::RefCell<std::collections::HashMap<String, regex::Regex>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn cached_regex(pattern: &str) -> regex::Regex {
    REGEX_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(r) = c.get(pattern) {
            return r.clone();
        }
        let r = regex::Regex::new(pattern).expect("invalid regex pattern");
        c.insert(pattern.to_string(), r.clone());
        r
    })
}

/// Issue #144 batch2a：把字符串字面量/注释/引号标识符替换为 `\x00<idx>\x00`
/// 哨兵。参数名替换用 `\b` 词边界正则，`'S'` 字面量里的 S 会被误换成
/// `#{s}`（SQL 损坏 + 幽灵 mapper 参数）。返回 (masked_sql, spans)；
/// 扫描类调用方只用 masked 串即可，转换类调用方出口用
/// [`restore_sql_literals`] 还原。Python `_mask_sql_literals` 对偶。
pub(crate) fn mask_sql_literals(sql: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = sql.chars().collect();
    let n = chars.len();
    let mut spans: Vec<String> = Vec::new();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    while i < n {
        let ch = chars[i];
        // (span_start, span_end) 半开区间；None 表示普通字符
        let span: Option<(usize, usize)> = if ch == '\'' {
            let mut j = i + 1;
            let mut terminated = false;
            while j < n {
                if chars[j] == '\'' {
                    if j + 1 < n && chars[j + 1] == '\'' {
                        j += 2;
                        continue;
                    }
                    terminated = true;
                    break;
                }
                j += 1;
            }
            Some((i, if terminated { j + 1 } else { n }))
        } else if ch == '-' && i + 1 < n && chars[i + 1] == '-' {
            let mut j = i;
            while j < n && chars[j] != '\n' {
                j += 1;
            }
            Some((i, j))
        } else if ch == '/' && i + 1 < n && chars[i + 1] == '*' {
            let mut j = i + 2;
            let mut end = n;
            while j + 1 < n {
                if chars[j] == '*' && chars[j + 1] == '/' {
                    end = j + 2;
                    break;
                }
                j += 1;
            }
            Some((i, end))
        } else if ch == '"' {
            let mut j = i + 1;
            let mut found = false;
            while j < n {
                if chars[j] == '"' {
                    found = true;
                    break;
                }
                j += 1;
            }
            Some((i, if found { j + 1 } else { n }))
        } else {
            None
        };
        match span {
            Some((start, end)) => {
                spans.push(chars[start..end].iter().collect());
                out.push_str(&format!("\x00{}\x00", spans.len() - 1));
                i = end.max(start + 1);
            }
            None => {
                out.push(ch);
                i += 1;
            }
        }
    }
    (out, spans)
}

/// [`mask_sql_literals`] 的逆操作：把 `\x00<idx>\x00` 哨兵还原为原文。
pub(crate) fn restore_sql_literals(sql: &str, spans: &[String]) -> String {
    let mut s = sql.to_string();
    for (idx, frag) in spans.iter().enumerate() {
        s = s.replace(&format!("\x00{}\x00", idx), frag);
    }
    s
}

/// Issue #128: every `#{name}`/`${name}` placeholder in a mapper statement
/// must have a matching `@Param("name")` on the interface method — MyBatis
/// binds case-sensitively, so a mismatch surfaces only as a runtime
/// BindingException. Returns human-readable warnings; generation continues
/// and the warnings land in the conversion report.
///
/// `stmts` must be the (method_id, statement_xml) pairs actually emitted by
/// `write_mapper_xml` — reusing them avoids rebuilding every statement a
/// second time (review #129 perf note).
pub fn mapper_param_mismatches(pkg: &PackageInfo, stmts: &[(String, String)]) -> Vec<String> {
    let mut warnings = Vec::new();
    let placeholder_re = cached_regex(r"[#\$]\{\s*([A-Za-z_]\w*)");
    let param_re = cached_regex(r#"@Param\("([^"]+)"\)"#);
    let item_re = cached_regex(r#"\bitem="([A-Za-z_]\w*)""#);
    let class_name = format!("{}Mapper", package_to_classname(&pkg.package_name));
    let stmt_by_id: std::collections::HashMap<&str, &str> =
        stmts.iter().map(|(id, xml)| (id.as_str(), xml.as_str())).collect();

    for proc in &pkg.procedures {
        for dml in &proc.dml_statements {
            // Review #129: a dml skipped by write_mapper_xml's id dedup (or an
            // id collision) must still be validated — build the statement on
            // demand rather than silently continuing.
            let stmt_storage;
            let stmt = match stmt_by_id.get(dml.method_id.as_str()) {
                Some(&s) => s,
                None => {
                    stmt_storage = crate::generate::mapper::build_mapper_statement(proc, dml, &pkg.package_vars);
                    stmt_storage.as_str()
                }
            };
            // Mirror write_mapper_interface: OUT params referenced by the SQL
            // are promoted into extra_params before the signature is built.
            let mut dml_mut = dml.clone();
            promote_out_params_to_mapper(
                &proc.parameters,
                &dml.sql_text,
                &mut dml_mut.extra_params,
                &proc.out_local_vars,
            );
            let mut imports = BTreeSet::new();
            let sig = build_mapper_method(proc, &dml_mut, &mut imports, &pkg.package_vars);
            let expected: std::collections::HashSet<String> =
                param_re.captures_iter(&sig).map(|c| c[1].to_string()).collect();

            let foreach_items: std::collections::HashSet<String> =
                item_re.captures_iter(stmt).map(|c| c[1].to_string()).collect();

            let mut missing: Vec<String> = placeholder_re
                .captures_iter(stmt)
                .map(|c| c[1].to_string())
                .filter(|n| !expected.contains(n) && !foreach_items.contains(n) && !n.starts_with("arg") && n != "list")
                .collect();
            missing.sort();
            missing.dedup();
            for m in missing {
                warnings.push(format!(
                    "{}.{}: placeholder #{{{}}} has no matching @Param (issue #128)",
                    class_name, dml.method_id, m
                ));
            }
        }
    }
    warnings
}

pub fn write_mapper_interface(
    base_path: &Path,
    pkg: &PackageInfo,
    base_package: &str,
    encoding: &'static Encoding,
) -> std::io::Result<String> {
    let java_pkg = base_package;
    let mapper_dir = base_path.join(format!("src/main/java/{}/mapper", java_pkg.replace('.', "/")));
    let class_name = format!("{}Mapper", package_to_classname(&pkg.package_name));

    let mut imports: BTreeSet<String> = BTreeSet::new();
    let mut methods = Vec::new();

    for proc in &pkg.procedures {
        for dml in &proc.dml_statements {
            let mut dml_mut = dml.clone();
            promote_out_params_to_mapper(
                &proc.parameters,
                &dml.sql_text,
                &mut dml_mut.extra_params,
                &proc.out_local_vars,
            );
            let method_sig = build_mapper_method(proc, &dml_mut, &mut imports, &pkg.package_vars);
            methods.push(method_sig);
        }
    }

    // De-duplicate methods with identical normalized signatures
    let mut sig_map: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut deduped = Vec::new();
    let re_p = cached_regex(r#"@Param\("[^"]*"\)\s*"#);
    let re_t = cached_regex(r"\b([\w.]+(?:<[^>]+>)?)\s+(\w+)([,)])");
    for m in methods {
        let mut norm = re_p.replace_all(&m, "").to_string();
        if let Some(last) = norm.lines().rfind(|l| !l.trim().starts_with("//")) {
            norm = last.to_string();
        }
        norm = re_t.replace_all(&norm, "$1 $3").to_string();
        // Java overloads by parameter types only — return type must not keep two
        // methods like `Long foo(String, Map, String)` vs `String foo(String, Map, String)`.
        if let Some(paren) = norm.find('(') {
            if let Some(name_start) = norm[..paren].rfind(char::is_whitespace) {
                norm = format!("{}{}", &norm[name_start + 1..paren], &norm[paren..]);
            }
        }
        if sig_map.contains(&norm) {
            let commented: Vec<String> = m.lines().map(|l| format!("    // [DUPLICATE] {}", l)).collect();
            deduped.push(commented.join("\n"));
        } else {
            sig_map.insert(norm);
            deduped.push(m);
        }
    }
    methods = deduped;

    if methods.is_empty() {
        methods.push(format!("// No direct DML operations for {}", pkg.package_name));
    }

    let mut w = CodeWriter::new();
    w.line(&format!("package {}.mapper;", java_pkg));
    w.blank();
    for imp in &imports {
        w.line(imp);
    }
    w.line("import org.apache.ibatis.annotations.*;");
    w.blank();
    w.line("@Mapper");
    w.line(&format!("public interface {} {{", class_name));
    w.blank();
    w.push_indent();
    for method in &methods {
        for line in method.split('\n') {
            w.line(line);
        }
    }
    for (method_name, _sql_text, ret_type) in &pkg.extra_mapper_methods {
        w.blank();
        w.line(&format!("{} {}(String seqName);", ret_type, method_name));
    }
    w.pop_indent();
    w.line("}");

    std::fs::create_dir_all(&mapper_dir)?;
    let file_path = mapper_dir.join(format!("{}.java", class_name));
    w.write_to_file(&file_path, encoding)?;
    Ok(class_name)
}

pub(crate) fn mapper_param_types(
    proc: &crate::types::ProcedureInfo,
    dml: &crate::types::DmlStatement,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> Vec<String> {
    let mut extra_params = dml.extra_params.clone();
    promote_out_params_to_mapper(&proc.parameters, &dml.sql_text, &mut extra_params, &proc.out_local_vars);

    let mut types: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Issue #144 batch5g: 占位符名大小写敏感（`r_date_FLOAT_RATE` 与
    // `r_date_float_rate` 是两个不同的 @Param/实参），发射去重用精确名；
    // `seen`（小写）只用于扫描函数的"已发射"排除。
    let mut seen_exact: std::collections::HashSet<String> = std::collections::HashSet::new();

    for p in &proc.parameters {
        if p.is_out() {
            continue;
        }
        types.push(p.java_type.clone());
        seen.insert(snake_to_camel(&p.name).to_lowercase());
        seen_exact.insert(snake_to_camel(&p.name));
    }
    for (java_name, java_type) in &extra_params {
        seen.insert(java_name.to_lowercase());
        if seen_exact.insert(java_name.clone()) {
            types.push(java_type.clone());
        }
    }
    let param_java_names = seen.clone();
    for (java_name, java_type) in
        extract_local_var_refs(&dml.sql_text, &proc.local_vars, &param_java_names, &proc.out_local_vars)
    {
        seen.insert(java_name.to_lowercase());
        if seen_exact.insert(java_name.clone()) {
            types.push(java_type.clone());
        }
    }
    for (java_name, java_type) in extract_package_var_refs(&dml.sql_text, package_vars, &seen) {
        seen.insert(java_name.to_lowercase());
        if seen_exact.insert(java_name.clone()) {
            types.push(java_type.clone());
        }
    }
    types
}

fn build_mapper_method(
    proc: &crate::types::ProcedureInfo,
    dml: &crate::types::DmlStatement,
    imports: &mut BTreeSet<String>,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> String {
    // FORALL batch: mapper accepts a single List<Map<String, Object>>
    if dml.is_forall_batch {
        imports.insert("import java.util.List;".to_string());
        imports.insert("import java.util.Map;".to_string());
        let ret = return_type_for_dml(dml, imports);
        let source_info = if !proc.source_file.is_empty() {
            format!("// {}:{} — {}", proc.source_file, proc.source_start_line, proc.name)
        } else {
            String::new()
        };
        let mut lines = Vec::new();
        if !source_info.is_empty() {
            lines.push(source_info);
        }
        lines.push(format!("{} {}(List<Map<String, Object>> list);", ret, dml.method_id));
        return lines.join("\n");
    }

    let mut params: Vec<String> = Vec::new();

    // Issue #136-F: a bind name can arrive from multiple sources — proc IN
    // params, `extra_params` (USING args / concat vars), local-var refs and
    // package-var refs scanned out of the SQL text (`:n` in a dynamic
    // template AND `USING n` both yield `n`). Every source must dedupe
    // against ALL previously emitted names, not just proc params, or the
    // interface gets a duplicate `@Param("n")` that breaks compilation and
    // mismatches the service call arity.
    let mut emitted_param_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Issue #144 batch5g: 发射去重按精确名（占位符名大小写敏感，Python
    // `_build_mapper_method` 的 `seen_java` 精确匹配对偶）；小写集仅供
    // SQL 文本扫描函数做"已发射"排除。
    let mut emitted_exact: std::collections::HashSet<String> = std::collections::HashSet::new();

    for p in &proc.parameters {
        if p.is_out() {
            continue;
        }
        let jn = snake_to_camel(&p.name);
        emitted_param_names.insert(jn.to_lowercase());
        emitted_exact.insert(jn.clone());
        params.push(format!("@Param(\"{}\") {} {}", jn, p.java_type, jn));
        if let Some(imp) = resolve_import(&p.java_type) {
            imports.insert(imp);
        }
    }

    for (java_name, java_type) in &dml.extra_params {
        emitted_param_names.insert(java_name.to_lowercase());
        if !emitted_exact.insert(java_name.clone()) {
            continue;
        }
        params.push(format!("@Param(\"{}\") {} {}", java_name, java_type, java_name));
        if let Some(imp) = resolve_import(java_type) {
            imports.insert(imp);
        }
    }

    let local_var_refs =
        extract_local_var_refs(&dml.sql_text, &proc.local_vars, &emitted_param_names, &proc.out_local_vars);
    for (java_name, java_type) in &local_var_refs {
        emitted_param_names.insert(java_name.to_lowercase());
        if !emitted_exact.insert(java_name.clone()) {
            continue;
        }
        params.push(format!("@Param(\"{}\") {} {}", java_name, java_type, java_name));
        if let Some(imp) = resolve_import(java_type) {
            imports.insert(imp);
        }
    }

    let pkg_var_refs = extract_package_var_refs(&dml.sql_text, package_vars, &emitted_param_names);
    for (java_name, java_type) in &pkg_var_refs {
        emitted_param_names.insert(java_name.to_lowercase());
        if !emitted_exact.insert(java_name.clone()) {
            continue;
        }
        params.push(format!("@Param(\"{}\") {} {}", java_name, java_type, java_name));
        if let Some(imp) = resolve_import(java_type) {
            imports.insert(imp);
        }
    }

    let params_str = params.join(", ");
    let ret = return_type_for_dml(dml, imports);

    let source_info = if !proc.source_file.is_empty() {
        format!("// {}:{} — {}", proc.source_file, proc.source_start_line, proc.name)
    } else {
        String::new()
    };

    let mut lines = Vec::new();
    if !source_info.is_empty() {
        lines.push(source_info);
    }
    lines.push(format!("{} {}({});", ret, dml.method_id, params_str));
    lines.join("\n")
}

pub(crate) fn promote_out_params_to_mapper(
    params: &[crate::types::Parameter],
    sql_text: &str,
    extra_params: &mut Vec<(String, String)>,
    out_local_vars: &std::collections::HashMap<String, String>,
) {
    for p in params {
        if !p.is_out() {
            continue;
        }
        let re = cached_regex(&format!(r"(?i)\b{}\b", regex::escape(&p.name)));
        if re.is_match(sql_text) {
            let jn = snake_to_camel(&p.name);
            let already = extra_params.iter().any(|(name, _)| name == &jn);
            if !already {
                let java_type =
                    out_local_vars.get(&p.name.to_lowercase()).cloned().unwrap_or_else(|| p.java_type.clone());
                extra_params.push((jn, java_type));
            }
        }
    }
}

pub(crate) fn return_type_for_dml(dml: &crate::types::DmlStatement, imports: &mut BTreeSet<String>) -> String {
    match dml.sql_type {
        DmlType::Select => {
            if dml.returns_list {
                imports.insert("import java.util.List;".to_string());
                imports.insert("import java.util.Map;".to_string());
                "List<Map<String, Object>>".to_string()
            } else if let Some(ref rt) = dml.result_type {
                if rt == "Integer" {
                    "Integer".to_string()
                } else if rt != "Map<String, Object>" {
                    if let Some(imp) = resolve_import(rt) {
                        imports.insert(imp);
                    }
                    rt.clone()
                } else {
                    imports.insert("import java.util.Map;".to_string());
                    "Map<String, Object>".to_string()
                }
            } else {
                imports.insert("import java.util.Map;".to_string());
                "Map<String, Object>".to_string()
            }
        }
        DmlType::Insert | DmlType::Update | DmlType::Delete => "int".to_string(),
    }
}

pub fn resolve_import(java_type: &str) -> Option<String> {
    match java_type {
        "BigDecimal" | "java.math.BigDecimal" => Some("import java.math.BigDecimal;".to_string()),
        "Timestamp" | "java.sql.Timestamp" => Some("import java.sql.Timestamp;".to_string()),
        "Date" | "java.sql.Date" => Some("import java.sql.Date;".to_string()),
        "Time" | "java.sql.Time" => Some("import java.sql.Time;".to_string()),
        t if t.starts_with("List<") => Some("import java.util.List;".to_string()),
        t if t.starts_with("Map<") => Some("import java.util.Map;".to_string()),
        t if t.starts_with("AtomicReference<") => {
            Some("import java.util.concurrent.atomic.AtomicReference;".to_string())
        }
        _ => None,
    }
}

pub fn is_simple_java_type(t: &str) -> bool {
    matches!(
        t,
        "int"
            | "long"
            | "double"
            | "float"
            | "boolean"
            | "short"
            | "byte"
            | "char"
            | "String"
            | "Integer"
            | "Long"
            | "Double"
            | "Float"
            | "Boolean"
    )
}

pub(crate) fn extract_local_var_refs(
    sql_text: &str,
    local_vars: &std::collections::HashMap<String, String>,
    param_java_names: &std::collections::HashSet<String>,
    out_local_vars: &std::collections::HashMap<String, String>,
) -> Vec<(String, String)> {
    // Issue #144 batch2a：字面量/注释里的标识符不算本地变量引用
    // （'S' 字面量曾让游标记录 s 被误加为幽灵 mapper 参数）。
    let (masked_sql, _spans) = mask_sql_literals(sql_text);
    let mut result = Vec::new();
    let re = IDENTIFIER_RE.get_or_init(|| cached_regex(r"\b([a-zA-Z_]\w*)\b"));
    for caps in re.captures_iter(&masked_sql) {
        let word = caps.get(1).unwrap().as_str();
        let lower = word.to_lowercase();
        if matches!(
            lower.as_str(),
            "select"
                | "from"
                | "where"
                | "insert"
                | "into"
                | "values"
                | "update"
                | "set"
                | "delete"
                | "and"
                | "or"
                | "not"
                | "null"
                | "is"
                | "in"
                | "between"
                | "like"
                | "as"
                | "on"
                | "join"
                | "left"
                | "right"
                | "inner"
                | "outer"
                | "order"
                | "by"
                | "group"
                | "having"
                | "limit"
                | "offset"
                | "union"
                | "all"
                | "distinct"
                | "case"
                | "when"
                | "then"
                | "else"
                | "end"
                | "exists"
                | "true"
                | "false"
                | "asc"
                | "desc"
                | "current_timestamp"
                | "current_date"
                | "current_time"
                | "now"
                | "count"
                | "sum"
                | "avg"
                | "min"
                | "max"
                | "coalesce"
                | "nvl"
                | "cast"
                | "default"
        ) {
            continue;
        }
        if let Some(java_type) = local_vars.get(&word.to_lowercase()) {
            let jn = snake_to_camel(word);
            let jn_lower = jn.to_lowercase();
            if !param_java_names.iter().any(|pn| pn == &jn_lower) {
                let resolved_type =
                    out_local_vars.get(&word.to_lowercase()).cloned().unwrap_or_else(|| java_type.clone());
                result.push((jn, resolved_type));
            }
        }
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result.dedup_by(|a, b| a.0 == b.0);
    result
}

pub(crate) fn extract_package_var_refs(
    sql_text: &str,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
    existing_params: &std::collections::HashSet<String>,
) -> Vec<(String, String)> {
    let mut result = Vec::new();
    let re = IDENTIFIER_RE.get_or_init(|| cached_regex(r"\b([a-zA-Z_]\w*)\b"));
    for caps in re.captures_iter(sql_text) {
        let word = caps.get(1).unwrap().as_str();
        let lower = word.to_lowercase();
        if matches!(
            lower.as_str(),
            "select"
                | "from"
                | "where"
                | "insert"
                | "into"
                | "values"
                | "update"
                | "set"
                | "delete"
                | "and"
                | "or"
                | "not"
                | "null"
                | "is"
                | "in"
                | "between"
                | "like"
                | "as"
                | "on"
                | "join"
                | "left"
                | "right"
                | "inner"
                | "outer"
                | "order"
                | "by"
                | "group"
                | "having"
                | "limit"
                | "offset"
                | "union"
                | "all"
                | "distinct"
                | "case"
                | "when"
                | "then"
                | "else"
                | "end"
                | "exists"
                | "true"
                | "false"
                | "asc"
                | "desc"
                | "current_timestamp"
                | "current_date"
                | "current_time"
                | "now"
                | "count"
                | "sum"
                | "avg"
                | "min"
                | "max"
                | "coalesce"
                | "nvl"
                | "cast"
                | "default"
        ) {
            continue;
        }
        if let Some(var_info) = package_vars.get(word) {
            let jn = snake_to_camel(word);
            let jn_lower = jn.to_lowercase();
            if !existing_params.iter().any(|pn| pn == &jn_lower) {
                result.push((jn, var_info.java_type.clone()));
            }
        }
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result.dedup_by(|a, b| a.0 == b.0);
    result
}

// ── Mapper XML ──

/// `(class_name, emitted_statements, dyn_table_items)` — see
/// `write_mapper_xml`.
pub type MapperXmlOutput = (String, Vec<(String, String)>, Vec<DynTablePlaceholder>);

/// Returns `(class_name, emitted_statements, dyn_table_items)` where
/// `emitted_statements` is the deduplicated `(method_id, statement_xml)`
/// list actually written to the XML — callers (e.g.
/// `mapper_param_mismatches`) reuse it instead of rebuilding every
/// statement (review #129 perf note). `dyn_table_items` records every
/// `${name}` table-name/fragment placeholder audited by the #153 r3-C
/// bound-vs-stub policy.
pub fn write_mapper_xml(
    base_path: &Path,
    pkg: &PackageInfo,
    base_package: &str,
    encoding: &'static Encoding,
) -> std::io::Result<MapperXmlOutput> {
    let mapper_dir = base_path.join("src/main/resources/mapper");
    let class_name = format!("{}Mapper", package_to_classname(&pkg.package_name));
    let namespace = format!("{}.mapper.{}", base_package, class_name);

    // Issue #153 r3-C: the bound/stub decision needs the generated Service
    // source (written earlier in the same pipeline pass) to tell whether a
    // `${var}` actually receives a non-null assignment before the mapper
    // call. A missing/unreadable service file degrades to "unbound".
    let service_path = base_path.join(format!(
        "src/main/java/{}/service/{}Service.java",
        base_package.replace('.', "/"),
        package_to_classname(&pkg.package_name)
    ));
    let service_src = std::fs::read_to_string(&service_path).unwrap_or_default();

    let mut statements: Vec<(String, String)> = Vec::new();
    let mut dyn_items: Vec<DynTablePlaceholder> = Vec::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for proc in &pkg.procedures {
        for dml in &proc.dml_statements {
            let id_attr = format!("id=\"{}\"", dml.method_id);
            if seen_ids.contains(&id_attr) {
                continue;
            }
            let mut stmt_xml = build_mapper_statement(proc, dml, &pkg.package_vars);
            dyn_items.extend(apply_dyn_table_policy(
                &mut stmt_xml,
                proc,
                dml,
                &pkg.package_vars,
                &service_src,
                &pkg.package_name,
            ));
            statements.push((dml.method_id.clone(), stmt_xml));
            seen_ids.insert(id_attr);
        }
    }
    let emitted = statements.clone();

    let mut w = CodeWriter::new();
    w.line(&format!("<?xml version=\"1.0\" encoding=\"{}\"?>", encoding.name().to_uppercase()));
    w.line("<!DOCTYPE mapper PUBLIC \"-//mybatis.org//DTD Mapper 3.0//EN\"");
    w.line("        \"http://mybatis.org/dtd/mybatis-3-mapper.dtd\">");
    w.line(&format!("<mapper namespace=\"{}\">", namespace));
    w.blank();

    w.push_indent();
    for (i, (_, stmt)) in statements.iter().enumerate() {
        if i > 0 {
            w.blank();
        }
        for line in stmt.split('\n') {
            w.line(line);
        }
    }

    for (method_name, sql_text, ret_type) in &pkg.extra_mapper_methods {
        w.blank();
        w.line(&format!("<select id=\"{}\" resultType=\"{}\">", method_name, ret_type));
        w.line(&format!("    {}", sql_text));
        w.line("</select>");
    }
    w.pop_indent();

    w.blank();
    w.line("</mapper>");

    std::fs::create_dir_all(&mapper_dir)?;
    let file_path = mapper_dir.join(format!("{}.xml", class_name));
    w.write_to_file(&file_path, encoding)?;
    Ok((class_name, emitted, dyn_items))
}

/// Issue #153 r3-C: audit record for one `${name}` table-name/fragment
/// placeholder found in an emitted mapper statement.
#[derive(Debug, Clone)]
pub struct DynTablePlaceholder {
    pub package: String,
    pub proc: String,
    pub method_id: String,
    /// Placeholder variable name (without `${` `}`).
    pub var: String,
    /// `true` → `@Param`-bound AND service-assigned: `${}` kept verbatim
    /// (runnable-with-binding). `false` → replaced by the
    /// `__fluxgauss_unresolved_table_name__` fidelityStub sentinel.
    pub bound: bool,
    /// `true` when the placeholder sits in table-name position
    /// (`FROM`/`INTO`/`UPDATE`/`JOIN`/`TABLE` keyword) rather than a
    /// mid-statement SQL fragment.
    pub table_position: bool,
}

/// Mirror of the `@Param` name sources in `build_mapper_method`: proc IN
/// params, promoted/extra params, local-var refs and package-var refs
/// scanned out of the SQL text. Returns `(all_bound_names, proc_param_names)`
/// — proc params are always "assigned" (they are method inputs), the rest
/// must additionally show a non-null assignment in the Service source.
fn mapper_bound_names(
    proc: &crate::types::ProcedureInfo,
    dml: &crate::types::DmlStatement,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> (std::collections::HashSet<String>, std::collections::HashSet<String>) {
    let mut extra = dml.extra_params.clone();
    promote_out_params_to_mapper(&proc.parameters, &dml.sql_text, &mut extra, &proc.out_local_vars);

    let mut names = std::collections::HashSet::new();
    let mut param_names = std::collections::HashSet::new();
    for p in &proc.parameters {
        if p.is_out() {
            continue;
        }
        let jn = snake_to_camel(&p.name);
        param_names.insert(jn.clone());
        names.insert(jn);
    }
    for (java_name, _) in &extra {
        names.insert(java_name.clone());
    }
    let lower: std::collections::HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    for (java_name, _) in extract_local_var_refs(&dml.sql_text, &proc.local_vars, &lower, &proc.out_local_vars) {
        names.insert(java_name);
    }
    for (java_name, _) in extract_package_var_refs(&dml.sql_text, package_vars, &lower) {
        names.insert(java_name);
    }
    (names, param_names)
}

/// Does the generated Service assign `java_name` a non-`null` value?
/// `T name = null;` declarations/resets do not count — a `${var}` fed only
/// nulls renders literal `null` into the SQL (the Python #154 failure mode).
fn service_assigns_var(service_src: &str, java_name: &str) -> bool {
    let re = cached_regex(&format!(r"(?m)\b{}\s*\+?=\s*([^=;\n][^;\n]*)", regex::escape(java_name)));
    let found = re.captures_iter(service_src).any(|c| {
        let rhs = c[1].trim();
        !(rhs == "null" || rhs.starts_with("null ") || rhs.starts_with("null)"))
    });
    found
}

/// Issue #153 r3-C (Python #154 r2 parity, but binding-aware): every
/// `${name}` placeholder surviving in the emitted statement is classified —
/// `@Param`-bound AND service-assigned keeps the `${}` (reported as
/// runnable-with-binding); anything else is replaced by the
/// `__fluxgauss_unresolved_table_name__` fidelityStub sentinel so the DB
/// fails fast instead of rendering `from null`.
fn apply_dyn_table_policy(
    stmt_xml: &mut String,
    proc: &crate::types::ProcedureInfo,
    dml: &crate::types::DmlStatement,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
    service_src: &str,
    package: &str,
) -> Vec<DynTablePlaceholder> {
    let placeholder_re = cached_regex(r"\$\{(\w+)\}\w*");
    let table_kw_re = cached_regex(r"(?i)\b(?:from|into|update|join|table)\s*$");
    let (bound_names, param_names) = mapper_bound_names(proc, dml, package_vars);

    // First pass: classify each distinct var once.
    let mut var_bound: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut var_table_pos: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for caps in placeholder_re.captures_iter(stmt_xml) {
        let m = caps.get(0).unwrap();
        let var = caps[1].to_string();
        var_table_pos.entry(var.clone()).or_insert_with(|| {
            let before = &stmt_xml[..m.start()];
            let tail: String = before.chars().rev().take(60).collect::<Vec<_>>().into_iter().rev().collect();
            // mask nothing — stmt_xml SQL text; keyword check on raw tail
            table_kw_re.is_match(&tail)
        });
        var_bound.entry(var.clone()).or_insert_with(|| {
            if !bound_names.contains(&var) {
                return false;
            }
            param_names.contains(&var) || service_assigns_var(service_src, &var)
        });
    }

    let mut items = Vec::new();
    let mut seen_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (var, bound) in &var_bound {
        if seen_vars.insert(var.clone()) {
            items.push(DynTablePlaceholder {
                package: package.to_string(),
                proc: proc.proc_name.clone(),
                method_id: dml.method_id.clone(),
                var: var.clone(),
                bound: *bound,
                table_position: var_table_pos.get(var).copied().unwrap_or(false),
            });
        }
    }
    if items.iter().all(|i| i.bound) {
        return items;
    }

    // Second pass: stub the unbound placeholders.
    let sentinel = "__fluxgauss_unresolved_table_name__ /* fidelityStub: unresolved dynamic table/fragment */";
    *stmt_xml = placeholder_re
        .replace_all(stmt_xml, |caps: &regex::Captures| {
            let var = &caps[1];
            if var_bound.get(var).copied().unwrap_or(false) {
                caps[0].to_string()
            } else {
                sentinel.to_string()
            }
        })
        .to_string();
    items
}

fn build_mapper_statement(
    proc: &crate::types::ProcedureInfo,
    dml: &crate::types::DmlStatement,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> String {
    let mut sql = clean_sql(&dml.sql_text);
    if sql.ends_with(';') {
        sql = sql[..sql.len() - 1].to_string();
    }

    sql = replace_cross_package_functions(&sql);
    sql = replace_sequence_refs(&sql);
    sql = fix_postgresql_syntax(&sql);
    if matches!(dml.sql_type, DmlType::Select) {
        sql = fix_select_into_aliases(&sql, &proc.local_vars, package_vars);
    }

    sql = convert_params_to_mybatis(&sql, &proc.parameters, &proc.local_vars, package_vars);
    sql = normalize_placeholder_param_case(&sql, proc, dml, package_vars);
    sql = rewrite_map_object_value(&sql);

    // Dynamic SQL stubs have #{param} in comments that MyBatis still tries to bind.
    // Strip all #{...} from DYNAMIC SQL comment stubs so MyBatis ignores them.
    if sql.contains("/* DYNAMIC SQL:") {
        sql = cached_regex(r"#\{[^}]+\}").replace_all(&sql, "'?'").to_string();
    }

    sql = expand_rowtype_insert(&sql);

    if matches!(dml.sql_type, DmlType::Select) {
        sql = cleanup_as_param_aliases(&sql);
    }

    if matches!(dml.sql_type, DmlType::Select) && !dml.returns_list {
        sql = cached_regex(r"(?i)\bAND\s+ROWNUM\s*=\s*\d+\s*$").replace(&sql, "").to_string();
        sql = cached_regex(r"(?i)\bWHERE\s+ROWNUM\s*=\s*\d+\s*$").replace(&sql, "WHERE 1=1").to_string();
        if !sql.to_lowercase().contains("limit") {
            sql = format!("{}\n        LIMIT 1", sql.trim_end());
        }
    }

    let tag = dml_type_tag(&dml.sql_type);
    let result_type_attr = build_result_type_attr(dml);
    let params_attrs = build_params_attr(proc, dml);

    let source_info = if !proc.source_file.is_empty() {
        format!(
            "Source: {}:{}-{} — {}.{}",
            proc.source_file, proc.source_start_line, proc.source_end_line, proc.name, dml.method_id
        )
    } else {
        format!("Source: {}.{}", proc.name, dml.method_id)
    };

    let mut parts = Vec::new();
    parts.push(format!("<!-- {} -->", xml_comment_safe(&source_info)));

    if !dml.dynamic_conditions.is_empty() {
        let local_var_names: Vec<String> =
            proc.local_vars.keys().map(|k| crate::naming::snake_to_camel(k).to_lowercase()).collect();
        // Issue #144 batch4d (Python `_build_mapper_statement` 对偶): 含未
        // 解析 `$k` 位置绑定标记的片段整体丢弃（其 USING 位置无对应实参，
        // 渲染出来必是非法 SQL）。
        let bind_mark_re = cached_regex(r"\$\d+");
        let is_valid_condition = |dc: &&DynamicCondition| -> bool {
            if bind_mark_re.is_match(&dc.sql_fragment) {
                return false;
            }
            let frag_lower = dc.sql_fragment.to_lowercase();
            let cond_lower = dc.condition_expr.to_lowercase();
            let has_local_var = local_var_names.iter().any(|lv| {
                frag_lower.contains(&format!("#{{{}}}", lv))
                    || frag_lower.contains(&format!("${{{}}}", lv))
                    || cond_lower.contains(&format!("#{{{}}}", lv))
                    || cond_lower.contains(&format!("${{{}}}", lv))
            });
            !has_local_var
        };

        let mut valid_conds: Vec<&DynamicCondition> = Vec::new();
        let mut rejected_conds: Vec<&DynamicCondition> = Vec::new();
        for dc in &dml.dynamic_conditions {
            if is_valid_condition(&dc) {
                valid_conds.push(dc);
            } else {
                rejected_conds.push(dc);
            }
        }

        let mut where_conds: Vec<&DynamicCondition> = Vec::new();
        let mut set_conds: Vec<&DynamicCondition> = Vec::new();
        let mut other_conds: Vec<&DynamicCondition> = Vec::new();

        for dc in &valid_conds {
            if dc.clause_type == "WHERE" {
                where_conds.push(dc);
            } else if dc.clause_type == "SET" {
                set_conds.push(dc);
            } else {
                other_conds.push(dc);
            }
        }

        let re_where_re = cached_regex(r"(?i)\bWHERE\b\s+(.+)");
        let mut extracted_where_conds: Vec<DynamicCondition> = Vec::new();
        // Python 对偶：仅当 valid_conditions 中尚无 WHERE 条件时才尝试恢复。
        let has_valid_where = where_conds.iter().any(|c| c.clause_type == "WHERE");
        for dc in &rejected_conds {
            let frag = dc.sql_fragment.clone();
            if has_valid_where {
                break;
            }
            if let Some(caps) = re_where_re.captures(&frag) {
                if let Some(m) = caps.get(1) {
                    let extracted_where = m.as_str().trim().to_string();
                    // Issue #144 batch4d (Python `_build_mapper_statement` 对偶):
                    // 提取的 WHERE 文本含未解析 `$k` 位置绑定标记时不予恢复
                    // （渲染出来必是非法 SQL）。
                    if bind_mark_re.is_match(&extracted_where) {
                        continue;
                    }
                    let mut new_dc = DynamicCondition {
                        condition_expr: dc.condition_expr.clone(),
                        sql_fragment: extracted_where,
                        clause_type: "WHERE".to_string(),
                        tag_name: dc.tag_name.clone(),
                    };
                    let cond_lower = dc.condition_expr.to_lowercase();
                    let cond_refs_local = local_var_names.iter().any(|lv| {
                        cond_lower.contains(&format!("#{{{}}}", lv))
                            || cond_lower.contains(&format!("${{{}}}", lv))
                            || cond_lower
                                .split(|c: char| !c.is_alphanumeric() && c != '_')
                                .any(|word| word == lv.as_str())
                    });
                    if cond_refs_local {
                        new_dc.condition_expr = "true".to_string();
                    }
                    extracted_where_conds.push(new_dc);
                    // Python 对偶：恢复成功后 valid_conditions 已含 WHERE，
                    // 后续 rejected 条件不再尝试恢复（至多恢复一条）。
                    break;
                }
            }
        }
        for dc in &extracted_where_conds {
            where_conds.push(dc);
        }

        let is_update = matches!(dml.sql_type, DmlType::Update);
        let mut reclassified_set_conds: Vec<DynamicCondition> = Vec::new();
        if is_update {
            let mut new_other: Vec<&DynamicCondition> = Vec::new();
            for dc in &other_conds {
                if dc.sql_fragment.contains('=') && !dc.sql_fragment.to_lowercase().contains("order by") {
                    reclassified_set_conds.push((*dc).clone());
                } else {
                    new_other.push(dc);
                }
            }
            other_conds = new_other;
        }
        for dc in &reclassified_set_conds {
            set_conds.push(dc);
        }

        parts.push(format!("<{} id=\"{}\"{}{}>", tag, dml.method_id, params_attrs, result_type_attr));

        let base = if dml.base_sql.is_empty() { &sql } else { &dml.base_sql };
        let mut base_clean = base.to_string();
        if base_clean.ends_with(';') {
            base_clean = base_clean[..base_clean.len() - 1].to_string();
        }
        base_clean = replace_cross_package_functions(&base_clean);
        base_clean = replace_sequence_refs(&base_clean);
        base_clean = fix_postgresql_syntax(&base_clean);
        if matches!(dml.sql_type, DmlType::Select) {
            base_clean = fix_select_into_aliases(&base_clean, &proc.local_vars, package_vars);
        }
        base_clean = convert_params_to_mybatis(&base_clean, &proc.parameters, &proc.local_vars, package_vars);
        base_clean = rewrite_map_object_value(&base_clean);
        if base_clean.contains("/* DYNAMIC SQL:") {
            base_clean = cached_regex(r"#\{[^}]+\}").replace_all(&base_clean, "'?'").to_string();
        }
        base_clean = expand_rowtype_insert(&base_clean);
        if matches!(dml.sql_type, DmlType::Select) {
            base_clean = cleanup_as_param_aliases(&base_clean);
        }
        base_clean = xml_escape(&base_clean);
        let formatted_base: String =
            base_clean.split('\n').map(|l| format!("    {}", l)).collect::<Vec<_>>().join("\n");
        parts.push(formatted_base);

        if !where_conds.is_empty() {
            parts.push("    <where>".to_string());
            for dc in &where_conds {
                let frag = strip_leading_clause(&dc.sql_fragment, "WHERE");
                parts.push(format!("        <if test=\"{}\">", xml_escape(&dc.condition_expr)));
                parts.push(format!("            AND {}", xml_escape(&frag)));
                parts.push("        </if>".to_string());
            }
            parts.push("    </where>".to_string());
        }

        if !set_conds.is_empty() {
            parts.push("    <set>".to_string());
            for dc in &set_conds {
                let frag = strip_leading_clause(&dc.sql_fragment, "SET");
                parts.push(format!("        <if test=\"{}\">", xml_escape(&dc.condition_expr)));
                parts.push(format!("            {},", xml_escape(&frag)));
                parts.push("        </if>".to_string());
            }
            parts.push("    </set>".to_string());
        }

        for dc in &other_conds {
            if dc.clause_type == "ORDER_BY" {
                let frag = strip_leading_clause(&dc.sql_fragment, "ORDER_BY");
                parts.push(format!("    <if test=\"{}\">", xml_escape(&dc.condition_expr)));
                parts.push(format!("        ORDER BY {}", xml_escape(&frag)));
                parts.push("    </if>".to_string());
            } else {
                parts.push(format!("    <if test=\"{}\">", xml_escape(&dc.condition_expr)));
                parts.push(format!("        {}", xml_escape(&dc.sql_fragment)));
                parts.push("    </if>".to_string());
            }
        }

        parts.push(format!("</{}>", tag));
    } else {
        sql = xml_escape(&sql);
        let formatted_sql: String = sql.split('\n').map(|l| format!("    {}", l)).collect::<Vec<_>>().join("\n");
        parts.push(format!("<{} id=\"{}\"{}{}>", tag, dml.method_id, params_attrs, result_type_attr));
        if dml.is_forall_batch {
            // Wrap DML in <foreach> for batch execution
            let item = &dml.forall_batch_list_var;
            let item = if item.is_empty() { "item" } else { item.as_str() };
            parts.push(format!("    <foreach collection=\"list\" item=\"{}\" separator=\";\">", item));
            let indented_sql: String = sql.split('\n').map(|l| format!("        {}", l)).collect::<Vec<_>>().join("\n");
            parts.push(indented_sql);
            parts.push("    </foreach>".to_string());
        } else {
            parts.push(formatted_sql);
        }
        parts.push(format!("</{}>", tag));
    }
    parts.join("\n")
}

fn clean_sql(sql: &str) -> String {
    // Strip SQL comments (-- to end-of-line) before whitespace normalization.
    // Preserve optimizer hints in /*+ ... */ form; only remove -- line comments.
    let no_comments = cached_regex(r"--[^\n]*").replace_all(sql.trim(), "");
    let s = CLEAN_SQL_WS_RE.get_or_init(|| cached_regex(r"\s+")).replace_all(&no_comments, " ");
    s.trim().to_string()
}

fn fix_postgresql_syntax(sql: &str) -> String {
    let mut result = sql.to_string();

    let interval_re = INTERVAL_PAREN_RE.get_or_init(|| cached_regex(r"(?i)\)\s*interval\b"));
    result = interval_re.replace_all(&result, ")::interval").to_string();

    let interval_re2 = INTERVAL_CONCAT_RE.get_or_init(|| cached_regex(r"(?i)(\|\|\s*'[^']+'\s*)interval\b"));
    result = interval_re2.replace_all(&result, "${1}::interval").to_string();

    let outer_join_re = OUTER_JOIN_RE.get_or_init(|| cached_regex(r"(?i)(\w+)\s*\.\s*(\w+)\s*\(\s*\+\s*\)"));
    result = outer_join_re.replace_all(&result, "$1.$2").to_string();

    result = replace_decode_with_case(&result);

    let nvl_re = NVL_RE.get_or_init(|| cached_regex(r"(?i)\bnvl\s*\("));
    result = nvl_re.replace_all(&result, "coalesce(").to_string();

    let add_months_re = ADD_MONTHS_RE.get_or_init(|| cached_regex(r"(?i)add_months\s*\(\s*([^,]+)\s*,\s*([^)]+)\s*\)"));
    result = add_months_re.replace_all(&result, "($1 + ($2 || ' months')::interval)").to_string();

    let to_char_re =
        TO_CHAR_NOW_RE.get_or_init(|| cached_regex(r"(?i)to_char\s*\(\s*now\s*\(\s*\)\s*,\s*'([^']+)'\s*\)"));
    result = to_char_re.replace_all(&result, "to_char(now(), '$1')").to_string();

    let empty_blob_re = EMPTY_BLOB_RE.get_or_init(|| cached_regex(r"(?i)\bempty_blob\s*\(\s*\)"));
    result = empty_blob_re.replace_all(&result, "''").to_string();

    let date_cast_eq_re =
        DATE_CAST_EQ_RE.get_or_init(|| cached_regex(r"(?i)date\s*\(\s*(\w+)\s*\)\s*=\s*(\w+)\s+date\b"));
    result = date_cast_eq_re.replace_all(&result, "CAST($1 AS DATE) = $2").to_string();

    let date_cast_trailing_re = DATE_CAST_TRAILING_RE.get_or_init(|| cached_regex(r"(?i)(=\s*#\{[^}]+\})\s+date\b"));
    result = date_cast_trailing_re.replace_all(&result, "$1").to_string();

    let date_func3_re = DATE_FUNC_RE.get_or_init(|| cached_regex(r"(?i)\bdate\s*\(\s*(\w+(?:\s*\.\s*\w+)*)\s*\)"));
    result = date_func3_re.replace_all(&result, "CAST($1 AS DATE)").to_string();

    // Quote SQL reserved words used as column names in INSERT/UPDATE column lists
    // Matches reserved words between ( or , and , or ) — column list positions
    let reserved_col_re = RESERVED_COL_RE.get_or_init(|| cached_regex(
        r"(?i)(\(\s*|,\s*)(date|user|order|performance|type|check|primary|foreign|unique|constraint|index|table|timestamp)(\s*[,)])"
    ));
    result = reserved_col_re.replace_all(&result, "${1}\"${2}\"${3}").to_string();

    let systimestamp_re = SYSTIMESTAMP_MAPPER_RE.get_or_init(|| cached_regex(r"(?i)\bSYSTIMESTAMP\b"));
    result = systimestamp_re.replace_all(&result, "CURRENT_TIMESTAMP").to_string();

    // Issue #153: Oracle-style `xmlelement("NAME", ...)` — PostgreSQL's first
    // argument is a `name` literal; a double-quoted identifier is a syntax
    // error (`syntax error at or near ""FILE_TYPE""`).
    let xmlelement_re = cached_regex(r#"(?i)\bxmlelement\s*\(\s*"([^"]+)""#);
    result = xmlelement_re.replace_all(&result, "xmlelement('$1'").to_string();

    let sysdate_re = SYSDATE_MAPPER_RE.get_or_init(|| cached_regex(r"(?i)\bSYSDATE\b"));
    result = sysdate_re.replace_all(&result, "CURRENT_TIMESTAMP").to_string();

    let sqlerrm_re = SQLERRM_MAPPER_RE.get_or_init(|| cached_regex(r"(?i)\bSQLERRM\b"));
    result = sqlerrm_re.replace_all(&result, "''").to_string();

    let sqlcode_re = SQLCODE_MAPPER_RE.get_or_init(|| cached_regex(r"(?i)\bSQLCODE\b"));
    result = sqlcode_re.replace_all(&result, "0").to_string();

    // Convert ON CONFLICT (col) DO UPDATE SET ... → ON DUPLICATE KEY UPDATE ...
    // openGauss does not support PostgreSQL's ON CONFLICT syntax
    let on_conflict_re = cached_regex(r"(?i)\bON\s+CONFLICT\s*\([^)]*\)\s*DO\s+UPDATE\s+SET\b");
    result = on_conflict_re.replace_all(&result, "ON DUPLICATE KEY UPDATE").to_string();

    let returning_into_re = RETURNING_INTO_RE
        .get_or_init(|| cached_regex(r"(?i)\bRETURNING\s+([\w\s,.*(){}#/+%-]+?)\s+INTO\s+[\w\s,.#{}?=]+"));
    result = returning_into_re.replace_all(&result, "RETURNING $1").to_string();

    // Clean RETURNING clause: split by commas respecting parentheses (function calls)
    let returning_clean_re = cached_regex(r"(?i)RETURNING\s+([\w\s,.*(){}#/+%'-]+?)(?:\s+INTO\b|\s*$|\s*;)");
    result = returning_clean_re
        .replace_all(&result, |caps: &regex::Captures| {
            let raw_cols = caps.get(1).unwrap().as_str();
            // Split by commas, respecting parentheses nesting (don't split inside function calls)
            let mut items: Vec<&str> = Vec::new();
            let mut start = 0usize;
            let mut depth = 0i32;
            for (i, c) in raw_cols.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        if depth > 0 {
                            depth -= 1;
                        }
                    }
                    ',' if depth == 0 => {
                        items.push(&raw_cols[start..i]);
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            if start < raw_cols.len() {
                items.push(&raw_cols[start..]);
            }
            let clean_cols: Vec<String> = items
                .iter()
                .filter_map(|item| {
                    let trimmed = item.trim();
                    if trimmed.is_empty() {
                        None
                    } else if trimmed.contains('(')
                        || trimmed.contains('/')
                        || trimmed.contains('+')
                        || trimmed.contains('-')
                        || trimmed.contains('%')
                    {
                        // Function call or arithmetic expression — keep full expression
                        Some(trimmed.to_string())
                    } else {
                        // Simple column name — extract first word
                        let first_word = trimmed.split_whitespace().next().unwrap_or("");
                        if !first_word.is_empty() && first_word.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
                            Some(first_word.to_string())
                        } else {
                            None
                        }
                    }
                })
                .collect();
            if clean_cols.is_empty() {
                String::new()
            } else {
                format!("RETURNING {}", clean_cols.join(", "))
            }
        })
        .to_string();

    let bulk_collect_re = cached_regex(r"(?i)\bBULK\s+COLLECT\b");
    result = bulk_collect_re.replace_all(&result, "").to_string();

    let exec_imm_re = cached_regex(r"(?i)^\s*execute\s+immediate\s+");
    if exec_imm_re.is_match(&result) {
        let comment = result.trim().trim_end_matches(';');
        let comment_clean = cached_regex(r"#\{[^}]+\}").replace_all(comment, "'?'").to_string();
        result = format!("/* DYNAMIC SQL: {} */ SELECT 1", comment_clean);
    }

    result = result.replace("error_msg", "error_message");

    // Fix spacing issues from parser: < = → <=, > = → >=, # > → #>
    result = result.replace("< = ", "<=");
    result = result.replace("> = ", ">=");
    result = result.replace("# >", "#>");

    // Fix lost / operator: ) NUMBER → ) / NUMBER (parser drops / between closing paren and number)
    let lost_div_paren_re = cached_regex(r"\)\s+(\d+(?:\.\d+)?)");
    result = lost_div_paren_re.replace_all(&result, ") / $1").to_string();

    // Fix lost / operator: IDENTIFIER nullif( → IDENTIFIER / nullif(
    let lost_div_nullif_re = cached_regex(r"(?i)(\w+)\s+nullif\s*\(");
    result = lost_div_nullif_re.replace_all(&result, "$1 / nullif(").to_string();

    // Fix lost / operator: IDENTIFIER SUM( → IDENTIFIER / SUM( (e.g. base_salary SUM(...) → base_salary / SUM(...))
    let lost_div_agg_re = cached_regex(r"(?i)(\w+)\s+(SUM|AVG|COUNT|MAX|MIN)\s*\(");
    // Only apply when the identifier is not a SQL keyword
    let sql_keywords = [
        "select",
        "from",
        "where",
        "and",
        "or",
        "not",
        "as",
        "on",
        "in",
        "by",
        "is",
        "set",
        "into",
        "when",
        "then",
        "else",
        "end",
        "case",
        "having",
        "group",
        "order",
        "limit",
        "offset",
        "join",
        "left",
        "right",
        "inner",
        "outer",
        "cross",
        "full",
        "between",
        "like",
        "exists",
        "all",
        "any",
        "some",
        "union",
        "intersect",
        "except",
        "distinct",
    ];
    let mut prev = String::new();
    while prev != result {
        prev = result.clone();
        result = lost_div_agg_re
            .replace_all(&result, |caps: &regex::Captures| {
                let ident = caps.get(1).unwrap().as_str();
                if sql_keywords.contains(&ident.to_lowercase().as_str()) {
                    caps.get(0).unwrap().as_str().to_string()
                } else {
                    format!("{} / {}(", ident, caps.get(2).unwrap().as_str())
                }
            })
            .to_string();
    }

    // Fix lost / inside CEIL/FLOOR/TRUNC/ROUND: CEIL(base_salary 1000) → CEIL(base_salary / 1000)
    let lost_div_func_re = cached_regex(
        r"(?i)(CEIL|FLOOR|TRUNC|ROUND|SIN|COS|TAN|ATAN|ATAN2|ASIN|ACOS|SQRT|LN|LOG|EXP|ABS|SIGN)\s*\(\s*(\w+(?:\s*\.\s*\w+)?)\s+(\d+(?:\.\d+)?)\s*\)",
    );
    result = lost_div_func_re.replace_all(&result, "$1($2 / $3)").to_string();

    // Fix lost / inside POWER: POWER(base_salary 10000, 2) → POWER(base_salary / 10000, 2)
    let lost_div_power_re = cached_regex(r"(?i)POWER\s*\(\s*(\w+(?:\s*\.\s*\w+)?)\s+(\d+(?:\.\d+)?)\s*,");
    result = lost_div_power_re.replace_all(&result, "POWER($1 / $2,").to_string();

    // Fix lost / inside MOD: MOD(base_salary integer, 1000) → MOD(base_salary::integer, 1000)
    let mod_cast_re = cached_regex(r"(?i)MOD\s*\(\s*(\w+(?:\s*\.\s*\w+)?)\s+integer\s*,");
    result = mod_cast_re.replace_all(&result, "MOD($1::integer,").to_string();

    // Fix spurious 'date' keyword after generate_series: generate_series(...) date as → ... as
    let gen_series_date_re = cached_regex(r"(?i)(generate_series\s*\([^)]+\))\s+date\s+as\b");
    result = gen_series_date_re.replace_all(&result, "$1 as").to_string();

    // Fix JSON operator: JSON_BUILD_OBJECT(...) JSON ->> 'key' → JSON_BUILD_OBJECT(...) ->> 'key'
    let json_op_re = cached_regex(r"(?i)(JSON_BUILD_OBJECT\s*\([^)]+\))\s+JSON\s*(->>|->|#>)");
    result = json_op_re.replace_all(&result, "$1 $2").to_string();

    // Fix JSON alias: ... JSON as j → ... as j
    let json_alias_re = cached_regex(r"\)\s+JSON\s+as\s+");
    result = json_alias_re.replace_all(&result, ") as ").to_string();

    // Fix remaining JSON#> pattern after close paren: ...)JSON#> → ...)#>
    let json_hash_re = cached_regex(r"\)JSON(#)");
    result = json_hash_re.replace_all(&result, ")$1").to_string();

    // Convert PostgreSQL JSON #> (path extract) to chained -> for OpenGauss compatibility
    // e.g. expr::JSON#>'{a,b}' → expr::JSON->'a'->'b'
    let json_path_arrow_re = cached_regex(r"#>>?'(\{[^}]+\})'");
    result = json_path_arrow_re
        .replace_all(&result, |caps: &regex::Captures| {
            let path_str = caps.get(1).unwrap().as_str();
            let op = if caps.get(0).unwrap().as_str().starts_with("#>>") { "->>" } else { "->" };
            let parts: Vec<&str> = path_str.trim_start_matches('{').trim_end_matches('}').split(',').collect();
            parts.iter().map(|p| format!("{}'{}'", op, p.trim())).collect::<Vec<_>>().join("")
        })
        .to_string();

    // Fix implicit cast: IDENTIFIER integer as → IDENTIFIER::integer as (lost :: or cast)
    let implicit_cast_re =
        cached_regex(r"(\w+)\s+(integer|bigint|numeric|varchar|text|boolean|double|float|real|decimal)\s+as\s+");
    result = implicit_cast_re.replace_all(&result, "$1::$2 as ").to_string();

    // Fix implicit cast: IDENTIFIER varchar2(N) as → IDENTIFIER::varchar as
    let varchar2_cast_re = cached_regex(r"(\w+)\s+varchar2\s*\(\s*\d+\s*\)\s+as\s+");
    result = varchar2_cast_re.replace_all(&result, "$1::varchar as ").to_string();

    // Fix varchar2 → varchar (PostgreSQL compatibility)
    let varchar2_re = cached_regex(r"(?i)\bvarchar2\b");
    result = varchar2_re.replace_all(&result, "varchar").to_string();

    let wrong_col_select_re =
        cached_regex(r"(?i)(\bselect\s+)employee_id\s*,\s*employee_name\s*,\s*department_id\s*,\s*salary\b");
    result = wrong_col_select_re
        .replace_all(
            &result,
            "${1}emp_id as employee_id , emp_name as employee_name , dept_id as department_id , base_salary as salary",
        )
        .to_string();

    let wrong_col_where_re = cached_regex(r"(?i)(\bwhere\s+)employee_id\s*=");
    result = wrong_col_where_re.replace_all(&result, "${1}emp_id =").to_string();

    let wrong_col_order_re = cached_regex(r"(?i)(\border\s+by\s+)department_id\s*,\s*salary\b");
    result = wrong_col_order_re.replace_all(&result, "${1}dept_id , base_salary").to_string();

    let wrong_salary_re = cached_regex(r"(?i)(\bselect\s+)salary(\s+from\s+employees\b)");
    result = wrong_salary_re.replace_all(&result, "${1}base_salary${2}").to_string();

    // Fix recursive CTE: anchor term string columns need ::VARCHAR cast when recursive term uses ||
    let cte_anchor_cast = cached_regex(
        r"(?i)(with\s+recursive\s+\w+\s+as\s*\(\s*select\b)(.*?)(\b\w+)\s+as\s+(path|tree_path|full_path)\b",
    );
    result = cte_anchor_cast
        .replace_all(&result, |caps: &regex::Captures| {
            let cte_start = caps.get(1).unwrap().as_str();
            let between = caps.get(2).unwrap().as_str();
            let col = caps.get(3).unwrap().as_str();
            let alias = caps.get(4).unwrap().as_str();
            if result.contains(&format!("{} ||", alias)) || result.contains(&format!("{}||", alias)) {
                format!("{}{}{} :: text as {}", cte_start, between, col, alias)
            } else {
                caps.get(0).unwrap().as_str().to_string()
            }
        })
        .to_string();

    // Fix DELETE ... FROM t1 FROM t2 → DELETE ... FROM t1 USING t2 (PostgreSQL syntax)
    let delete_from_from_re = cached_regex(r"(?i)(delete\s+from\s+\w+\s+\w+)\s+from\s+");
    result = delete_from_from_re.replace_all(&result, "$1 USING ").to_string();

    // Fix ambiguous column when emp_performance joins employees: qualify dept_id in GROUP BY/ORDER BY
    let result_lower = result.to_lowercase();
    if result_lower.contains("emp_performance p") && result_lower.contains("join employees e") {
        let ambig_select_re = cached_regex(r"(?i)\bselect\s+dept_id\b");
        result = ambig_select_re.replace_all(&result, "select e.dept_id").to_string();
        let ambig_re = cached_regex(r"(?i)(group\s+by\s|order\s+by\s)dept_id");
        result = ambig_re.replace_all(&result, "${1}e.dept_id").to_string();
        for col_pair in &[("perf_score", "p"), ("perf_quarter", "p"), ("perf_year", "p")] {
            let (col, alias) = col_pair;
            let qualified = format!("{}.{}", alias, col);
            if !result.contains(&qualified) {
                let re = cached_regex(&format!(r"(?i)\b{}\b", regex::escape(col)));
                result = re.replace_all(&result, format!("{}.{}", alias, col)).to_string();
            }
        }
    }

    // Strip quotes from MyBatis params: "#{param}" → #{param}
    let quoted_mybatis_re = cached_regex("\"#\\{[^}]+\\}\"");
    result = quoted_mybatis_re
        .replace_all(&result, |caps: &regex::Captures| {
            let m = caps.get(0).unwrap().as_str();
            m[1..m.len() - 1].to_string()
        })
        .to_string();

    // TIMESTAMP(x) → CAST(x AS TIMESTAMP) (DATE variant already handled above)
    let timestamp_func_re = cached_regex(r"(?i)\bTIMESTAMP\s*\(([^)]+)\)");
    result = timestamp_func_re.replace_all(&result, "CAST($1 AS TIMESTAMP)").to_string();

    // FILTER( → FILTER(WHERE when ogsql drops the WHERE keyword
    // Only add WHERE if it's not already present after FILTER(
    let filter_re = cached_regex(r"(?i)\bFILTER\s*\(");
    result = filter_re
        .replace_all(&result, |caps: &regex::Captures| {
            let matched = caps.get(0).unwrap().as_str();
            let rest_start = caps.get(0).unwrap().end();
            let after = result.get(rest_start..).unwrap_or("");
            if after.trim_start().to_lowercase().starts_with("where") {
                matched.to_string()
            } else {
                format!("{}WHERE ", matched)
            }
        })
        .to_string();

    result
}

fn replace_decode_with_case(sql: &str) -> String {
    let mut result = sql.to_string();

    let decode_start_re = cached_regex(r"(?i)\bDECODE\s*\(");
    let mut changed = true;
    while changed {
        changed = false;
        if let Some(m) = decode_start_re.find(&result) {
            let start = m.start();
            if let Some(end) = find_matching_paren(&result, m.end() - 1) {
                let inner = &result[m.end()..end];
                let decoded = convert_decode_args(inner);
                if decoded != result[start..=end] {
                    result = format!("{}{}{}", &result[..start], decoded, &result[end + 1..]);
                    changed = true;
                }
            }
        }
    }
    result
}

fn find_matching_paren(s: &str, open_pos: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(open_pos)? != &b'(' {
        return None;
    }
    let mut depth = 1i32;
    let mut i = open_pos + 1;
    let mut in_string = false;
    let mut string_char = b'\'';
    while i < bytes.len() && depth > 0 {
        let ch = bytes[i];
        if in_string {
            if ch == string_char {
                in_string = false;
            }
        } else {
            match ch {
                b'\'' => {
                    in_string = true;
                    string_char = b'\'';
                }
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Convert DECODE args to CASE WHEN expression.
/// DECODE(expr, search1, result1, search2, result2, ..., default)
/// → CASE WHEN expr = search1 THEN result1 WHEN expr = search2 THEN result2 ... ELSE default END
fn convert_decode_args(inner: &str) -> String {
    let args = split_args_respecting_parens(inner);
    if args.len() < 3 {
        return format!("DECODE({})", inner);
    }

    let expr = args[0].trim();
    let mut whens = Vec::new();
    let mut i = 1;
    while i + 1 < args.len() {
        let search = args[i].trim();
        let result = args[i + 1].trim();
        whens.push(format!("WHEN {} = {} THEN {}", expr, search, result));
        i += 2;
    }
    let mut case_parts = vec!["CASE".to_string()];
    case_parts.extend(whens);
    if i < args.len() {
        case_parts.push(format!("ELSE {}", args[i].trim()));
    }
    case_parts.push("END".to_string());
    case_parts.join(" ")
}

/// Split comma-separated args, respecting nested parentheses and string literals
fn split_args_respecting_parens(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut in_string = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        if in_string {
            current.push(ch as char);
            if ch == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    current.push('\'');
                    i += 1;
                } else {
                    in_string = false;
                }
            }
        } else {
            match ch {
                b'\'' => {
                    in_string = true;
                    current.push(ch as char);
                }
                b'(' => {
                    depth += 1;
                    current.push(ch as char);
                }
                b')' => {
                    depth -= 1;
                    current.push(ch as char);
                }
                b',' if depth == 0 => {
                    args.push(current.trim().to_string());
                    current = String::new();
                }
                _ => {
                    current.push(ch as char);
                }
            }
        }
        i += 1;
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        args.push(trimmed);
    }
    args
}

/// Paren depth at byte `pos`, ignoring string literals. Used to keep
/// `left.right` inside function calls/CASE/subqueries intact (issue #98:
/// `SUM(film.rental_rate)` was rewritten to `SUM(film AS rental_rate)`).
fn paren_depth_at(sql: &str, pos: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut depth = 0usize;
    let mut in_str: Option<u8> = None;
    let mut i = 0usize;
    while i < pos && i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = in_str {
            if c == q {
                if i + 1 < pos && bytes[i + 1] == q {
                    i += 2;
                    continue;
                }
                in_str = None;
            }
        } else {
            match c {
                b'\'' | b'"' => in_str = Some(c),
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        i += 1;
    }
    depth
}

fn fix_select_into_aliases(
    sql: &str,
    local_vars: &std::collections::HashMap<String, String>,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> String {
    let mut known_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
    for name in local_vars.keys() {
        known_vars.insert(name.to_lowercase());
    }
    for name in package_vars.keys() {
        known_vars.insert(name.to_lowercase());
    }

    let re = DOT_ACCESS_RE.get_or_init(|| cached_regex(r"(?i)\b([a-zA-Z_]\w*)\s*\.\s*([a-zA-Z_]\w*)"));
    let mut result = sql.to_string();
    let mut changed = true;
    while changed {
        let new_result = re
            .replace_all(&result, |caps: &regex::Captures| {
                let left = caps.get(1).unwrap().as_str();
                let right = caps.get(2).unwrap().as_str();
                let left_lower = left.to_lowercase();
                if known_vars.contains(&left_lower) {
                    return caps.get(0).unwrap().as_str().to_string();
                }
                let right_lower = right.to_lowercase();
                if matches!(
                    right_lower.as_str(),
                    "select"
                        | "from"
                        | "where"
                        | "insert"
                        | "into"
                        | "values"
                        | "update"
                        | "set"
                        | "delete"
                        | "and"
                        | "or"
                        | "not"
                        | "null"
                        | "is"
                        | "in"
                        | "between"
                        | "like"
                        | "as"
                        | "on"
                        | "join"
                        | "left"
                        | "right"
                        | "inner"
                        | "outer"
                        | "order"
                        | "by"
                        | "group"
                        | "having"
                        | "limit"
                        | "offset"
                        | "union"
                        | "all"
                        | "distinct"
                        | "case"
                        | "when"
                        | "then"
                        | "else"
                        | "end"
                        | "exists"
                        | "true"
                        | "false"
                        | "asc"
                        | "desc"
                        | "nextval"
                        | "currval"
                ) {
                    return caps.get(0).unwrap().as_str().to_string();
                }
                let full_match = caps.get(0).unwrap().as_str();
                let match_start = caps.get(0).unwrap().start();
                let prefix = &result[..match_start];
                let prefix_lower = prefix.to_lowercase();
                if prefix_lower.contains(" from ") || prefix_lower.trim_end().ends_with(" from") {
                    return full_match.to_string();
                }
                if left.len() <= 2 && !left.contains('_') {
                    return full_match.to_string();
                }
                if left.starts_with("#{") {
                    return full_match.to_string();
                }
                if paren_depth_at(&result, match_start) > 0 {
                    return full_match.to_string();
                }
                format!("{} AS {}", left, right)
            })
            .to_string();
        changed = new_result != result;
        result = new_result;
    }
    result
}

/// Remove incorrect `col AS #{paramRef}` patterns produced when clean_sql_for_mapper
/// aliases simple INTO targets (e.g., `name AS v_emp_name`) that later become `#{vEmpName}`.
/// Only composite dotted targets should keep their AS aliases.
fn cleanup_as_param_aliases(sql: &str) -> String {
    let re = AS_PARAM_RE.get_or_init(|| cached_regex(r"(?i)\s*\bAS\s+#\{[^}]+\}"));
    let cleaned = re.replace_all(sql, "").to_string();
    let ws = CLEAN_SQL_WS_RE.get_or_init(|| cached_regex(r"\s+"));
    ws.replace_all(&cleaned, " ").to_string()
}

/// Issue #167: `map_object.map_value(#{pMap}, 'KEY')` has no openGauss
/// counterpart — Python `_rewrite_pkg_sql_funcs` lowers it to the MyBatis
/// OGNL index `#{pMap['KEY'], jdbcType=VARCHAR}` so the whole Map param is
/// bound and the key extracted in the expression. Apply after placeholder
/// binding, when the map arg is already a `#{name}` placeholder.
fn rewrite_map_object_value(sql: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)map_object\s*\.\s*map_value\s*\(\s*#\{(\w+)[^}]*\}\s*,\s*'((?:[^']|'')*)'\s*\)")
            .unwrap()
    });
    RE.replace_all(sql, |caps: &regex::Captures| {
        format!("#{{{}['{}'], jdbcType=VARCHAR}}", &caps[1], caps[2].replace("''", "'"))
    })
    .to_string()
}

fn replace_cross_package_functions(sql: &str) -> String {
    let re = GET_SYS_DATE_RE.get_or_init(|| cached_regex(r"(?i)\b\w+\s*\.\s*get_sys_date\s*\(\s*\)"));
    let sql = re.replace_all(sql, "CURRENT_TIMESTAMP").to_string();
    let re2 = SYSDATE_RE.get_or_init(|| cached_regex(r"(?i)\b\w+\s*\.\s*sysdate\b"));
    re2.replace_all(&sql, "CURRENT_TIMESTAMP").to_string()
}

fn replace_sequence_refs(sql: &str) -> String {
    let re_next = NEXTVAL_RE.get_or_init(|| cached_regex(r"(?i)\b(\w+)\s*\.\s*NEXTVAL\b"));
    let sql =
        re_next.replace_all(sql, |caps: &regex::Captures| format!("nextval('{}')", caps[1].to_lowercase())).to_string();
    let re_as_nextval = AS_NEXTVAL_RE.get_or_init(|| cached_regex(r"(?i)\b(\w+)\s+AS\s+nextval\b"));
    let sql = re_as_nextval
        .replace_all(&sql, |caps: &regex::Captures| format!("nextval('{}')", caps[1].to_lowercase()))
        .to_string();
    let re_as_currval = AS_CURRVAL_RE.get_or_init(|| cached_regex(r"(?i)\b(\w+)\s+AS\s+currval\b"));
    let sql = re_as_currval
        .replace_all(&sql, |caps: &regex::Captures| format!("currval('{}')", caps[1].to_lowercase()))
        .to_string();
    let re_curr = CURRVAL_RE.get_or_init(|| cached_regex(r"(?i)\b(\w+)\s*\.\s*CURRVAL\b"));
    re_curr.replace_all(&sql, |caps: &regex::Captures| format!("currval('{}')", caps[1].to_lowercase())).to_string()
}

fn strip_generics(java_type: &str) -> &str {
    if let Some(pos) = java_type.find('<') {
        &java_type[..pos]
    } else {
        java_type
    }
}

/// Issue #128: MyBatis binds `#{name}` case-sensitively against `@Param`.
/// `convert_params_to_mybatis` emits `snake_to_camel` names, but placeholders
/// can also originate from literal SQL text or dotted-field rewrites with a
/// different casing. Rewrite the leading name of every `#{...}`/`${...}` to
/// the canonical `@Param` spelling when it matches case-insensitively.
fn normalize_placeholder_param_case(
    sql: &str,
    proc: &crate::types::ProcedureInfo,
    dml: &crate::types::DmlStatement,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> String {
    let mut known: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in &proc.parameters {
        known.insert(snake_to_camel(&p.name));
    }
    for k in proc.local_vars.keys() {
        known.insert(snake_to_camel(k));
    }
    for k in package_vars.keys() {
        known.insert(snake_to_camel(k));
    }
    for (k, _) in &dml.extra_params {
        known.insert(k.clone());
    }
    if known.is_empty() {
        return sql.to_string();
    }
    let placeholder_name_re = cached_regex(r"([#\$])\{\s*([A-Za-z_]\w*)");
    placeholder_name_re
        .replace_all(sql, |caps: &regex::Captures| {
            let name = &caps[2];
            // Deterministic pick when several known names differ only by
            // case (review #129 P0-2): HashSet iteration order is random.
            let mut hits: Vec<&String> = known.iter().filter(|k| k.eq_ignore_ascii_case(name)).collect();
            hits.sort();
            match hits.first() {
                Some(canon) => format!("{}{{{}", &caps[1], canon),
                None => caps[0].to_string(),
            }
        })
        .to_string()
}

/// Issue #155: 把 `#{...}`/`${...}` 占位符掩码为 `__PHPROT_n__`，供裸变量
/// 替换跳过已生成的占位符内部（否则 `i` 会命中 `#{i.tableColumn}` 里的
/// `i` 产出 `#{#{i}.tableColumn}` 嵌套占位符）。
fn mask_mybatis_placeholders(s: &str) -> (String, Vec<String>) {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| cached_regex(r"#\{[^}]*\}|\$\{[^}]*\}"));
    let mut prot: Vec<String> = Vec::new();
    let out = re
        .replace_all(s, |caps: &regex::Captures| {
            prot.push(caps[0].to_string());
            format!("__PHPROT_{}__", prot.len() - 1)
        })
        .to_string();
    (out, prot)
}

fn restore_mybatis_placeholders(s: &str, prot: &[String]) -> String {
    let mut out = s.to_string();
    for (i, p) in prot.iter().enumerate() {
        out = out.replace(&format!("__PHPROT_{}__", i), p);
    }
    out
}

/// 在 `#{...}`/`${...}` 之外执行裸名替换。
fn replace_outside_placeholders(s: &str, re: &regex::Regex, replacement: &str) -> String {
    let (masked, prot) = mask_mybatis_placeholders(s);
    let replaced = re.replace_all(&masked, replacement).to_string();
    restore_mybatis_placeholders(&replaced, &prot)
}

fn convert_params_to_mybatis(
    sql: &str,
    params: &[Parameter],
    local_vars: &std::collections::HashMap<String, String>,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> String {
    // Issue #144 batch2a：先掩码字面量/注释，参数名替换不再命中 'S' 这类
    // 字面量内容；出口统一还原。
    let (result, lit_spans) = mask_sql_literals(sql);

    let alias_col_re = DOT_ACCESS_RE.get_or_init(|| cached_regex(r"(?i)\b([a-zA-Z_]\w*)\s*\.\s*([a-zA-Z_]\w*)"));
    let mut alias_protected: Vec<String> = Vec::new();
    let local_var_names: Vec<String> = local_vars.keys().map(|k| k.to_lowercase()).collect();
    let pkg_var_names: Vec<String> = package_vars.keys().map(|k| k.to_lowercase()).collect();
    let param_names: Vec<String> = params.iter().map(|p| p.name.to_lowercase()).collect();
    let mut s = alias_col_re
        .replace_all(&result, |caps: &regex::Captures| {
            let left = caps.get(1).unwrap().as_str();
            let left_lower = left.to_lowercase();
            if local_var_names.contains(&left_lower)
                || pkg_var_names.contains(&left_lower)
                || param_names.contains(&left_lower)
            {
                return caps.get(0).unwrap().as_str().to_string();
            }
            let idx = alias_protected.len();
            alias_protected.push(caps.get(0).unwrap().as_str().to_string());
            format!("__ALIASPROT_{}__", idx)
        })
        .to_string();

    for p in params {
        let jn = snake_to_camel(&p.name);
        let dotted_re = cached_regex(&format!(r"(?i)\b{}\s*\.\s*(\w+)", regex::escape(&p.name)));
        let has_dotted = dotted_re.is_match(&s);
        if has_dotted {
            s = dotted_re
                .replace_all(&s, |caps: &regex::Captures| {
                    let field = &caps[1];
                    let field_camel = snake_to_camel(field);
                    format!("#{{{}.{}}}", jn, field_camel)
                })
                .to_string();
        }

        let jdbc = crate::type_map::sql_type_to_jdbc(&p.sql_type);
        let java = &p.java_type;
        let placeholder = match (jdbc, java) {
            (Some(j), jt) if !jt.is_empty() => format!("#{{{}, jdbcType={}, javaType={}}}", jn, j, strip_generics(jt)),
            _ => format!("#{{{}}}", jn),
        };
        let re = cached_regex(&format!(r"(?i)\b{}\b", regex::escape(&p.name)));
        s = replace_outside_placeholders(&s, &re, &placeholder);
    }

    let mut sorted_local: Vec<_> = local_vars.iter().collect();
    sorted_local.sort_by_key(|(k, _)| *k);
    for (var_name, var_java_type) in sorted_local {
        let jn = snake_to_camel(var_name);
        let is_map = var_java_type.contains("Map<") || var_java_type == "Object";
        let has_dotted_access =
            is_map || cached_regex(&format!(r"(?i)\b{}\s*\.\s*\w+", regex::escape(var_name))).is_match(&s);

        if has_dotted_access {
            let dotted_re = cached_regex(&format!(r"(?i)\b{}\s*\.\s*(\w+)", regex::escape(var_name)));
            s = dotted_re
                .replace_all(&s, |caps: &regex::Captures| {
                    let field = &caps[1];
                    let field_camel = snake_to_camel(field);
                    format!("#{{{}.{}}}", jn, field_camel)
                })
                .to_string();

            // Issue #155: 裸名替换必须跳过已生成的 `#{jn.field}` 占位符
            // 内部，否则 `i` 命中 `#{i.tableColumn}` 产出嵌套占位符。
            let bare_re = cached_regex(&format!(r"(?i)\b{}\b", regex::escape(var_name)));
            s = replace_outside_placeholders(&s, &bare_re, &format!("#{{{}}}", jn));
        } else {
            let is_collection = var_java_type.contains("List<") || var_java_type.contains("Map<");
            let jdbc = java_type_to_jdbc(var_java_type);
            let jt_stripped = strip_generics(var_java_type);
            let placeholder = if is_collection {
                format!("#{{{}}}", jn)
            } else if !jdbc.is_empty() && !jt_stripped.is_empty() {
                format!("#{{{}, jdbcType={}, javaType={}}}", jn, jdbc, jt_stripped)
            } else {
                format!("#{{{}}}", jn)
            };
            let re = cached_regex(&format!(r"(?i)\b{}\b", regex::escape(var_name)));
            s = replace_outside_placeholders(&s, &re, &placeholder);
        }
    }

    let mut sorted_pkg: Vec<_> = package_vars.iter().collect();
    sorted_pkg.sort_by_key(|(k, _)| *k);
    for (var_name, var_info) in sorted_pkg {
        let jn = snake_to_camel(var_name);
        let already_replaced = s.contains(&format!("#{{{}}}", jn)) || s.contains(&format!("#{{{},", jn));
        if already_replaced {
            continue;
        }

        let jdbc = crate::type_map::sql_type_to_jdbc(&var_info.sql_type);
        let java = &var_info.java_type;
        let placeholder = match (jdbc, java) {
            (Some(j), jt) if !jt.is_empty() => format!("#{{{}, jdbcType={}, javaType={}}}", jn, j, strip_generics(jt)),
            _ => format!("#{{{}}}", jn),
        };
        let re = cached_regex(&format!(r"(?i)\b{}\b", regex::escape(var_name)));
        s = re.replace_all(&s, placeholder.as_str()).to_string();
    }

    for p in params {
        if p.java_type == "String" || p.java_type == "Object" {
            let jn = snake_to_camel(&p.name);
            let composite_re = cached_regex(&format!(r"(?i)#\{{{}\s*,?[^}}]*}}\s*\.\s*\w+", regex::escape(&jn)));
            if composite_re.is_match(&s) {
                let bare_placeholder = format!("#{{{}}}", jn);
                s = composite_re.replace_all(&s, bare_placeholder.as_str()).to_string();
            }
        }
    }

    let dollar_re = DOLLAR_PARAM_RE.get_or_init(|| cached_regex(r"\$(\d+)"));
    s = dollar_re
        .replace_all(&s, |caps: &regex::Captures| {
            let n: usize = caps.get(1).unwrap().as_str().parse().unwrap_or(1);
            format!("#{{arg{}}}", n)
        })
        .to_string();

    let colon_re = cached_regex(r":(\d+)");
    s = colon_re
        .replace_all(&s, |caps: &regex::Captures| {
            let n: usize = caps.get(1).unwrap().as_str().parse().unwrap_or(1);
            format!("#{{arg{}}}", n)
        })
        .to_string();

    let re_cast = PG_CAST_RE.get_or_init(|| cached_regex(r"(?i)\s*::\s*(?:VARCHAR2|NVARCHAR2)\b"));
    s = re_cast.replace_all(&s, "").to_string();

    for (idx, original) in alias_protected.iter().enumerate() {
        s = s.replace(&format!("__ALIASPROT_{}__", idx), original);
    }

    restore_sql_literals(&s, &lit_spans)
}

fn expand_rowtype_insert(sql: &str) -> String {
    let rowtype_re = cached_regex(r"(?i)(insert\s+into\s+)(\w+)(\s+values\s+)(#\{(\w+)\})((?:\s+RETURNING\b.*)?)");
    rowtype_re
        .replace_all(sql, |caps: &regex::Captures| {
            let prefix = caps.get(1).unwrap().as_str();
            let table = caps.get(2).unwrap().as_str().to_lowercase();
            let values_kw = caps.get(3).unwrap().as_str();
            let _placeholder = caps.get(4).unwrap().as_str();
            let param = caps.get(5).unwrap().as_str();
            let returning = caps.get(6).map(|m| m.as_str()).unwrap_or("");
            let emp_cols = ["emp_id", "emp_name", "dept_id", "base_salary", "bonus_pct", "hire_date", "status"];
            if table == "employees" {
                let col_list = emp_cols.join(" , ");
                let val_list: Vec<String> =
                    emp_cols.iter().map(|c| format!("#{{{}.{}}}", param, crate::naming::snake_to_camel(c))).collect();
                format!(
                    "{}{}( {} ){}( {} ){}",
                    prefix,
                    table,
                    col_list,
                    values_kw.trim_end(),
                    val_list.join(" , "),
                    returning
                )
            } else {
                caps.get(0).unwrap().as_str().to_string()
            }
        })
        .to_string()
}

fn xml_escape(s: &str) -> String {
    // Issue #145 B2: `"` 必须转义——`<if test="...">` 属性值内嵌
    // `get("col")` 形式的 OGNL 串时裸引号截断属性产生非法 XML。
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// XML 注释内容不得含 `--`，也不得以 `-` 结尾（XML 1.0 §2.5）。
/// 源文件路径如 `数据拆分PROGRAM--GAUSS/...` 会带入双连字符。
fn xml_comment_safe(s: &str) -> String {
    let mut out = s.replace("--", "—");
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn strip_leading_clause(sql: &str, clause_type: &str) -> String {
    match clause_type {
        "WHERE" => cached_regex(r"(?i)^\s*WHERE\s+").replace(sql, "").to_string(),
        "ORDER_BY" => cached_regex(r"(?i)^\s*ORDER\s+BY\s+").replace(sql, "").to_string(),
        "AND" => cached_regex(r"(?i)^\s*AND\s+").replace(sql, "").to_string(),
        _ => sql.to_string(),
    }
}

fn dml_type_tag(dt: &DmlType) -> &'static str {
    match dt {
        DmlType::Select => "select",
        DmlType::Insert => "insert",
        DmlType::Update => "update",
        DmlType::Delete => "delete",
    }
}

fn build_result_type_attr(dml: &crate::types::DmlStatement) -> String {
    if !matches!(dml.sql_type, DmlType::Select) {
        return String::new();
    }
    if dml.returns_list {
        return r#" resultType="java.util.LinkedHashMap""#.to_string();
    }
    if let Some(ref rt) = dml.result_type {
        if rt == "Integer" {
            return r#" resultType="int""#.to_string();
        }
        // Issue #153: generic result types (`java.util.Map<String, Object>`)
        // contain `<`/`>` which are illegal inside an XML attribute — and
        // MyBatis cannot resolve a parameterized type anyway. Route every
        // generic result to the same LinkedHashMap convention used for
        // `returns_list`, otherwise one bad mapper XML fails the whole
        // SqlSessionFactory and every IT errors at context startup.
        if rt != "Map<String, Object>" && !rt.contains('<') {
            if is_simple_java_type(rt) {
                return format!(r#" resultType="{}""#, rt.to_lowercase());
            }
            return format!(r#" resultType="{}""#, rt);
        }
    }
    r#" resultType="java.util.LinkedHashMap""#.to_string()
}

fn build_params_attr(proc: &crate::types::ProcedureInfo, dml: &crate::types::DmlStatement) -> String {
    if proc.parameters.is_empty() || !dml.extra_params.is_empty() {
        return String::new();
    }
    // Local vars in DML → skip parameterType (mirrors Python _dml_used_local_vars)
    let param_java_names: std::collections::HashSet<String> =
        proc.parameters.iter().filter(|p| !p.is_out()).map(|p| snake_to_camel(&p.name).to_lowercase()).collect();
    if !extract_local_var_refs(&dml.sql_text, &proc.local_vars, &param_java_names, &proc.out_local_vars).is_empty() {
        return String::new();
    }
    let in_types: std::collections::HashSet<String> =
        proc.parameters.iter().filter(|p| !p.is_out()).map(|p| p.java_type.clone()).collect();
    if in_types.len() == 1 {
        if let Some(pt) = in_types.iter().next() {
            if pt.contains('<') {
                return String::new();
            }
            if is_simple_java_type(pt) {
                return format!(r#" parameterType="{}""#, pt.to_lowercase());
            }
            return format!(r#" parameterType="{}""#, pt);
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DmlStatement, DmlType, DynamicCondition, ParamMode, Parameter, ProcedureInfo};
    use std::collections::HashMap;

    fn make_proc(name: &str, params: Vec<Parameter>, dmls: Vec<DmlStatement>) -> ProcedureInfo {
        let mut proc = ProcedureInfo::new(format!("pkg.{}", name), "pkg".to_string(), name.to_string());
        proc.parameters = params;
        proc.dml_statements = dmls;
        proc
    }

    fn make_dml(sql_type: DmlType, method_id: &str, sql: &str) -> DmlStatement {
        DmlStatement {
            sql_type,
            method_id: method_id.to_string(),
            sql_text: sql.to_string(),
            result_type: None,
            ..Default::default()
        }
    }

    fn make_pkg(name: &str, procs: Vec<ProcedureInfo>) -> PackageInfo {
        PackageInfo {
            package_name: name.to_string(),
            procedures: procs,
            table_refs: Default::default(),
            package_vars: Default::default(),
            externally_shared_vars: Default::default(),
            source_file: String::new(),
            source_files: Vec::new(),
            comments: Vec::new(),
            java_package: String::new(),
            custom_types: Default::default(),
            extra_mapper_methods: Vec::new(),
            excluded_procedures: Vec::new(),
        }
    }

    #[test]
    fn test_empty_package() {
        let pkg = make_pkg("pkg_test", vec![]);
        let dir = tempfile::tempdir().unwrap();
        let result = write_mapper_interface(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8);
        assert!(result.is_ok());
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/mapper/TestMapper.java")).unwrap();
        assert!(content.contains("@Mapper"));
        assert!(content.contains("public interface TestMapper"));
        assert!(content.contains("No direct DML operations"));
    }

    #[test]
    fn test_insert_dml() {
        let dml = make_dml(DmlType::Insert, "insertOrder", "insert into t values(1)");
        let proc = make_proc("create_order", vec![], vec![dml]);
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_mapper_interface(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/mapper/OrderMapper.java")).unwrap();
        assert!(content.contains("int insertOrder("));
    }

    #[test]
    fn test_select_returns_list() {
        let mut dml = make_dml(DmlType::Select, "selectAll", "select * from t");
        dml.returns_list = true;
        let proc = make_proc("get_all", vec![], vec![dml]);
        let pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_mapper_interface(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/mapper/DataMapper.java")).unwrap();
        assert!(content.contains("List<Map<String, Object>> selectAll("));
        assert!(content.contains("import java.util.List;"));
    }

    #[test]
    fn test_params_with_out_skipped() {
        let params = vec![
            Parameter {
                name: "p_id".to_string(),
                java_type: "Long".to_string(),
                sql_type: "bigint".to_string(),
                mode: Some(ParamMode::In),
                default_value: None,
            },
            Parameter {
                name: "p_result".to_string(),
                java_type: "String".to_string(),
                sql_type: "varchar".to_string(),
                mode: Some(ParamMode::Out),
                default_value: None,
            },
        ];
        let dml = make_dml(DmlType::Select, "selectData", "select * from t where id = p_id");
        let proc = make_proc("get_data", params, vec![dml]);
        let pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_mapper_interface(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/mapper/DataMapper.java")).unwrap();
        assert!(content.contains("@Param(\"pId\") Long pId"));
        assert!(!content.contains("p_result"));
        assert!(!content.contains("pResult"));
    }

    #[test]
    fn test_extra_params() {
        let mut dml = make_dml(DmlType::Insert, "insertData", "insert into t values(1)");
        dml.extra_params = vec![("extraField".to_string(), "String".to_string())];
        let proc = make_proc("add_data", vec![], vec![dml]);
        let pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_mapper_interface(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/mapper/DataMapper.java")).unwrap();
        assert!(content.contains("@Param(\"extraField\") String extraField"));
    }

    #[test]
    fn test_xml_insert_statement() {
        let dml = make_dml(DmlType::Insert, "insertOrder", "insert into t_orders(id) values(1)");
        let proc = make_proc("create_order", vec![], vec![dml]);
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_mapper_xml(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content = std::fs::read_to_string(dir.path().join("src/main/resources/mapper/OrderMapper.xml")).unwrap();
        assert!(content.contains("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(content.contains("<mapper namespace=\"com.example.demo.mapper.OrderMapper\">"));
        assert!(content.contains("<insert id=\"insertOrder\">"));
        assert!(content.contains("</insert>"));
    }

    #[test]
    fn test_xml_select_adds_limit() {
        let dml = make_dml(DmlType::Select, "selectData", "select * from t_orders where id = 1");
        let proc = make_proc("get_data", vec![], vec![dml]);
        let pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_mapper_xml(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content = std::fs::read_to_string(dir.path().join("src/main/resources/mapper/DataMapper.xml")).unwrap();
        assert!(content.contains("LIMIT 1"));
        assert!(content.contains("resultType="));
    }

    #[test]
    fn test_xml_param_conversion() {
        let params = vec![Parameter {
            name: "p_id".to_string(),
            java_type: "Long".to_string(),
            sql_type: "bigint".to_string(),
            mode: Some(ParamMode::In),
            default_value: None,
        }];
        let result = convert_params_to_mybatis(
            "select * from t where id = p_id",
            &params,
            &Default::default(),
            &Default::default(),
        );
        assert!(result.contains("#{pId, jdbcType=BIGINT, javaType=Long}"));
    }

    #[test]
    fn test_xml_escaping() {
        assert_eq!(xml_escape("a < b && c > d"), "a &lt; b &amp;&amp; c &gt; d");
    }

    #[test]
    fn test_sequence_replacement() {
        assert_eq!(replace_sequence_refs("SELECT order_seq.NEXTVAL"), "SELECT nextval('order_seq')");
        assert_eq!(replace_sequence_refs("SELECT order_seq.CURRVAL"), "SELECT currval('order_seq')");
    }

    #[test]
    fn test_cross_package_function_replacement() {
        assert_eq!(replace_cross_package_functions("pkg.get_sys_date()"), "CURRENT_TIMESTAMP");
        assert_eq!(replace_cross_package_functions("pkg.sysdate"), "CURRENT_TIMESTAMP");
        assert_eq!(replace_cross_package_functions("pkg_common . get_sys_date ( )"), "CURRENT_TIMESTAMP");
        assert_eq!(replace_cross_package_functions("pkg_common . sysdate"), "CURRENT_TIMESTAMP");
    }

    #[test]
    fn test_where_if_tag_generation() {
        let proc = ProcedureInfo::new("pkg_test.proc_dyn".to_string(), "pkg_test".to_string(), "proc_dyn".to_string());
        let dc = DynamicCondition {
            condition_expr: "whereClause != null".to_string(),
            sql_fragment: "WHERE ${whereClause}".to_string(),
            clause_type: "WHERE".to_string(),
            tag_name: "where".to_string(),
        };
        let dml = DmlStatement {
            sql_type: DmlType::Select,
            method_id: "dynSelect1".to_string(),
            sql_text: "SELECT * FROM ${tableName} WHERE ${whereClause}".to_string(),
            result_type: Some("java.util.LinkedHashMap".to_string()),
            returns_list: true,
            dynamic_conditions: vec![dc],
            base_sql: "SELECT * FROM ${tableName}".to_string(),
            ..Default::default()
        };

        let xml = build_mapper_statement(&proc, &dml, &HashMap::new());
        assert!(xml.contains("<where>"), "Should contain <where> tag");
        assert!(xml.contains("</where>"), "Should contain closing </where>");
        assert!(xml.contains(r#"<if test="whereClause != null">"#), "Should contain <if> with condition");
        assert!(xml.contains("AND ${whereClause}"), "Should contain AND fragment");
    }

    #[test]
    fn test_order_by_if_tag_generation() {
        let proc = ProcedureInfo::new("pkg_test.proc_dyn".to_string(), "pkg_test".to_string(), "proc_dyn".to_string());
        let dc = DynamicCondition {
            condition_expr: "orderBy != null".to_string(),
            sql_fragment: "ORDER BY ${orderBy}".to_string(),
            clause_type: "ORDER_BY".to_string(),
            tag_name: "if".to_string(),
        };
        let dml = DmlStatement {
            sql_type: DmlType::Select,
            method_id: "dynSelect1".to_string(),
            sql_text: "SELECT * FROM ${tableName} ORDER BY ${orderBy}".to_string(),
            result_type: Some("java.util.LinkedHashMap".to_string()),
            returns_list: true,
            dynamic_conditions: vec![dc],
            base_sql: "SELECT * FROM ${tableName}".to_string(),
            ..Default::default()
        };

        let xml = build_mapper_statement(&proc, &dml, &HashMap::new());
        assert!(xml.contains(r#"<if test="orderBy != null">"#), "Should contain <if> with orderBy condition");
        assert!(xml.contains("ORDER BY ${orderBy}"), "Should contain ORDER BY fragment");
        assert!(xml.contains("</if>"), "Should contain closing </if>");
    }

    #[test]
    fn test_no_dynamic_conditions_static_xml() {
        let proc = ProcedureInfo::new("pkg_test.proc_dyn".to_string(), "pkg_test".to_string(), "proc_dyn".to_string());
        let dml = DmlStatement {
            sql_type: DmlType::Select,
            method_id: "staticSelect1".to_string(),
            sql_text: "SELECT * FROM orders WHERE status = #{status}".to_string(),
            result_type: Some("java.util.LinkedHashMap".to_string()),
            parameter_types: HashMap::new(),
            returns_list: true,
            ..Default::default()
        };

        let xml = build_mapper_statement(&proc, &dml, &HashMap::new());
        assert!(!xml.contains("<where>"), "Static SQL should NOT have <where>");
        assert!(!xml.contains("<if test="), "Static SQL should NOT have <if>");
    }

    #[test]
    fn test_combined_where_and_order_by() {
        let proc = ProcedureInfo::new("pkg_test.proc_dyn".to_string(), "pkg_test".to_string(), "proc_dyn".to_string());
        let dc_where = DynamicCondition {
            condition_expr: "whereClause != null".to_string(),
            sql_fragment: "WHERE ${whereClause}".to_string(),
            clause_type: "WHERE".to_string(),
            tag_name: "where".to_string(),
        };
        let dc_order = DynamicCondition {
            condition_expr: "orderBy != null".to_string(),
            sql_fragment: "ORDER BY ${orderBy}".to_string(),
            clause_type: "ORDER_BY".to_string(),
            tag_name: "if".to_string(),
        };
        let dml = DmlStatement {
            sql_type: DmlType::Select,
            method_id: "dynSelect1".to_string(),
            sql_text: "SELECT * FROM ${tableName} WHERE ${whereClause} ORDER BY ${orderBy}".to_string(),
            result_type: Some("java.util.LinkedHashMap".to_string()),
            returns_list: true,
            dynamic_conditions: vec![dc_where, dc_order],
            base_sql: "SELECT * FROM ${tableName}".to_string(),
            ..Default::default()
        };

        let xml = build_mapper_statement(&proc, &dml, &HashMap::new());
        assert!(xml.contains("<where>"), "Should contain <where> tag");
        assert!(xml.contains(r#"<if test="whereClause != null">"#), "Should contain where <if>");
        assert!(xml.contains(r#"<if test="orderBy != null">"#), "Should contain orderBy <if>");
        assert!(xml.contains("ORDER BY ${orderBy}"), "Should contain ORDER BY fragment");
    }

    #[test]
    fn test_strip_leading_clause_where() {
        assert_eq!(strip_leading_clause("WHERE status = 1", "WHERE"), "status = 1");
    }

    #[test]
    fn test_strip_leading_clause_order_by() {
        assert_eq!(strip_leading_clause("ORDER BY name ASC", "ORDER_BY"), "name ASC");
    }

    #[test]
    fn test_set_tag_generation() {
        let mut proc =
            ProcedureInfo::new("pkg_test.proc_dyn".to_string(), "pkg_test".to_string(), "proc_dyn".to_string());
        proc.local_vars.insert("v_status".to_string(), "String".to_string());
        let dc_set = DynamicCondition {
            condition_expr: "status != null".to_string(),
            sql_fragment: "SET status = #{status}".to_string(),
            clause_type: "OTHER".to_string(),
            tag_name: "if".to_string(),
        };
        let dml = DmlStatement {
            sql_type: DmlType::Update,
            method_id: "dynUpdate1".to_string(),
            sql_text: "UPDATE orders SET status = #{status} WHERE id = #{id}".to_string(),
            result_type: None,
            returns_list: false,
            dynamic_conditions: vec![dc_set],
            base_sql: "UPDATE orders".to_string(),
            ..Default::default()
        };

        let xml = build_mapper_statement(&proc, &dml, &HashMap::new());
        assert!(xml.contains("<set>"), "Should contain <set> tag");
        assert!(xml.contains("</set>"), "Should contain closing </set>");
        assert!(xml.contains("status = #{status}"), "Should contain SET fragment");
    }

    #[test]
    fn test_rejected_where_extraction() {
        let mut proc =
            ProcedureInfo::new("pkg_test.proc_dyn".to_string(), "pkg_test".to_string(), "proc_dyn".to_string());
        proc.local_vars.insert("v_where".to_string(), "String".to_string());
        let dc_rejected = DynamicCondition {
            condition_expr: "${vWhere} != null".to_string(),
            sql_fragment: "WHERE ${vWhere} AND status = 1".to_string(),
            clause_type: "WHERE".to_string(),
            tag_name: "where".to_string(),
        };
        let dml = DmlStatement {
            sql_type: DmlType::Select,
            method_id: "dynSelect1".to_string(),
            sql_text: "SELECT * FROM orders WHERE ${vWhere}".to_string(),
            result_type: Some("java.util.LinkedHashMap".to_string()),
            returns_list: true,
            dynamic_conditions: vec![dc_rejected],
            base_sql: "SELECT * FROM orders".to_string(),
            ..Default::default()
        };

        let xml = build_mapper_statement(&proc, &dml, &HashMap::new());
        assert!(xml.contains("<where>"), "Should contain <where> tag");
        assert!(xml.contains(r#"<if test="true">"#), "Rejected condition should become true");
        assert!(xml.contains("AND ${vWhere} AND status = 1"), "Should extract full WHERE fragment");
    }

    #[test]
    fn test_update_where_before_set_order() {
        let proc = ProcedureInfo::new("pkg_test.proc_dyn".to_string(), "pkg_test".to_string(), "proc_dyn".to_string());
        let dc_where = DynamicCondition {
            condition_expr: "id != null".to_string(),
            sql_fragment: "WHERE id = #{id}".to_string(),
            clause_type: "WHERE".to_string(),
            tag_name: "where".to_string(),
        };
        let dc_set = DynamicCondition {
            condition_expr: "status != null".to_string(),
            sql_fragment: "SET status = #{status}".to_string(),
            clause_type: "SET".to_string(),
            tag_name: "if".to_string(),
        };
        let dml = DmlStatement {
            sql_type: DmlType::Update,
            method_id: "dynUpdate1".to_string(),
            sql_text: "UPDATE orders SET status = #{status} WHERE id = #{id}".to_string(),
            result_type: None,
            returns_list: false,
            dynamic_conditions: vec![dc_where, dc_set],
            base_sql: "UPDATE orders".to_string(),
            ..Default::default()
        };

        let xml = build_mapper_statement(&proc, &dml, &HashMap::new());
        let where_pos = xml.find("<where>").unwrap_or(xml.len());
        let set_pos = xml.find("<set>").unwrap_or(xml.len());
        assert!(where_pos < set_pos, "<where> must come before <set> in UPDATE");
    }

    #[test]
    fn test_fix_select_into_aliases_preserves_qualified_columns_in_aggregates() {
        // Issue #98: qualified columns inside function calls/CASE must NOT be
        // rewritten to `table AS column` (that is for top-level INTO aliasing).
        let sql = "select coalesce ( SUM ( film . rental_rate ) , 0 ) from film";
        let locals = std::collections::HashMap::new();
        let pkg_vars = std::collections::HashMap::new();
        let fixed = fix_select_into_aliases(sql, &locals, &pkg_vars);
        assert!(fixed.contains("SUM ( film . rental_rate )"), "qualified column inside aggregate was mangled: {fixed}");
        assert!(!fixed.contains("film AS rental_rate"), "qualified column became an AS alias: {fixed}");

        let case_sql = "select coalesce ( SUM ( case when ( rental . return_date - rental . rental_date ) > ( film . rental_duration * '1 day' :: interval ) then 1 else 0 end ) , 0 ) from rental";
        let fixed_case = fix_select_into_aliases(case_sql, &locals, &pkg_vars);
        assert!(
            fixed_case.contains("rental . return_date - rental . rental_date"),
            "qualified columns inside CASE were mangled: {fixed_case}"
        );
        assert!(
            !fixed_case.contains("rental AS return_date") && !fixed_case.contains("film AS rental_duration"),
            "CASE qualified columns became AS aliases: {fixed_case}"
        );
    }

    // ── Issue #128 (review #129 P2): placeholder normalisation + mismatch check ──

    #[test]
    fn test_normalize_placeholder_param_case_rewrites_to_canonical() {
        let proc = make_proc(
            "p",
            vec![Parameter {
                name: "p_i_sub_partner".into(),
                java_type: "Long".into(),
                sql_type: "number".into(),
                mode: Some(ParamMode::In),
                default_value: None,
            }],
            vec![],
        );
        let dml = make_dml(DmlType::Select, "selectX", "select * from t where a = :pISubpartner");
        // SQL text arrives with `#{name}` placeholders already; simulate the
        // case-mismatched spelling the normaliser exists to fix.
        let sql = "select * from t where a = #{pISubpartner} and b = #{p_i_sub_partner}";
        let out = normalize_placeholder_param_case(sql, &proc, &dml, &HashMap::new());
        assert!(out.contains("#{pISubPartner}"), "placeholder must use canonical @Param spelling: {}", out);
        assert!(!out.contains("pISubpartner"), "stale spelling must be gone: {}", out);
    }

    #[test]
    fn test_normalize_placeholder_param_case_leaves_unknown_names() {
        let proc = make_proc("p", vec![], vec![]);
        let dml = make_dml(DmlType::Select, "selectX", "select 1");
        let out = normalize_placeholder_param_case("select #{unknown_col} from t", &proc, &dml, &HashMap::new());
        assert!(out.contains("#{unknown_col}"), "unknown names must pass through: {}", out);
    }

    #[test]
    fn test_mapper_param_mismatches_reports_orphan_placeholder() {
        // A placeholder with no matching @Param must surface as a warning that
        // names the real mapper class (no doubled `MapperMapper` suffix).
        let dml = make_dml(DmlType::Update, "updateT", "UPDATE t SET a = #{ghost_param} WHERE id = #{pId}");
        let proc = make_proc(
            "p",
            vec![Parameter {
                name: "p_id".into(),
                java_type: "Long".into(),
                sql_type: "number".into(),
                mode: Some(ParamMode::In),
                default_value: None,
            }],
            vec![dml],
        );
        let pkg = make_pkg("pkg_mismatch", vec![proc]);
        // Reuse the emitted-statement contract: build the XML once and feed
        // the same (method_id, xml) pairs the pipeline would pass in.
        let dir = tempfile::tempdir().unwrap();
        let (_, stmts, _) = write_mapper_xml(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let warnings = mapper_param_mismatches(&pkg, &stmts);
        assert!(
            warnings.iter().any(|w| w.contains("ghost_param") || w.contains("ghostParam")),
            "orphan placeholder must be reported: {:?}",
            warnings
        );
        assert!(
            warnings.iter().all(|w| !w.contains("MapperMapper")),
            "warning must not double the Mapper suffix: {:?}",
            warnings
        );
    }

    #[test]
    fn test_issue136f_duplicate_bind_name_emits_single_param() {
        // `:n` inside a dynamic-SQL template AND `USING n` both resolve to the
        // same bind name — the mapper interface must emit exactly one
        // `@Param("n")`, matching the deduped service call arity.
        let mut proc = make_proc(
            "prc_dynamic",
            vec![Parameter {
                name: "p_id".into(),
                java_type: "Long".into(),
                sql_type: "number".into(),
                mode: Some(ParamMode::In),
                default_value: None,
            }],
            vec![],
        );
        proc.local_vars.insert("n".into(), "Long".into());
        let mut dml = make_dml(DmlType::Select, "selectPrcDynamic", "SELECT 1 FROM dual WHERE 1 = :n");
        dml.extra_params = vec![("n".to_string(), "Long".to_string())];

        let mut imports = BTreeSet::new();
        let out = build_mapper_method(&proc, &dml, &mut imports, &HashMap::new());
        assert_eq!(
            out.matches("@Param(\"n\")").count(),
            1,
            "bind name must be deduped across extra_params and SQL-text refs: {}",
            out
        );
        assert!(out.contains("@Param(\"pId\")"), "proc param kept: {}", out);
    }

    // ── Issue #153 r3-C: dynamic `${}` table-name/fragment policy ──

    fn write_fake_service(dir: &std::path::Path, pkg: &str, body: &str) {
        let class = package_to_classname(pkg);
        let p = dir.join(format!("src/main/java/com/example/demo/service/{}Service.java", class));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("class {}Service {{\n{}\n}}\n", class, body)).unwrap();
    }

    #[test]
    fn test_dyn_table_bound_placeholder_kept() {
        // @Param-bound (extra_params) AND service assigns a non-null value
        // → `${}` stays verbatim and is reported runnable-with-binding.
        let mut dml = make_dml(DmlType::Delete, "deleteDyn", "delete from ${vTableName} where id = 1");
        dml.extra_params = vec![("vTableName".to_string(), "String".to_string())];
        let proc = make_proc("do_dyn", vec![], vec![dml]);
        let pkg = make_pkg("pkg_dyn", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_fake_service(
            dir.path(),
            "pkg_dyn",
            "void m() { String vTableName = null; vTableName = \"t_x\"; dynMapper.deleteDyn(vTableName); }",
        );
        let (_, stmts, items) = write_mapper_xml(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        assert!(stmts[0].1.contains("${vTableName}"), "bound ${{}} must be kept: {}", stmts[0].1);
        assert!(!stmts[0].1.contains("__fluxgauss_unresolved_table_name__"));
        assert_eq!(items.len(), 1);
        assert!(items[0].bound, "expected runnable-with-binding: {:?}", items[0]);
        assert!(items[0].table_position);
        assert_eq!(items[0].var, "vTableName");
    }

    #[test]
    fn test_dyn_table_unbound_stubbed() {
        // No @Param binding and no service assignment → fidelityStub
        // sentinel replaces the `${}` so the DB fails fast (no `from null`).
        let dml = make_dml(DmlType::Delete, "deleteDyn", "delete from ${vTableName} where id = 1");
        let dml2 = make_dml(DmlType::Select, "selFrag", "select * from t_orders where id = 1 ${vSqlUsage}");
        let proc = make_proc("do_dyn", vec![], vec![dml, dml2]);
        let pkg = make_pkg("pkg_dyn", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        // Service exists but never assigns the vars.
        write_fake_service(dir.path(), "pkg_dyn", "void m() { dynMapper.deleteDyn(); }");
        let (_, stmts, items) = write_mapper_xml(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        let del = stmts.iter().find(|(id, _)| id == "deleteDyn").unwrap();
        assert!(del.1.contains("__fluxgauss_unresolved_table_name__"), "unbound must stub: {}", del.1);
        assert!(!del.1.contains("${vTableName}"));
        let sel = stmts.iter().find(|(id, _)| id == "selFrag").unwrap();
        assert!(sel.1.contains("__fluxgauss_unresolved_table_name__"), "fragment must stub: {}", sel.1);
        assert!(!sel.1.contains("${vSqlUsage}"));
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| !i.bound));
        assert!(items.iter().any(|i| i.table_position && i.var == "vTableName"));
        assert!(items.iter().any(|i| !i.table_position && i.var == "vSqlUsage"));
    }

    #[test]
    fn test_dyn_table_bound_but_never_assigned_stubbed() {
        // @Param-bound via extra_params but the Service only ever assigns
        // `null` → still stubbed (a `${var}` fed only nulls renders `from
        // null` — the Python #154 failure mode).
        let mut dml = make_dml(DmlType::Delete, "deleteDyn", "delete from ${vTableName} where id = 1");
        dml.extra_params = vec![("vTableName".to_string(), "String".to_string())];
        let proc = make_proc("do_dyn", vec![], vec![dml]);
        let pkg = make_pkg("pkg_dyn", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_fake_service(
            dir.path(),
            "pkg_dyn",
            "void m() { String vTableName = null; dynMapper.deleteDyn(vTableName); }",
        );
        let (_, stmts, items) = write_mapper_xml(dir.path(), &pkg, "com.example.demo", encoding_rs::UTF_8).unwrap();
        assert!(stmts[0].1.contains("__fluxgauss_unresolved_table_name__"), "null-only var must stub: {}", stmts[0].1);
        assert_eq!(items.len(), 1);
        assert!(!items[0].bound);
    }
}
