use std::collections::BTreeSet;
use std::path::Path;

use encoding_rs::Encoding;

use crate::generate::mapper::resolve_import;
use crate::generate::writer::{indent_java_body, CodeWriter};

static WORD_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\b([a-zA-Z_]\w*)\b").unwrap());
use crate::naming::{java_method_name, package_to_classname, snake_to_camel, snake_to_pascal};
use crate::type_map::sql_type_to_java;
use crate::types::{DmlType, PackageInfo};

// ── Issue #158: NULL fidelity for String.valueOf(<mapper/service call>) ──

/// True when `arg` (trimmed) is exactly one call to a mapper/service scalar
/// producer — i.e. `String.valueOf(arg)` would turn a SQL NULL into the
/// literal string `"null"`. Covers the `mapper.` placeholder used inside
/// `java_logic_lines` (renamed to `{Pkg}Mapper.` at emit time), injected
/// `xxxService.`/`xxxMapper.` receivers, `this.` self-calls, and already
/// rewritten `_strOrNull(...)` so nested wrappers collapse.
fn is_nullable_scalar_call(arg: &str) -> bool {
    static CALL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:(?:mapper|this)\.|[A-Za-z_]\w*(?:Mapper|Service)\.)[A-Za-z_]\w*\s*\(|^_strOrNull\(")
            .unwrap()
    });
    let t = arg.trim();
    if !CALL_RE.is_match(t) || !t.ends_with(')') {
        return false;
    }
    // The first '(' after the callee must close at the very end of `arg` —
    // otherwise the valueOf argument is a larger expression, not a bare call.
    let open = t.find('(').unwrap();
    let mut depth = 0i32;
    for (i, ch) in t.char_indices().skip_while(|(i, _)| *i < open) {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i == t.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

/// Rewrite `String.valueOf(<nullable scalar call>)` → `_strOrNull(<call>)`
/// in one string. Returns (new_string, replacements).
fn rewrite_str_value_of_nullable(src: &str) -> (String, usize) {
    const NEEDLE: &str = "String.valueOf(";
    let mut out = String::with_capacity(src.len());
    let mut count = 0usize;
    let mut i = 0usize;
    while let Some(pos) = src[i..].find(NEEDLE) {
        let start = i + pos;
        let arg_start = start + NEEDLE.len();
        // Balanced-paren scan for the valueOf argument (string/char aware).
        let bytes = src.as_bytes();
        let mut j = arg_start;
        let mut depth = 1i32;
        let mut in_str = false;
        let mut in_chr = false;
        let mut esc = false;
        let mut arg_end = None;
        while j < bytes.len() {
            let c = bytes[j] as char;
            if esc {
                esc = false;
            } else if in_str {
                match c {
                    '\\' => esc = true,
                    '"' => in_str = false,
                    _ => {}
                }
            } else if in_chr {
                match c {
                    '\\' => esc = true,
                    '\'' => in_chr = false,
                    _ => {}
                }
            } else {
                match c {
                    '"' => in_str = true,
                    '\'' => in_chr = true,
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            arg_end = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            j += 1;
        }
        let Some(end) = arg_end else { break };
        let arg = &src[arg_start..end];
        if is_nullable_scalar_call(arg) {
            out.push_str(&src[i..start]);
            out.push_str("_strOrNull(");
            out.push_str(arg);
            out.push(')');
            count += 1;
            i = end + 1;
        } else {
            // Not eligible — copy through the needle and keep scanning inside
            // the argument so nested String.valueOf calls are still found.
            out.push_str(&src[i..arg_start]);
            i = arg_start;
        }
    }
    out.push_str(&src[i..]);
    (out, count)
}

/// Issue #158: rewrite every `String.valueOf(<mapper/service scalar>)` in the
/// proc's emitted fields to `_strOrNull(...)` so SQL NULL stays NULL instead
/// of becoming the literal `"null"`. Returns the number of rewrites.
pub(crate) fn apply_null_passthrough(pkg: &mut PackageInfo) -> usize {
    let mut total = 0usize;
    for proc in &mut pkg.procedures {
        for _ in 0..8 {
            let mut changed = 0usize;
            for line in &mut proc.java_logic_lines {
                let (new, n) = rewrite_str_value_of_nullable(line);
                if n > 0 {
                    *line = new;
                    changed += n;
                }
            }
            for v in proc.local_var_defaults.values_mut() {
                let (new, n) = rewrite_str_value_of_nullable(v);
                if n > 0 {
                    *v = new;
                    changed += n;
                }
            }
            for p in &mut proc.parameters {
                if let Some(d) = &mut p.default_value {
                    let (new, n) = rewrite_str_value_of_nullable(d);
                    if n > 0 {
                        *d = new;
                        changed += n;
                    }
                }
            }
            total += changed;
            if changed == 0 {
                break;
            }
        }
    }
    for v in pkg.package_vars.values_mut() {
        if let Some(d) = &mut v.default_value {
            for _ in 0..8 {
                let (new, n) = rewrite_str_value_of_nullable(d);
                if n == 0 {
                    break;
                }
                *d = new;
                total += n;
            }
        }
    }
    total
}

/// Issue #158 lint: any remaining `String.valueOf(<mapper/service call>)`
/// that the rewriter could not reach (e.g. inside string templates) is a
/// NULL-fidelity hazard — surfaced as a warning, not silently ignored.
pub fn lint_null_passthrough(pkg: &PackageInfo) -> Vec<String> {
    let mut hits = Vec::new();
    static REMAIN_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"String\.valueOf\(\s*(?:(?:mapper|this)\.|[A-Za-z_]\w*(?:Mapper|Service)\.)[A-Za-z_]\w*\s*\(",
        )
        .unwrap()
    });
    for proc in &pkg.procedures {
        for line in &proc.java_logic_lines {
            if REMAIN_RE.is_match(line) {
                hits.push(format!("{}.{}: {}", pkg.package_name, proc.proc_name, line.trim()));
            }
        }
    }
    hits
}

#[allow(clippy::too_many_arguments)]
pub fn write_service_class(
    base_path: &Path,
    pkg: &mut PackageInfo,
    base_package: &str,
    service_injections: &std::collections::HashMap<String, String>,
    lazy_vars: &std::collections::HashSet<String>,
    encoding: &'static Encoding,
    debug: bool,
    tx_mode: &str,
) -> std::io::Result<String> {
    let mut sorted_injections: Vec<(&String, &String)> = service_injections.iter().collect();
    sorted_injections.sort_by_key(|(k, _)| k.as_str());
    // Issue #158: NULL fidelity — String.valueOf(<mapper/service scalar>)
    // must not turn SQL NULL into the literal "null".
    apply_null_passthrough(pkg);
    // Issue #159: COMMIT-bearing procs need a TransactionTemplate for
    // per-segment transactions in `segment` mode.
    let needs_tx_template = tx_mode == "segment"
        && pkg.procedures.iter().any(|p| {
            p.java_logic_lines.iter().any(|l| l.contains("// COMMIT;"))
                || p.local_var_defaults.values().any(|l| l.contains("// COMMIT;"))
                || p.var_assignments.values().any(|l| l.contains("// COMMIT;"))
                || p.cursor_decls.values().any(|l| l.contains("// COMMIT;"))
        });
    let java_pkg = format!("{}.service", base_package);
    let svc_dir = base_path.join(format!("src/main/java/{}/service", base_package.replace('.', "/")));
    let class_name = format!("{}Service", package_to_classname(&pkg.package_name));
    let mapper_var = format!("{}Mapper", {
        let cn = package_to_classname(&pkg.package_name);
        let mut c = cn.chars();
        match c.next() {
            Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
            None => String::new(),
        }
    });

    let mut all_imports: BTreeSet<String> = BTreeSet::new();
    all_imports.insert(format!("import {}.mapper.{}Mapper;", base_package, package_to_classname(&pkg.package_name)));
    all_imports.insert(format!("import {}.exception.BusinessException;", base_package));
    all_imports.insert("import org.slf4j.Logger;".to_string());
    all_imports.insert("import org.slf4j.LoggerFactory;".to_string());
    all_imports.insert("import org.springframework.stereotype.Service;".to_string());
    all_imports.insert("import org.springframework.transaction.annotation.Transactional;".to_string());
    if needs_tx_template {
        all_imports.insert("import org.springframework.transaction.support.TransactionTemplate;".to_string());
    }
    if !lazy_vars.is_empty() {
        all_imports.insert("import org.springframework.context.annotation.Lazy;".to_string());
    }

    for proc in &pkg.procedures {
        all_imports.extend(proc.imports.iter().cloned());
        for p in &proc.parameters {
            if let Some(imp) = resolve_import(&p.java_type) {
                all_imports.insert(imp);
            }
        }
    }

    for (svc_var, pkg_name) in &sorted_injections {
        let svc_class = if !pkg_name.is_empty() {
            format!("{}Service", package_to_classname(pkg_name))
        } else {
            let part = svc_var.replace("Service", "");
            format!("{}Service", package_to_classname(&part))
        };
        all_imports.insert(format!("import {}.service.{};", base_package, svc_class));
    }

    let all_body: String = pkg
        .procedures
        .iter()
        .flat_map(|p| p.java_logic_lines.iter().cloned().chain(p.local_var_defaults.values().cloned()))
        .collect::<Vec<_>>()
        .join(" ");
    let has_list_return = pkg.procedures.iter().any(|p| {
        if p.is_function {
            p.return_type.as_ref().is_some_and(|t| t.contains("List"))
        } else {
            p.parameters.iter().any(|pp| pp.is_out() && pp.is_refcursor())
        }
    });
    let has_map_in_body = all_body.contains("Map<String") || has_list_return;
    let has_cursor_results = pkg.procedures.iter().any(|p| !p.open_cursors.is_empty());
    // Package-level vars are emitted as field initializers (`= new HashMap<>()`,
    // `= new ArrayList<>()`) which never appear in java_logic_lines — scan their
    // declared types too or the imports are missing (issue #124 exposed this:
    // a record-typed package var now resolves to Map<String, Object>).
    let has_pkg_map_var = pkg.package_vars.values().any(|v| v.java_type.contains("Map<"));
    let has_pkg_list_var = pkg.package_vars.values().any(|v| v.java_type.contains("List<"));
    if all_body.contains("List<") || has_list_return || has_cursor_results || has_pkg_list_var {
        all_imports.insert("import java.util.List;".to_string());
    }
    if has_map_in_body || has_cursor_results || has_pkg_map_var {
        all_imports.insert("import java.util.Map;".to_string());
    }
    if all_body.contains("HashMap<") || all_body.contains("new HashMap") || has_pkg_map_var {
        all_imports.insert("import java.util.HashMap;".to_string());
    }
    if all_body.contains("BigDecimal") {
        all_imports.insert("import java.math.BigDecimal;".to_string());
    }
    if all_body.contains("Arrays.") {
        all_imports.insert("import java.util.Arrays;".to_string());
    }
    if all_body.contains("AtomicReference<")
        || pkg.procedures.iter().any(|p| p.parameters.iter().any(|p| p.is_out()))
        || pkg.procedures.iter().any(|p| !p.out_local_vars.is_empty())
    {
        all_imports.insert("import java.util.concurrent.atomic.AtomicReference;".to_string());
    }
    let has_map_var = pkg.procedures.iter().any(|p| p.local_vars.values().any(|t| t.contains("Map<String")));
    if has_map_var {
        all_imports.insert("import java.util.HashMap;".to_string());
    }

    let mut w = CodeWriter::new();
    w.line(&format!("package {};", java_pkg));
    w.blank();
    for imp in &all_imports {
        w.line(imp);
    }
    w.blank();
    w.line("@Service");
    if !pkg.source_file.is_empty() {
        w.line(&format!("// Source: {}", pkg.source_file));
    }
    w.line(&format!("public class {} {{", class_name));
    w.push_indent();
    w.line(&format!("private static final Logger log = LoggerFactory.getLogger({}.class);", class_name));
    w.blank();

    let mapper_class = format!("{}Mapper", package_to_classname(&pkg.package_name));
    w.line(&format!("private final {mapper_class} {mapper_var};"));
    if needs_tx_template {
        w.line("private final TransactionTemplate transactionTemplate;");
    }
    for (svc_var, pkg_name) in &sorted_injections {
        let svc_class = if !pkg_name.is_empty() {
            format!("{}Service", package_to_classname(pkg_name))
        } else {
            let part = svc_var.replace("Service", "");
            format!("{}Service", package_to_classname(&part))
        };
        w.line(&format!("private final {} {};", svc_class, svc_var));
    }
    // Collect all package variable names that are written in any procedure
    let written_package_vars: std::collections::HashSet<&str> =
        pkg.procedures.iter().flat_map(|p| p.written_package_vars.iter().map(|s| s.as_str())).collect();
    let mut sorted_pkg_vars: Vec<_> = pkg.package_vars.iter().collect();
    sorted_pkg_vars.sort_by_key(|(k, _)| *k);
    for (var_name, var_info) in sorted_pkg_vars {
        let field_name = crate::naming::java_safe_identifier(&crate::naming::snake_to_camel(var_name));
        // Issue #136: vars accessed from other packages via `<pkg>Service.<var>`
        // must be visible AND writable outside this class — emit `public
        // static` (never `final`) for exactly those, marked by
        // mark_externally_shared_vars during analysis. Non-final is required
        // because the same access shape serves cross-package writes.
        let externally_shared = pkg.externally_shared_vars.contains(var_name);
        // `final` is dropped only for non-constant externally-shared vars:
        // constant vars never receive emitted writes (they degrade to a
        // comment), so `public static final` stays correct for reads.
        let is_readonly =
            var_info.is_constant || (!written_package_vars.contains(var_name.as_str()) && !externally_shared);
        // Issue #192: with no explicit DEFAULT the initializer must stay
        // `null` — coercion would resurrect type-zero literals
        // (BigDecimal.ZERO / 0L / 0) for the implicit default.
        let coerced_default = match var_info.default_value.as_deref() {
            Some(d) => coerce_default_value(&var_info.java_type, d, None),
            None => {
                let d = default_for_type(&var_info.java_type);
                if d == "null" {
                    "null".to_string()
                } else {
                    coerce_default_value(&var_info.java_type, d, None)
                }
            }
        };
        let vis = if externally_shared { "public" } else { "private" };
        if is_readonly {
            w.line(&format!("{} static final {} {} = {};", vis, var_info.java_type, field_name, coerced_default));
        } else {
            w.line(&format!("{} static {} {} = {};", vis, var_info.java_type, field_name, coerced_default));
        }
        if var_info.java_type == "BigDecimal" {
            all_imports.insert("import java.math.BigDecimal;".to_string());
        }
    }
    w.blank();

    let mut constructor_params =
        vec![format!("{} {}", format!("{}Mapper", package_to_classname(&pkg.package_name)), mapper_var)];
    let mut constructor_assigns = vec![format!("this.{} = {};", mapper_var, mapper_var)];
    if needs_tx_template {
        constructor_params.push("TransactionTemplate transactionTemplate".to_string());
        constructor_assigns.push("this.transactionTemplate = transactionTemplate;".to_string());
    }
    for (svc_var, _pkg_name) in &sorted_injections {
        let svc_class = if let Some(pn) = service_injections.get(*svc_var) {
            if !pn.is_empty() {
                format!("{}Service", package_to_classname(pn))
            } else {
                let part = svc_var.replace("Service", "");
                format!("{}Service", package_to_classname(&part))
            }
        } else {
            let part = svc_var.replace("Service", "");
            format!("{}Service", package_to_classname(&part))
        };
        // Issue #145 B3: SCC 环内边用 @Lazy 延迟解析，打破构造器循环依赖。
        let lazy_ann = if lazy_vars.contains(*svc_var) { "@Lazy " } else { "" };
        constructor_params.push(format!("{}{} {}", lazy_ann, svc_class, svc_var));
        constructor_assigns.push(format!("this.{} = {};", svc_var, svc_var));
    }
    w.line(&format!("public {}({}) {{", class_name, constructor_params.join(", ")));
    w.push_indent();
    for assign in &constructor_assigns {
        w.line(assign);
    }
    w.pop_indent();
    w.line("}");

    // Generate inner static classes for RECORD custom types
    let mut sorted_custom_types: Vec<(&String, &crate::types::CustomTypeInfo)> = pkg.custom_types.iter().collect();
    sorted_custom_types.sort_by_key(|(k, _)| k.as_str());
    for (type_name, type_info) in &sorted_custom_types {
        if type_info.is_record && !type_info.fields.is_empty() {
            let inner_cls = custom_type_classname(type_name);
            w.blank();
            w.line(&format!("public static class {} {{", inner_cls));
            w.push_indent();
            for (fld_name, fld_java_type) in &type_info.fields {
                let fld_java = snake_to_camel(fld_name);
                w.line(&format!("public {} {};", fld_java_type, fld_java));
            }
            w.pop_indent();
            w.line("}");
        }
    }

    let object_pkg_var_names: Vec<String> = pkg
        .package_vars
        .iter()
        .filter(|(_, v)| v.java_type == "Object")
        .map(|(name, _)| snake_to_camel(name))
        .collect();

    let has_any_array_vars = pkg.procedures.iter().any(|p| p.has_array_vars);

    for proc in pkg.procedures.iter_mut() {
        w.blank();
        let method = build_service_method(proc, &mapper_var, &object_pkg_var_names, &pkg.package_vars, debug, tx_mode);
        for line in method.split('\n') {
            w.raw_line(line);
        }
    }

    if has_any_array_vars {
        w.blank();
        w.line("public java.util.List<String> stringToArray(String str, String delimiter) {");
        w.line("    if (str == null || str.isEmpty()) return java.util.Collections.emptyList();");
        w.line("    return java.util.Arrays.asList(str.split(java.util.regex.Pattern.quote(delimiter)));");
        w.line("}");
    }

    // PR #143 review: helper detection must cover EVERY generated call site —
    // declaration initializers (local_var_defaults), package-var defaults and
    // parameter defaults emit into the class/method body too, so scanning only
    // java_logic_lines misses initializer-only _xmlConcat/_extractValue calls.
    let all_body: String = pkg
        .procedures
        .iter()
        .flat_map(|p| {
            p.java_logic_lines
                .iter()
                .cloned()
                .chain(p.local_var_defaults.values().cloned())
                .chain(p.parameters.iter().filter_map(|pa| pa.default_value.clone()))
        })
        .chain(pkg.package_vars.values().filter_map(|v| v.default_value.clone()))
        .collect::<Vec<_>>()
        .join(" ");
    if all_body.contains("this.jsonbArrayLength(") {
        w.blank();
        w.line("public Integer jsonbArrayLength(String jsonb) {");
        w.line("    try {");
        w.line("        return new com.fasterxml.jackson.databind.ObjectMapper().readValue(jsonb, com.fasterxml.jackson.databind.JsonNode.class).size();");
        w.line("    } catch (Exception e) { return 0; }");
        w.line("}");
    }
    if all_body.contains("this.jsonbBuildObject(") {
        w.blank();
        w.line("public String jsonbBuildObject(Object... args) {");
        w.line("    java.util.Map<String, Object> map = new java.util.LinkedHashMap<>();");
        w.line("    for (int i = 0; i + 1 < args.length; i += 2) {");
        w.line("        map.put(String.valueOf(args[i]), args[i + 1]);");
        w.line("    }");
        w.line("    try { return new com.fasterxml.jackson.databind.ObjectMapper().writeValueAsString(map); }");
        w.line("    catch (Exception e) { throw new RuntimeException(e); }");
        w.line("}");
    }
    if all_body.contains("this._md5(") {
        w.blank();
        w.line("private String _md5(String input) {");
        w.line("    try {");
        w.line("        return String.format(\"%032x\", new java.math.BigInteger(1, java.security.MessageDigest.getInstance(\"MD5\").digest(input.getBytes())));");
        w.line("    } catch (java.security.NoSuchAlgorithmException e) {");
        w.line("        throw new RuntimeException(e);");
        w.line("    }");
        w.line("}");
    }
    if all_body.contains("_xmlConcat(") {
        w.blank();
        w.line("private String _xmlConcat(Object... parts) {");
        w.line("    // XMLCONCAT 语义：跳过 null 段；全 null 时返回 null");
        w.line("    StringBuilder sb = new StringBuilder();");
        w.line("    boolean any = false;");
        w.line("    for (Object p : parts) {");
        w.line("        if (p != null) { any = true; sb.append(String.valueOf(p)); }");
        w.line("    }");
        w.line("    return any ? sb.toString() : null;");
        w.line("}");
    }
    if all_body.contains("_xmlElement(") {
        w.blank();
        w.line("private String _xmlElement(String alias, Object value) {");
        w.line("    // XMLFOREST item：<alias>escaped-value</alias>；null 值产生空元素");
        w.line("    String text = value == null ? \"\" : _xmlEscape(String.valueOf(value));");
        w.line("    String name = _xmlEscape(alias);");
        w.line("    return \"<\" + name + \">\" + text + \"</\" + name + \">\";");
        w.line("}");
        w.blank();
        w.line("private String _xmlEscape(String s) {");
        w.line("    return s.replace(\"&\", \"&amp;\").replace(\"<\", \"&lt;\").replace(\">\", \"&gt;\")");
        w.line("            .replace(\"\\\"\", \"&quot;\").replace(\"'\", \"&apos;\");");
        w.line("}");
    }
    if all_body.contains("_unsupportedScalarSublink(") {
        w.blank();
        w.line("private <T> T _unsupportedScalarSublink(String procId) {");
        w.line("    // ScalarSublink/InSubquery 子查询谓词暂不支持 — 显式失败而非静默降级（PR #143 review）");
        w.line("    throw new UnsupportedOperationException(\"ScalarSublink subquery predicate not supported at \" + procId);");
        w.line("}");
    }
    // Issue #153: unresolved PL/pgSQL function calls (`/* TOBEFIX: unresolved
    // fn … */ fluxgaussUnresolvedFn(fn, caller, line)`) throw at runtime
    // instead of silently evaluating to null. Generic <T> return keeps every
    // expression position compilable.
    if all_body.contains("fluxgaussUnresolvedFn(") {
        w.blank();
        w.line("private static <T> T fluxgaussUnresolvedFn(String fn, String caller, int line) {");
        w.line("    throw new UnsupportedOperationException(\"unresolved PL/pgSQL function \" + fn + \" invoked by \" + caller + \" (source line \" + line + \")\");");
        w.line("}");
    }
    // Issue #158: null-preserving String.valueOf wrapper — SQL NULL must stay
    // null, not become the literal "null".
    if all_body.contains("_strOrNull(") {
        w.blank();
        w.line("private static String _strOrNull(Object v) {");
        w.line("    return v == null ? null : String.valueOf(v);");
        w.line("}");
    }
    // Issue #192 round 3: SQL three-valued-logic helpers for AND/OR/NOT in
    // value position. `Boolean` params autobox primitive operands; NULL
    // operands stay NULL (FALSE dominates AND, TRUE dominates OR).
    if all_body.contains("_and3(") {
        w.blank();
        w.line("private static Boolean _and3(Boolean a, Boolean b) {");
        w.line("    if (Boolean.FALSE.equals(a) || Boolean.FALSE.equals(b)) return Boolean.FALSE;");
        w.line("    if (a == null || b == null) return null;");
        w.line("    return Boolean.TRUE;");
        w.line("}");
    }
    if all_body.contains("_or3(") {
        w.blank();
        w.line("private static Boolean _or3(Boolean a, Boolean b) {");
        w.line("    if (Boolean.TRUE.equals(a) || Boolean.TRUE.equals(b)) return Boolean.TRUE;");
        w.line("    if (a == null || b == null) return null;");
        w.line("    return Boolean.FALSE;");
        w.line("}");
    }
    if all_body.contains("_not3(") {
        w.blank();
        w.line("private static Boolean _not3(Boolean a) {");
        w.line("    return a == null ? null : !a;");
        w.line("}");
    }
    // Issue #192 round 3: CHR must preserve NULL and accept boxed numeric
    // operands — `(char)(Integer-ternary)` does not compile (unbox+narrow
    // is not a legal cast chain).
    if all_body.contains("_chr(") {
        w.blank();
        w.line("private static String _chr(Object v) {");
        w.line("    if (v == null) return null;");
        w.line("    int code;");
        w.line("    if (v instanceof Number) code = ((Number) v).intValue();");
        w.line("    else if (v instanceof Character) code = (Character) v;");
        w.line("    else code = Integer.parseInt(String.valueOf(v).trim());");
        w.line("    return String.valueOf((char) code);");
        w.line("}");
    }
    // `substrb` byte semantics: slice the UTF-8 encoding so multi-byte
    // characters can be split (matching the target DB, which returns the
    // raw trailing bytes — Java decodes them as U+FFFD instead).
    if all_body.contains("_substrb(") {
        w.blank();
        w.line("private static String _substrb(Object s, int start, Integer len) {");
        w.line("    if (s == null) return null;");
        w.line("    if (len != null && len <= 0) return null;");
        w.line("    byte[] b = String.valueOf(s).getBytes(java.nio.charset.StandardCharsets.UTF_8);");
        w.line("    int from = Math.max(0, start - 1);");
        w.line("    if (from >= b.length) return \"\";");
        w.line("    int to = len == null || len > b.length - from ? b.length : from + len;");
        w.line("    return new String(b, from, Math.max(0, to - from), java.nio.charset.StandardCharsets.UTF_8);");
        w.line("}");
    }
    // map_object ADT helpers (#177): receivers may be a plain Map or an
    // AtomicReference-wrapped OUT/INOUT param whose referent is still null —
    // lazily seed an empty map on write, read null/0 on read.
    if all_body.contains("_adItem(") || all_body.contains("_adMap(") || all_body.contains("_adCount(") {
        w.blank();
        w.line("@SuppressWarnings(\"unchecked\")");
        w.line("private static java.util.Map<Object, Object> _adMap(Object mapOrRef) {");
        w.line("    Object m = mapOrRef instanceof java.util.concurrent.atomic.AtomicReference");
        w.line("        ? ((java.util.concurrent.atomic.AtomicReference<?>) mapOrRef).get() : mapOrRef;");
        w.line("    return m instanceof java.util.Map ? (java.util.Map<Object, Object>) m : null;");
        w.line("}");
        w.line("private static void _adItem(Object mapOrRef, Object k, Object v) {");
        w.line("    if (mapOrRef instanceof java.util.concurrent.atomic.AtomicReference) {");
        w.line("        java.util.concurrent.atomic.AtomicReference<Object> ref =");
        w.line("            (java.util.concurrent.atomic.AtomicReference<Object>) mapOrRef;");
        w.line("        Object m = ref.get();");
        w.line("        if (!(m instanceof java.util.Map)) { m = new java.util.HashMap<>(); ref.set(m); }");
        w.line("        ((java.util.Map<Object, Object>) m).put(k, v);");
        w.line("        return;");
        w.line("    }");
        w.line("    java.util.Map<Object, Object> m = _adMap(mapOrRef);");
        w.line("    if (m != null) m.put(k, v);");
        w.line("}");
        w.line("private static int _adCount(Object mapOrRef) {");
        w.line("    java.util.Map<Object, Object> m = _adMap(mapOrRef);");
        w.line("    return m == null ? 0 : m.size();");
        w.line("}");
    }
    // Issue #156: Object→numeric coercion helpers for SELECT INTO targets
    // whose declared type differs from the mapper scalar's runtime type.
    // null 透传；解析失败抛 BusinessException（INVALID_NUMBER）。
    if all_body.contains("_toLong(") {
        w.blank();
        w.line("private static Long _toLong(Object v) {");
        w.line("    if (v == null) return null;");
        w.line("    if (v instanceof Number) return ((Number) v).longValue();");
        w.line("    if (v instanceof Character) return (long) ((Character) v);");
        w.line("    String _s = String.valueOf(v);");
        w.line("    if (_s.isEmpty() || \"null\".equals(_s)) return null;");
        w.line("    try { return Long.parseLong(_s.trim()); }");
        w.line("    catch (NumberFormatException e) { throw new BusinessException(\"INVALID_NUMBER: cannot parse Long from '\" + _s + \"'\", e); }");
        w.line("}");
    }
    if all_body.contains("_toInteger(") {
        w.blank();
        w.line("private static Integer _toInteger(Object v) {");
        w.line("    if (v == null) return null;");
        w.line("    if (v instanceof Number) return ((Number) v).intValue();");
        w.line("    if (v instanceof Character) return (int) ((Character) v);");
        w.line("    String _s = String.valueOf(v);");
        w.line("    if (_s.isEmpty() || \"null\".equals(_s)) return null;");
        w.line("    try { return Integer.parseInt(_s.trim()); }");
        w.line("    catch (NumberFormatException e) { throw new BusinessException(\"INVALID_NUMBER: cannot parse Integer from '\" + _s + \"'\", e); }");
        w.line("}");
    }
    if all_body.contains("_toDouble(") {
        w.blank();
        w.line("private static Double _toDouble(Object v) {");
        w.line("    if (v == null) return null;");
        w.line("    if (v instanceof Number) return ((Number) v).doubleValue();");
        w.line("    if (v instanceof Character) return (double) ((Character) v);");
        w.line("    String _s = String.valueOf(v);");
        w.line("    if (_s.isEmpty() || \"null\".equals(_s)) return null;");
        w.line("    try { return Double.parseDouble(_s.trim()); }");
        w.line("    catch (NumberFormatException e) { throw new BusinessException(\"INVALID_NUMBER: cannot parse Double from '\" + _s + \"'\", e); }");
        w.line("}");
    }
    if all_body.contains("_toFloat(") {
        w.blank();
        w.line("private static Float _toFloat(Object v) {");
        w.line("    if (v == null) return null;");
        w.line("    if (v instanceof Number) return ((Number) v).floatValue();");
        w.line("    if (v instanceof Character) return (float) ((Character) v);");
        w.line("    String _s = String.valueOf(v);");
        w.line("    if (_s.isEmpty() || \"null\".equals(_s)) return null;");
        w.line("    try { return Float.parseFloat(_s.trim()); }");
        w.line("    catch (NumberFormatException e) { throw new BusinessException(\"INVALID_NUMBER: cannot parse Float from '\" + _s + \"'\", e); }");
        w.line("}");
    }
    if all_body.contains("_toBigDecimal(") {
        w.blank();
        w.line("private static java.math.BigDecimal _toBigDecimal(Object v) {");
        w.line("    if (v == null) return null;");
        w.line("    if (v instanceof java.math.BigDecimal) return (java.math.BigDecimal) v;");
        w.line("    if (v instanceof Number) return java.math.BigDecimal.valueOf(((Number) v).doubleValue());");
        w.line("    String _s = String.valueOf(v);");
        w.line("    if (_s.isEmpty() || \"null\".equals(_s)) return null;");
        w.line("    try { return new java.math.BigDecimal(_s.trim()); }");
        w.line("    catch (NumberFormatException e) { throw new BusinessException(\"INVALID_NUMBER: cannot parse BigDecimal from '\" + _s + \"'\", e); }");
        w.line("}");
    }
    if all_body.contains("_extractValue(") {
        w.blank();
        w.line("private String _extractValue(String xml, String xpath) {");
        w.line("    // EXTRACTVALUE 语义：对 xml 应用 xpath 取文本；节点缺失/解析失败返回 null");
        w.line("    if (xml == null || xpath == null) return null;");
        w.line("    try {");
        w.line("        javax.xml.xpath.XPath xp = javax.xml.xpath.XPathFactory.newInstance().newXPath();");
        w.line("        Object r = xp.evaluate(xpath, new org.xml.sax.InputSource(new java.io.StringReader(xml)), javax.xml.xpath.XPathConstants.STRING);");
        w.line("        return r == null ? null : r.toString();");
        w.line("    } catch (Exception e) {");
        w.line("        return null;");
        w.line("    }");
        w.line("}");
    }
    if all_body.contains("this.jsonbGet(") {
        w.blank();
        w.line("public Object jsonbGet(String jsonb, Object key) {");
        w.line("    try {");
        w.line("        com.fasterxml.jackson.databind.JsonNode node = new com.fasterxml.jackson.databind.ObjectMapper().readValue(jsonb, com.fasterxml.jackson.databind.JsonNode.class);");
        w.line("        if (key instanceof Integer) return node.get((Integer) key);");
        w.line("        return node.get(String.valueOf(key));");
        w.line("    } catch (Exception e) { return null; }");
        w.line("}");
    }
    if all_body.contains("this.jsonbGetText(") {
        w.blank();
        w.line("public String jsonbGetText(String jsonb, Object key) {");
        w.line("    try {");
        w.line("        com.fasterxml.jackson.databind.JsonNode node = new com.fasterxml.jackson.databind.ObjectMapper().readValue(jsonb, com.fasterxml.jackson.databind.JsonNode.class);");
        w.line("        if (key instanceof Integer) return node.get((Integer) key).asText();");
        w.line("        return node.get(String.valueOf(key)).asText();");
        w.line("    } catch (Exception e) { return null; }");
        w.line("}");
    }
    if all_body.contains("this._crc32(") {
        w.blank();
        w.line("private int _crc32(String input) {");
        w.line("    java.util.zip.CRC32 crc = new java.util.zip.CRC32();");
        w.line("    crc.update(input.getBytes());");
        w.line("    return (int) crc.getValue();");
        w.line("}");
    }
    if all_body.contains("_appendList(") {
        w.blank();
        w.line("private <T> java.util.List<T> _appendList(java.util.List<T> list, T element) {");
        w.line("    list.add(element);");
        w.line("    return list;");
        w.line("}");
    }
    if all_body.contains("_parseLocalDate(") {
        w.blank();
        w.line("private static java.time.LocalDate _parseLocalDate(String str, String pattern) {");
        w.line("    String s = str == null ? \"\" : str.trim().split(\" \")[0];");
        w.line("    try {");
        w.line("        if (pattern != null && !pattern.isEmpty()) {");
        w.line(
            "            return java.time.LocalDate.parse(s, java.time.format.DateTimeFormatter.ofPattern(pattern));",
        );
        w.line("        }");
        w.line("        return java.time.LocalDate.parse(s);");
        w.line("    } catch (Exception e) {");
        w.line("        try {");
        w.line("            return java.time.LocalDate.parse(s, java.time.format.DateTimeFormatter.ofPattern(\"[yyyy-MM-dd][yyyyMMdd]\"));");
        w.line("        } catch (Exception e2) {");
        w.line("            return java.time.LocalDate.of(2024, 1, 1);");
        w.line("        }");
        w.line("    }");
        w.line("}");
    }
    if all_body.contains("this.nextval(") {
        w.blank();
        w.line("public Long nextval(String seqName) {");
        w.line(&format!("    return {}.selectNextval(seqName);", mapper_var));
        w.line("}");
        pkg.extra_mapper_methods.push((
            "selectNextval".into(),
            "SELECT nextval(#{seqName,jdbcType=VARCHAR}) AS val".into(),
            "Long".into(),
        ));
    }
    if all_body.contains("this.currval(") {
        w.blank();
        w.line("public Long currval(String seqName) {");
        w.line(&format!("    return {}.selectCurrval(seqName);", mapper_var));
        w.line("}");
        pkg.extra_mapper_methods.push((
            "selectCurrval".into(),
            "SELECT currval(#{seqName,jdbcType=VARCHAR}) AS val".into(),
            "Long".into(),
        ));
    }

    w.pop_indent();
    w.line("}");

    // Import-completeness safety net: any emission path that produced a
    // java.* type without registering its import is caught here.
    w.ensure_imports();

    std::fs::create_dir_all(&svc_dir)?;
    let file_path = svc_dir.join(format!("{}.java", class_name));
    w.write_to_file(&file_path, encoding)?;
    Ok(class_name)
}

/// For a dynamic-SQL extra param that came from a %ROWTYPE field reference
/// (e.g. `v_wm.src_id_col`), return the typed field-access expression so the
/// Mapper call passes the value instead of an undeclared bare name.
/// The dml.sql_text is already parameter-substituted (${srcIdCol}), so match
/// by reverse lookup: extra-param camel name → rowtype var field.
fn dynamic_sql_rowtype_field_arg(
    _sql_text: &str,
    java_name: &str,
    proc: &crate::types::ProcedureInfo,
) -> Option<String> {
    let name_lower = java_name.to_lowercase();
    for (var_lower, fields) in &proc.rowtype_field_types {
        for field in fields.keys() {
            if crate::naming::snake_to_camel(field).to_lowercase() == name_lower {
                let var_camel = crate::naming::snake_to_camel(var_lower);
                let raw = format!(
                    "{}.getOrDefault(\"{}\", {}.get(\"{}\"))",
                    var_camel,
                    crate::naming::snake_to_camel(field),
                    var_camel,
                    field
                );
                return Some(crate::expr::typed_rowtype_field(raw, var_lower, field, proc));
            }
        }
    }
    None
}

pub(crate) fn boxed_to_primitive(t: &str) -> &str {
    match t {
        "Long" => "long",
        "Integer" => "int",
        "Boolean" => "boolean",
        "Double" => "double",
        "Float" => "float",
        _ => t,
    }
}

/// Java type an IN parameter is declared with in the generated service
/// signature. `default null` parameters and parameters referenced by any
/// NULL semantics (`IS [NOT] NULL`, `= / != / <> NULL`, `NVL`/`COALESCE`/
/// `NVL2`/`NANVL` arguments) keep the boxed type — a primitive `long`/`int`
/// cannot represent SQL NULL, and folding `p != NULL` to a constant needs
/// the boxed form to stay honest about the omitted-argument sentinel.
pub(crate) fn in_param_signature_type<'a>(
    p: &'a crate::types::Parameter,
    proc: &crate::types::ProcedureInfo,
) -> &'a str {
    let is_null_default = p.default_value.as_ref().is_some_and(|dv| dv.to_lowercase() == "null");
    if is_null_default || param_in_null_semantics(proc, &p.name) {
        &p.java_type
    } else {
        boxed_to_primitive(&p.java_type)
    }
}

/// True when `proc`'s body uses `param_name` in a NULL-semantics context:
/// `IS [NOT] NULL`, `= NULL` / `!= NULL` / `<> NULL` (either operand order),
/// or as an argument of `NVL`/`NVL2`/`COALESCE`/`NANVL`. A false positive
/// (e.g. a same-named column) only keeps the parameter boxed, which is
/// always safe.
///
/// `proc.sql_text` is empty for parser-produced procedures (ogsql-parser
/// emits `sql_text: ""`), so the authoritative scan walks the serialized
/// body AST; the raw-text regexes remain as a fast path for callers/tests
/// that populate `sql_text` directly.
pub(crate) fn param_in_null_semantics(proc: &crate::types::ProcedureInfo, param_name: &str) -> bool {
    // Fast path: the analyze-time snapshot. `proc.body` is detached while
    // statements are lowered, so callers during expression generation must
    // not depend on re-scanning it.
    if proc.null_semantics_params.contains(&param_name.to_lowercase()) {
        return true;
    }
    if !proc.sql_text.is_empty() {
        let n = regex::escape(param_name);
        let pats = [
            format!(r"(?i)\b{}\s+IS\s+(?:NOT\s+)?NULL\b", n),
            format!(r"(?i)\b{}\s*(?:=|!=|<>)\s*NULL\b", n),
            format!(r"(?i)\bNULL\s*(?:=|!=|<>)\s*{}\b", n),
            format!(r"(?i)\b(?:NVL2?|COALESCE|NANVL)\s*\([^;]*\b{}\b", n),
        ];
        if pats.iter().any(|p| regex::Regex::new(p).is_ok_and(|re| re.is_match(&proc.sql_text))) {
            return true;
        }
    }
    let Some(body) = &proc.body else {
        return false;
    };
    let Ok(v) = serde_json::to_value(body) else {
        return false;
    };
    ast_null_semantics(&v, param_name)
}

/// Recursively scan a serialized AST for NULL-semantics uses of `name`.
fn ast_null_semantics(v: &serde_json::Value, name: &str) -> bool {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            for (k, inner) in map {
                let hit = match k.as_str() {
                    // `{"IsNull":{"expr":<param>,"negated":..}}`
                    "IsNull" => inner.get("expr").is_some_and(|e| json_tree_has_ident(e, name)),
                    // `{"BinaryOp":{"left":..,"op":"!=","right":{"Literal":"Null"}}}`
                    "BinaryOp" => {
                        let op = inner.get("op").and_then(Value::as_str).unwrap_or("");
                        let is_cmp = matches!(op, "=" | "!=" | "<>" | "IS" | "IS NOT");
                        is_cmp
                            && ((inner.get("left").is_some_and(|l| json_tree_has_ident(l, name))
                                && inner.get("right").is_some_and(is_json_null_literal))
                                || (inner.get("right").is_some_and(|r| json_tree_has_ident(r, name))
                                    && inner.get("left").is_some_and(is_json_null_literal)))
                    }
                    // `{"FunctionCall":{"name":["nvl"],"args":[<param>,..]}}`
                    "FunctionCall" => {
                        let fname = inner
                            .get("name")
                            .and_then(Value::as_array)
                            .and_then(|a| a.last())
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_uppercase();
                        matches!(fname.as_str(), "NVL" | "NVL2" | "COALESCE" | "NANVL")
                            && inner
                                .get("args")
                                .and_then(Value::as_array)
                                .is_some_and(|args| args.iter().any(|a| json_tree_has_ident(a, name)))
                    }
                    _ => false,
                };
                if hit {
                    return true;
                }
            }
            map.values().any(|x| ast_null_semantics(x, name))
        }
        Value::Array(a) => a.iter().any(|x| ast_null_semantics(x, name)),
        _ => false,
    }
}

/// True when the JSON subtree contains the identifier `name` as a string
/// value (AST idents serialize as plain strings, e.g. `"PlVariable":["p_x"]`).
fn json_tree_has_ident(v: &serde_json::Value, name: &str) -> bool {
    use serde_json::Value;
    match v {
        Value::String(s) => s.eq_ignore_ascii_case(name),
        Value::Array(a) => a.iter().any(|x| json_tree_has_ident(x, name)),
        Value::Object(o) => o.values().any(|x| json_tree_has_ident(x, name)),
        _ => false,
    }
}

/// `{"Literal":"Null"}` — the parser's NULL literal serialization.
fn is_json_null_literal(v: &serde_json::Value) -> bool {
    matches!(v.get("Literal"), Some(serde_json::Value::String(s)) if s == "Null")
}

fn default_for_type(t: &str) -> &'static str {
    let tl = t.to_lowercase();
    // Issue #124: check collection types BEFORE scalar `contains` checks —
    // "java.util.list<long>" contains "long" and would wrongly yield "0L".
    if tl.contains("list<") {
        return "new java.util.ArrayList<>()";
    }
    // Issue #192: PL/pgSQL variables without an explicit DEFAULT start as
    // NULL, not zero — numeric scalars therefore default to `null`. Primitive
    // types cannot hold null and keep their zero literal (they only occur
    // for synthetic loop counters, which never reach this path). The
    // primitive check must use the original-case type — `tl` is lowercased
    // and would match boxed `Long`/`Double`/`Float` too.
    if tl.contains("long") {
        return if t == "long" { "0L" } else { "null" };
    }
    if tl.contains("integer") || tl == "int" {
        return if t == "int" { "0" } else { "null" };
    }
    if tl.contains("bigdecimal") {
        return "null";
    }
    if tl.contains("double") {
        return if t == "double" { "0.0d" } else { "null" };
    }
    if tl.contains("float") {
        return if t == "float" { "0.0f" } else { "null" };
    }
    if tl.contains("boolean") {
        return if t == "boolean" { "false" } else { "null" };
    }
    if tl.starts_with("map<") {
        return "new HashMap<>()";
    }
    if tl.starts_with("atomicreference") {
        let inner = tl.trim_start_matches("atomicreference<").trim_end_matches('>');
        // Single-source seed classification lives in `ar_seed_literal`
        // (review #129 §3-B); map the literal back to the full initializer.
        return match ar_seed_literal(inner) {
            "new java.util.ArrayList<>()" => "new AtomicReference<>(new java.util.ArrayList<>())",
            "new java.util.HashMap<>()" => "new AtomicReference<>(new java.util.HashMap<>())",
            "1L" => "new AtomicReference<>(1L)",
            "0" => "new AtomicReference<>(0)",
            "java.math.BigDecimal.ZERO" => "new AtomicReference<>(java.math.BigDecimal.ZERO)",
            _ => "new AtomicReference<>(null)",
        };
    }
    "null"
}

/// Single source for `AtomicReference` seed selection (review #129 §3-B).
/// Accepts either the bare inner java type or a full `AtomicReference<...>`
/// type. Compound inners (`List`/`Map`) are checked before scalar substring
/// matches — `List<Long>` contains "long" but must seed an empty list.
pub(crate) fn ar_seed_literal(java_type: &str) -> &'static str {
    let mut t = java_type.trim();
    if let Some(inner) = t
        .strip_prefix("AtomicReference<")
        .or_else(|| t.strip_prefix("atomicreference<"))
        .and_then(|s| s.strip_suffix('>'))
    {
        t = inner.trim();
    }
    let il = t.to_lowercase();
    if il.contains("list<") || il.contains("java.util.list") {
        "new java.util.ArrayList<>()"
    } else if il.starts_with("map<") || il.contains("map<string") {
        "new java.util.HashMap<>()"
    } else if il.contains("long") {
        "1L"
    } else if il == "int" || il == "integer" || il.contains("java.lang.integer") {
        "0"
    } else if il.contains("bigdecimal") {
        "java.math.BigDecimal.ZERO"
    } else {
        // Review #129 B2/B4: String seeds must stay `null` — `""` flips
        // `IS NULL` branches and feeds "" into mapper slots typed Long/etc.
        // (baseline behavior: unassigned String OUT/local = NULL).
        "null"
    }
}

/// Emit `AtomicReference<T> name = new AtomicReference<>(seed);` using the
/// shared seed classifier — used by service/test/itest generators.
pub(crate) fn atomic_ref_decl(java_type: &str, var_name: &str) -> String {
    format!("AtomicReference<{}> {} = new AtomicReference<>({});", java_type, var_name, ar_seed_literal(java_type))
}

/// Review #129 B3: record-typed (Map) test/itest fixtures must be populated —
/// an empty HashMap makes every `getOrDefault(...)` fall through to `null`
/// and breaks generated assertions. Emits a double-brace HashMap literal
/// with both camelCase and snake_case keys (record reads use
/// `getOrDefault("camel", get("snake"))`).
pub(crate) fn populated_record_fixture(fields: &[(String, String)]) -> String {
    let mut body = String::new();
    for (fname, ftype) in fields {
        let camel = crate::naming::snake_to_camel(fname);
        let v = record_field_seed(ftype);
        body.push_str(&format!("put(\"{}\", {}); ", camel, v));
        // Emit the raw (snake_case) key too when it differs — field reads
        // fall back across both spellings.
        if fname != &camel {
            body.push_str(&format!("put(\"{}\", {}); ", fname, v));
        }
    }
    // Double-brace init: outer {} = anonymous class body, inner {} = instance
    // initializer block. Single braces would be a compile error (bare
    // statements are not class members).
    format!("new java.util.HashMap<String, Object>() {{{{ {} }}}}", body)
}

fn record_field_seed(java_type: &str) -> &'static str {
    let tl = java_type.to_lowercase();
    // List must precede scalar substring checks — "java.util.List<Long>"
    // contains "long" but seeds an empty list, not 1L.
    if tl.contains("list<") || tl.contains("java.util.list") {
        "new java.util.ArrayList<>()"
    } else if tl.contains("long") {
        "1L"
    } else if tl.contains("biginteger") {
        // Review #129 S6: check before the `int` substring — "biginteger"
        // contains "int" and would otherwise seed `1`.
        "java.math.BigInteger.ONE"
    } else if tl.contains("int") || tl.contains("integer") {
        "1"
    } else if tl.contains("bigdecimal") {
        "java.math.BigDecimal.ONE"
    } else if tl.contains("double") || tl.contains("float") {
        "1.0d"
    } else if tl.contains("boolean") {
        "true"
    } else if tl.contains("timestamp") {
        "java.sql.Timestamp.valueOf(\"2024-01-01 00:00:00\")"
    } else if tl.contains("date") {
        "java.sql.Date.valueOf(\"2024-01-01\")"
    } else if tl.contains("string") {
        "\"test\""
    } else {
        "null"
    }
}

/// Issue #144 batch1a：块内声明被兄弟块/EXCEPTION 分支引用 → "找不到符号"。
///
/// PL/SQL 的声明段本就是方法级；生成的 Java 把声明织进了 try/if 子块，
/// PL/SQL 的兄弟 BEGIN 块转成兄弟 try 后引用失效。对「无依赖 rhs」的声明
/// （new ... / null / 字面量）做作用域分析：存在块外引用时提升到方法体首层。
/// 字符级花括号配平（跳过字符串字面量）。Python `_hoist_cross_block_lines` 对偶。
fn hoist_cross_block_lines(lines: &mut Vec<String>) {
    static DECL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RHS_SAFE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let decl_re = DECL_RE.get_or_init(|| {
        regex::Regex::new(
            r"^(\s*)((?:AtomicReference|java\.util\.concurrent\.atomic\.AtomicReference|Map|HashMap|List|ArrayList|String|StringBuilder|Long|Integer|Double|BigDecimal|java\.math\.BigDecimal|java\.sql\.(?:Date|Timestamp)|int|long|double|boolean|Boolean|Object)(?:<[^;=]*>)?)\s+(\w+)\s*=\s*(.+);\s*$",
        )
        .unwrap()
    });
    let rhs_safe_re = RHS_SAFE_RE.get_or_init(|| {
        regex::Regex::new(
            r#"^(new\s+[\w.]+(?:<[^;(]*>)?\s*\((?:[^()]|\([^()]*\))*\)|null|BigDecimal\.ZERO|java\.math\.BigDecimal\.ZERO|[\-\d.]+[LdDfF]?|"(?:[^"\\]|\\.)*"|true|false)\s*(?:\.\w+\(\))*$"#,
        )
        .unwrap()
    });

    // 单行的净花括号增量（跳过双引号字符串，\ 转义下一字符）——与
    // service.rs 其它深度扫描同一口径。
    fn brace_delta(line: &str) -> i32 {
        let mut d = 0i32;
        let mut in_str = false;
        let mut esc = false;
        for ch in line.chars() {
            if esc {
                esc = false;
                continue;
            }
            if ch == '\\' {
                esc = true;
                continue;
            }
            if ch == '"' {
                in_str = !in_str;
                continue;
            }
            if in_str {
                continue;
            }
            if ch == '{' {
                d += 1;
            } else if ch == '}' {
                d -= 1;
            }
        }
        d
    }

    let n = lines.len();
    if n == 0 {
        return;
    }

    // ── 1) 每行起止深度（跳过字符串） ──
    let mut depths = vec![0i32; n + 1];
    let mut d = 0i32;
    for (i, ln) in lines.iter().enumerate() {
        depths[i] = d;
        d += brace_delta(ln);
    }
    depths[n] = d;

    // ── 2) 识别「无依赖 rhs」声明行 ──
    // (idx, var, rhs, decl_block_depth)
    let mut decls: Vec<(usize, String, String, i32)> = Vec::new();
    for (i, ln) in lines.iter().enumerate() {
        let s = ln.trim();
        if s.is_empty() || s.starts_with("//") || s.starts_with("for (") || s.starts_with("for(") {
            continue;
        }
        let Some(m) = decl_re.captures(ln) else { continue };
        let rhs = m.get(4).unwrap().as_str().trim();
        if !rhs_safe_re.is_match(rhs) {
            continue;
        }
        decls.push((i, m.get(3).unwrap().as_str().to_string(), rhs.to_string(), depths[i]));
    }
    if decls.is_empty() {
        return;
    }

    // ── 3) 找「块外引用」的声明 ──
    // var -> (decl_idx, decl_type, rhs)
    let mut to_hoist: std::collections::HashMap<String, (usize, String, String)> = std::collections::HashMap::new();
    for (idx, var, rhs, block_depth) in &decls {
        let var_re = regex::Regex::new(&format!(r"\b{}\b", regex::escape(var))).unwrap();
        let mut opened_after_decl = *block_depth;
        for j in (*idx + 1)..n {
            let s = lines[j].trim();
            if !s.is_empty() && !s.starts_with("//") && var_re.is_match(s) {
                // 当前深度已低于声明块深度 → 块外引用
                if depths[j] <= opened_after_decl {
                    let decl_type = decl_re
                        .captures(&lines[*idx])
                        .and_then(|m| m.get(2).map(|g| g.as_str().to_string()))
                        .unwrap_or_default();
                    to_hoist.insert(var.clone(), (*idx, decl_type, rhs.clone()));
                    break;
                }
            }
            opened_after_decl += brace_delta(&lines[j]);
        }
    }
    if to_hoist.is_empty() {
        return;
    }

    // ── 4) 提升到方法体首层：第一个语句行之前 ──
    let first_stmt = lines
        .iter()
        .position(|ln| {
            let s = ln.trim();
            !s.is_empty() && !s.starts_with("//")
        })
        .unwrap_or(0);
    let base_indent = {
        let l = &lines[first_stmt];
        let stripped = l.trim_start();
        l[..l.len() - stripped.len()].to_string()
    };

    let mut order: Vec<(&String, &(usize, String, String))> = to_hoist.iter().collect();
    order.sort_by_key(|(_, t)| t.0);
    let hoist_lines: Vec<String> = order
        .iter()
        .map(|(var, (_, decl_type, rhs))| format!("{}{} {} = {};", base_indent, decl_type, var, rhs))
        .collect();
    // 从原位置移除（倒序删除避免索引位移）
    let mut remove_idx: Vec<usize> = to_hoist.values().map(|t| t.0).collect();
    remove_idx.sort_unstable_by(|a, b| b.cmp(a));
    remove_idx.dedup();
    for idx in remove_idx {
        lines.remove(idx);
    }
    let insert_at = first_stmt.min(lines.len());
    for (off, hl) in hoist_lines.into_iter().enumerate() {
        lines.insert(insert_at + off, hl);
    }
}

/// JLS unreachable-statement guard: statements after an unconditional
/// `return`/`throw` in the same block are compile errors. PL/pgSQL GOTO
/// emulation keeps such trailing code, so wrap the jump in `if (true) {}`
/// which per JLS 14.21 does NOT propagate unreachability.
fn dead_code_guard(lines: &mut [String]) {
    let mut depth: i64 = 0;
    let mut depths: Vec<i64> = Vec::with_capacity(lines.len());
    for l in lines.iter() {
        depths.push(depth);
        depth += l.matches('{').count() as i64 - l.matches('}').count() as i64;
    }
    for i in 0..lines.len() {
        let t = lines[i].trim();
        if !((t.starts_with("return") && t.ends_with(';')) || t.starts_with("throw ")) {
            continue;
        }
        let d = depths[i];
        let mut has_follow = false;
        let mut j = i + 1;
        while j < lines.len() {
            if depths[j] < d {
                break;
            }
            let tj = lines[j].trim();
            if depths[j] == d {
                if tj.starts_with('}') {
                    break;
                }
                if !tj.is_empty() && !tj.starts_with("//") {
                    has_follow = true;
                    break;
                }
            }
            j += 1;
        }
        if has_follow {
            let indent = lines[i].len() - lines[i].trim_start().len();
            let pad = " ".repeat(indent);
            lines[i] = format!("{}if (true) {{ {} }}", pad, t);
        }
    }
}

pub(crate) fn coerce_default_value(
    java_type: &str,
    default_val: &str,
    proc: Option<&crate::types::ProcedureInfo>,
) -> String {
    let trimmed = default_val.trim();
    let tl = java_type.to_lowercase();
    // Issue #192 round 2: an explicit NULL default initialises every type
    // to Java null — downstream coercers (Long/Integer arms, coerce_for_type)
    // would otherwise fold the literal "null" back to a zero value.
    if trimmed.eq_ignore_ascii_case("null") {
        return "null".to_string();
    }
    if tl.contains("byte[") || tl.contains("byte []") {
        // `byte[] x = 0` / `= /* TOBEFIX */ 0` do not compile — empty_blob()
        // and friends degrade to an empty array (or null) instead.
        if trimmed == "null" {
            return "null".to_string();
        }
        if trimmed.starts_with('"') {
            return format!("{}.getBytes(java.nio.charset.StandardCharsets.UTF_8)", trimmed);
        }
        if trimmed.chars().all(|c| c.is_ascii_digit()) || trimmed.contains("TOBEFIX") || trimmed.is_empty() {
            return "new byte[0]".to_string();
        }
        // Complex exprs (vars, calls) pass through — assume already byte[].
        return default_val.to_string();
    }
    if tl.contains("list") || tl.contains("array") {
        if trimmed.starts_with('"') {
            return "new java.util.ArrayList<>()".to_string();
        }
        return default_val.to_string();
    }
    if tl.contains("bigdecimal") {
        if trimmed == "0" {
            return "java.math.BigDecimal.ZERO".to_string();
        }
        if trimmed == "1" {
            return "java.math.BigDecimal.ONE".to_string();
        }
        // Issue #192 round 2: explicit NULL (and Oracle empty-string `''`,
        // which IS NULL under Oracle compatibility) must initialise to
        // Java null, not BigDecimal.ZERO — only the literal ZERO/ONE
        // spellings above keep the zero default.
        if trimmed.eq_ignore_ascii_case("null") {
            return "null".to_string();
        }
        if trimmed == "\"\"" || trimmed == "''" {
            return "null".to_string();
        }
        if trimmed == "java.math.bigdecimal.zero" {
            return "java.math.BigDecimal.ZERO".to_string();
        }
        if trimmed == "java.math.bigdecimal.one" {
            return "java.math.BigDecimal.ONE".to_string();
        }
        if trimmed.parse::<i64>().is_ok() {
            return format!("java.math.BigDecimal.valueOf({})", crate::expr::java_int_lit(trimmed));
        }
        if trimmed.parse::<f64>().is_ok() {
            return format!("new java.math.BigDecimal(\"{}\")", trimmed);
        }
        if trimmed.starts_with("(") && trimmed.ends_with(")") {
            let inner = &trimmed[1..trimmed.len() - 1];
            if inner.parse::<i64>().is_ok() || inner.parse::<f64>().is_ok() {
                return format!("java.math.BigDecimal.valueOf({})", crate::expr::java_int_lit(inner));
            }
        }
        if trimmed.starts_with('"') {
            return format!("new java.math.BigDecimal({})", trimmed);
        }
        // Complex exprs (vars, calls) — `BigDecimal v = pLongParam` does not
        // compile; delegate to the coercion matrix (valueOf(long) etc.).
        if let Some(p) = proc {
            if trimmed.chars().any(|c| c.is_ascii_alphabetic() || c == '_') || trimmed.contains('(') {
                return crate::expr::coerce_for_type(default_val, Some(java_type), p);
            }
        }
        return default_val.to_string();
    }
    if tl.contains("string") && trimmed.parse::<i64>().is_ok() {
        return format!("\"{}\"", trimmed);
    }
    if tl.contains("timestamp") {
        if trimmed == "\"\"" || trimmed == "''" || trimmed.is_empty() {
            return "null".to_string();
        }
        if let Some(s) = crate::expr::simplify_ts_expr(trimmed) {
            return s;
        }
    }
    if (tl.contains("java.sql.date") || tl.ends_with("date"))
        && (trimmed == "\"\"" || trimmed == "''" || trimmed.is_empty())
    {
        return "null".to_string();
    }
    if tl.contains("long") {
        // Oracle empty string is NULL; an absent default keeps the zero
        // literal (issue #192 round 2).
        if trimmed == "\"\"" || trimmed == "''" {
            return "null".to_string();
        }
        if trimmed.is_empty() {
            return "0L".to_string();
        }
        if trimmed.parse::<i64>().is_ok() && !trimmed.ends_with('l') && !trimmed.ends_with('L') {
            return format!("{}L", trimmed);
        }
    }
    if tl.contains("integer") || tl == "int" {
        if trimmed == "\"\"" || trimmed == "''" {
            return "null".to_string();
        }
        if trimmed.is_empty() {
            return "0".to_string();
        }
    }
    if tl.contains("double")
        && trimmed.parse::<f64>().is_ok()
        && !trimmed.ends_with('d')
        && !trimmed.ends_with('D')
        && !trimmed.contains('.')
    {
        return format!("{}d", trimmed);
    }
    if tl.contains("float") && trimmed.parse::<f64>().is_ok() && !trimmed.ends_with('f') && !trimmed.ends_with('F') {
        return format!("{}f", trimmed);
    }
    // Complex exprs (vars, calls, arithmetic, quoted numerics) need the full
    // type-directed coercion matrix — the literal branches above only cover
    // constants.
    if let Some(p) = proc {
        if trimmed.contains('(')
            || trimmed.starts_with('"')
            || trimmed.chars().any(|c| c.is_ascii_alphabetic() || c == '_')
        {
            return crate::expr::coerce_for_type(default_val, Some(java_type), p);
        }
    }
    default_val.to_string()
}

/// Convert a SQL custom type name to a Java class name for inner static classes.
/// Strips "t_" or "type_" prefix, then applies PascalCase.
fn custom_type_classname(sql_type_name: &str) -> String {
    let name = sql_type_name.to_lowercase();
    let stripped = if name.starts_with("t_") {
        &sql_type_name[2..]
    } else if name.starts_with("type_") {
        &sql_type_name[5..]
    } else {
        sql_type_name
    };
    snake_to_pascal(stripped)
}

/// Format a SQL CommentBlock as a Java comment line.
fn format_comment_for_java(comment: &crate::types::CommentBlock) -> String {
    let text = comment.text.trim();
    let stripped = if let Some(dashes) = text.strip_prefix("--") {
        dashes.trim().to_string()
    } else if text.starts_with("/*") && text.ends_with("*/") {
        let inner = text[2..text.len() - 2].trim();
        inner.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
    } else {
        text.to_string()
    };
    if stripped.is_empty() {
        String::new()
    } else {
        format!("// {}", stripped)
    }
}

pub(crate) fn should_stub_procedure(proc: &crate::types::ProcedureInfo, _object_pkg_var_names: &[String]) -> bool {
    if proc.is_function
        && (proc.return_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("trigger"))
            || proc.sql_text.to_ascii_lowercase().contains("returns trigger")
            || proc.java_logic_lines.iter().any(|line| line.trim() == "return new;"))
    {
        return true;
    }
    let lines = &proc.java_logic_lines;

    let has_goto = lines.iter().any(|l| l.trim().starts_with("// GOTO "));
    if has_goto {
        return true;
    }

    // Query-form PERFORM (`PERFORM 1 FROM t WHERE ...`) lowers to a comment
    // only — the query never runs and FOUND is never set, so downstream
    // `IF NOT FOUND` branches take the wrong path. Stub rather than emit
    // silently-wrong control flow.
    let has_unresolved_perform = lines.iter().any(|l| l.trim().starts_with("// PERFORM"));
    if has_unresolved_perform {
        return true;
    }

    let broken_java = lines.iter().any(|l| {
        let t = l.trim();
        t.contains("null ^ ")
            || t.contains("null > null")
            || t.contains("null < null")
            || t.contains("if (1)")
            || t.contains("if (2)")
            || t.contains("if (3)")
            || t.contains("Objects.equals(null,")
            || t.contains("((Object)")
            || t.contains("(Object[])")
            || t.contains("Math.pow(null,")
            || t.contains("/* ENCODE */")
            || (t.contains(".set((-")
                && t[t.find(".set((-").unwrap() + 7..].chars().next().is_some_and(|c| !c.is_ascii_digit()))
            || t.contains("Math.abs(") && t.contains(".compareTo(")
            || t.contains(".longValue() / 0")
            || t.contains("Timestamp(System.currentTimeMillis()) - ")
            || t.contains("((Long) ") && t.contains(".get(")
    });
    if broken_java {
        return true;
    }

    let broken_defaults = proc
        .local_var_defaults
        .values()
        .any(|v| v.contains("((Object)") || v.contains(">>") || v.contains("-> ") || v.contains("(Object[])"));
    if broken_defaults {
        return true;
    }

    let has_dynamic_sql = lines.iter().any(|l| {
        let t = l.trim();
        t.contains("execute immediate") || t.contains("EXECUTE IMMEDIATE")
    });
    has_dynamic_sql
}

/// Effective Java return type of the generated service method — shared by
/// `build_service_method` and the unit-test oracle guard (#153 r4-B) so the
/// test side sees the same `return null` fallback decision the writer uses.
pub(crate) fn effective_return_type(proc: &crate::types::ProcedureInfo) -> String {
    let mut ret_type = if proc.is_function {
        match &proc.return_type {
            Some(rt) => {
                if rt.chars().next().is_some_and(|c| c.is_uppercase()) || rt.contains('.') {
                    rt.clone()
                } else if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, rt)
                    .or_else(|| crate::extract::find_custom_type(&proc.custom_types, rt.to_lowercase().as_str()))
                {
                    // 自定义集合/记录返回类型与局部变量类型约定一致
                    // （analyze.rs 对偶）：record→Map、collection→List<elem>、
                    // 无 elem 集合→List<Object>。否则 varchar_table 返回被
                    // body-heuristic 提升为 Map，与 `item_table varchar_table`
                    // （List<Object>）赋值不兼容。
                    if ct.is_record {
                        "Map<String, Object>".to_string()
                    } else if let Some(elem) = &ct.elem_java_type {
                        format!("java.util.List<{}>", elem)
                    } else {
                        "java.util.List<Object>".to_string()
                    }
                } else {
                    sql_type_to_java(rt).map(|s| s.to_string()).unwrap_or_else(|| "Object".to_string())
                }
            }
            None => "Object".to_string(),
        }
    } else {
        let has_refcursor = proc.parameters.iter().any(|p| p.is_out() && p.is_refcursor());
        if has_refcursor {
            "List<Map<String, Object>>".to_string()
        } else {
            "void".to_string()
        }
    };

    if ret_type == "Object" {
        let logic_text = proc.java_logic_lines.join(" ");
        let method_var_patterns = [".put(", ".getOrDefault(", ".get(\""];
        if method_var_patterns.iter().any(|p| logic_text.contains(p)) {
            ret_type = "Map<String, Object>".to_string();
        }
    }

    if proc.java_logic_lines.iter().any(|line| line.contains("_returnResults.add(")) {
        ret_type = "List<Object>".to_string();
    }
    ret_type
}

// ── Issue #159: transaction segmentation ──

#[derive(Default)]
pub(crate) struct TxSegStats {
    pub segmented_commits: usize,
    pub unsegmented_commits: usize,
    /// `private static class __TxState_*` source lines to emit at class level.
    pub state_classes: Vec<String>,
    /// True when at least one `executeWithoutResult` wrap was emitted — the
    /// method-level `@Transactional` must then be suppressed or the outer
    /// transaction would swallow the segment commits.
    pub used_template: bool,
}

/// Blank string/char literals and `//` comments, preserving byte length.
fn mask_java_line(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                out[i] = b' ';
                i += 1;
                while i < b.len() {
                    out[i] = b' ';
                    if b[i] == b'\\' {
                        i += 1;
                        if i < b.len() {
                            out[i] = b' ';
                        }
                    } else if b[i] == q {
                        // Consume the closing quote — otherwise the outer loop
                        // re-reads it as an opening quote and blanks the rest
                        // of the line (including structural braces).
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() {
                    out[i] = b' ';
                    i += 1;
                }
                break;
            }
            _ => i += 1,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Split `s` at the first `;` at bracket depth 0 outside string/char literals.
/// Returns (before, after) — `after` excludes the `;` itself.
fn split_trailing_stmt(s: &str) -> (&str, &str) {
    let b = s.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        break;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b';' if depth == 0 => return (&s[..i], &s[i + 1..]),
            _ => {}
        }
        i += 1;
    }
    (s, "")
}

fn net_brace_delta(masked_line: &str) -> i32 {
    let mut d = 0i32;
    for ch in masked_line.chars() {
        if ch == '{' {
            d += 1;
        } else if ch == '}' {
            d -= 1;
        }
    }
    d
}

/// Issue #159: honor source-level `COMMIT;` boundaries.
///
/// `segment` mode splits the method body at top-level COMMIT lines into
/// `transactionTemplate.executeWithoutResult(txStatus -> { ... })` segments;
/// commits nested inside blocks mark their enclosing top-level statement as
/// an unsegmented boundary (`[TRANSACTION_BOUNDARY: unsegmented]`).
/// `single` mode marks every commit unsegmented (transaction granularity
/// degrades to one tx per method — declared in the report).
///
/// Locals/params referenced inside segment lambdas are promoted to a
/// per-method `__TxState_*` holder so Java's effectively-final capture rule
/// holds; `return` inside a segment lowers to `__st.txDone`/`__st.txRet`
/// flags with an early method return after each segment.
pub(crate) fn segment_transaction_commits(
    body_lines: &mut Vec<String>,
    proc: &crate::types::ProcedureInfo,
    method_name: &str,
    ret_type: &str,
    tx_mode: &str,
) -> TxSegStats {
    let mut stats = TxSegStats::default();
    let commit_idx: Vec<usize> =
        body_lines.iter().enumerate().filter(|(_, l)| l.contains("// COMMIT;")).map(|(i, _)| i).collect();
    if commit_idx.is_empty() {
        return stats;
    }
    if tx_mode != "segment" {
        for &i in &commit_idx {
            body_lines[i] = "// [TRANSACTION_BOUNDARY: unsegmented] COMMIT;".to_string();
        }
        stats.unsegmented_commits = commit_idx.len();
        return stats;
    }

    let n = body_lines.len();
    let masked: Vec<String> = body_lines.iter().map(|l| mask_java_line(l)).collect();
    let mut depth_before = vec![0i32; n];
    let mut d = 0i32;
    for i in 0..n {
        depth_before[i] = d;
        d += net_brace_delta(&masked[i]);
    }

    // Segmentable commits:
    //  - depth-0 `// COMMIT;` lines split the body into sequential segments;
    //  - nested commits wrap their whole enclosing top-level statement
    //    (if/else chain, try/catch/finally, loop, switch, plain block) in a
    //    nested executeWithoutResult — "嵌套块以块边界为段".
    let mut top_commits: Vec<usize> = Vec::new();
    let mut nested_commits: Vec<usize> = Vec::new();
    for &c in &commit_idx {
        if depth_before[c] == 0 {
            top_commits.push(c);
        } else {
            nested_commits.push(c);
        }
    }

    // Brace matching + innermost opener per line (for nested-unit resolution).
    let mut open_stack: Vec<usize> = Vec::new();
    let mut close_of: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    let mut open_of_close: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    let mut top_at = vec![usize::MAX; n];
    for i in 0..n {
        top_at[i] = open_stack.last().copied().unwrap_or(usize::MAX);
        for ch in masked[i].chars() {
            if ch == '{' {
                open_stack.push(i);
            } else if ch == '}' {
                if let Some(o) = open_stack.pop() {
                    close_of.insert(o, i);
                    open_of_close.insert(i, o);
                }
            }
        }
    }
    // Resolve an opener line to its full statement (s, e): walk up
    // `} else|catch|finally {` clause continuations to the head, then extend
    // e through sibling clauses.
    let resolve_stmt = |opener: usize| -> Option<(usize, usize)> {
        if opener == usize::MAX {
            return None;
        }
        let mut s = opener;
        loop {
            let t = masked[s].trim_start();
            if !(t.starts_with('}')
                && t.contains('{')
                && (t.contains("else") || t.contains("catch") || t.contains("finally")))
            {
                break;
            }
            s = *open_of_close.get(&s)?;
        }
        let mut e = *close_of.get(&s)?;
        loop {
            let t = masked[e].trim_start();
            if t.starts_with('}')
                && t.contains('{')
                && (t.contains("else") || t.contains("catch") || t.contains("finally"))
            {
                e = *close_of.get(&e)?;
            } else {
                break;
            }
        }
        Some((s, e))
    };

    // Innermost enclosing statement per nested commit → segment units.
    // Units may nest (an `if` inside the proc-level try); emission handles
    // nesting. `break`/`continue` inside a unit would rebind across the
    // lambda boundary → those commits stay unsegmented.
    let mut units: Vec<(usize, usize)> = Vec::new();
    let mut unit_ok_commits: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for &c in &nested_commits {
        let Some((s, e)) = resolve_stmt(top_at[c]) else { continue };
        // Structural validation: a wrappable unit must be brace-balanced and
        // return to the depth it started at. Ranges that cut through a
        // try/catch or if/else boundary are rejected → unsegmented marker.
        {
            let base = depth_before[s];
            let mut d = base;
            let mut min_d = base;
            let mut ok = s <= e && e < n;
            if ok {
                for line in &masked[s..=e] {
                    d += net_brace_delta(line);
                    min_d = min_d.min(d);
                }
                let end_depth = if e + 1 < n { depth_before[e + 1] } else { 0 };
                ok = d == base && min_d >= base && end_depth == base;
            }
            if !ok {
                continue;
            }
        }
        let text: String = masked[s..=e].join("\n");
        static LOOP_CTL_RE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"\b(?:break|continue)\b").unwrap());
        if LOOP_CTL_RE.is_match(&text) {
            continue; // unsegmented — marker emitted by generic path
        }
        unit_ok_commits.insert(c);
        if !units.contains(&(s, e)) {
            units.push((s, e));
        }
    }
    units.sort();

    if std::env::var("FLUXGAUSS_DEBUG_TX").is_ok() {
        eprintln!("TXDBG\t{}\tunits={:?}\ttop={:?}\tnested={:?}", proc.name, units, top_commits, nested_commits);
        for (i, (raw, m)) in body_lines.iter().zip(masked.iter()).enumerate() {
            eprintln!("TXDBG\t{}\t{}\td{}\t{}\t|{}", proc.name, i, depth_before[i], net_brace_delta(m), raw);
        }
    }

    stats.segmented_commits = top_commits.len() + unit_ok_commits.len();
    stats.unsegmented_commits = commit_idx.len() - stats.segmented_commits;
    stats.used_template = !top_commits.is_empty() || !units.is_empty();

    // ── Chunk ranges between top-level commits ──
    let mut chunks: Vec<(usize, usize)> = Vec::new();
    let mut prev = 0usize;
    for &c in &top_commits {
        if c > prev {
            chunks.push((prev, c - 1));
        }
        prev = c + 1;
    }
    if prev < n {
        chunks.push((prev, n - 1));
    }

    // ── Collect known names/types for __st promotion ──
    let mut name_types: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for p in &proc.parameters {
        // OUT params lower to AtomicReference in the method signature — the
        // state field must match so `.get()/.set()` and pass-through calls
        // type-check.
        let ty = if p.is_out() && !p.is_refcursor() {
            format!("AtomicReference<{}>", p.java_type)
        } else {
            p.java_type.clone()
        };
        name_types.insert(snake_to_camel(&p.name), ty);
    }
    for (k, v) in &proc.local_vars {
        name_types.insert(snake_to_camel(k), v.clone());
    }
    for (k, v) in &proc.out_local_vars {
        name_types.insert(snake_to_camel(k), format!("AtomicReference<{}>", v));
    }
    // Synthesized depth-0 declarations.
    static DECL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^\s*(?:public\s+|private\s+|protected\s+)?([A-Za-z_][\w.<>\[\], ?]*?)\s+([A-Za-z_]\w*)\s*(?:=[^=]|;)",
        )
        .unwrap()
    });
    // decl line index -> (type, name); name -> decl line index.
    // No depth restriction: the proc-level `try {` wrapper pushes real
    // declarations to depth ≥ 1, and any name captured by a segment lambda
    // must be promotable regardless of where it was declared.
    let mut decl_of: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, l) in masked.iter().enumerate() {
        let t = l.trim_start();
        if t.starts_with("//") || t.starts_with("@") {
            continue;
        }
        if let Some(c) = DECL_RE.captures(l) {
            let ty = c[1].trim().to_string();
            let nm = c[2].to_string();
            // Control-flow keywords (`break mainLoop;`, `return foo;`,
            // `continue;`) match the `type name;` shape but are not
            // declarations — treating them as such poisons decl_of and can
            // drop the statement entirely (issue #176).
            const CONTROL_WORDS: &[&str] = &[
                "break",
                "continue",
                "return",
                "throw",
                "goto",
                "case",
                "else",
                "do",
                "while",
                "for",
                "if",
                "switch",
                "try",
                "catch",
                "finally",
                "new",
                "synchronized",
                "assert",
                "yield",
            ];
            let is_control = CONTROL_WORDS.contains(&ty.to_lowercase().as_str());
            if !is_control && !ty.is_empty() && !ty.contains('(') && !name_types.contains_key(&nm) {
                name_types.insert(nm.clone(), ty);
            }
            if !is_control {
                decl_of.entry(nm).or_insert(i);
            }
        }
    }

    // Names referenced inside segment chunks (all of them, since chunks cover
    // the whole body between commits) — promote every known name that appears
    // in chunk text. Params are effectively-final unless reassigned; locals
    // almost always are not, so promote uniformly for correctness.
    let chunk_text: String =
        chunks.iter().flat_map(|&(s, e)| masked[s..=e].iter()).cloned().collect::<Vec<_>>().join("\n");
    let mut promoted: Vec<String> = Vec::new();
    for name in name_types.keys() {
        let re = regex::Regex::new(&format!(r"\b{}\b", regex::escape(name))).unwrap();
        if re.is_match(&chunk_text) {
            promoted.push(name.clone());
        }
    }
    promoted.sort();

    // Names declared as for-loop vars inside chunks must not be promoted
    // (they are lambda-local). Detect `for (... name :=` / `for (... name :`.
    let mut loop_local: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        static FOR_DECL_RE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"for\s*\([^)]*?\b([A-Za-z_]\w*)\s*[:=]").unwrap());
        for &(s, e) in &chunks {
            for line in &masked[s..=e] {
                for c in FOR_DECL_RE.captures_iter(line) {
                    loop_local.insert(c[1].to_string());
                }
            }
        }
    }
    promoted.retain(|n| !loop_local.contains(n));

    // Goto-rewrite labels (`name:` at line start) share the identifier
    // namespace textually — promoting them would emit `__st.name:` which is
    // not a legal Java label.
    {
        static LABEL_RE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"^\s*([A-Za-z_]\w*)\s*:").unwrap());
        for line in &masked {
            if let Some(c) = LABEL_RE.captures(line) {
                promoted.retain(|n| n != &c[1]);
            }
        }
    }

    // Snapshot AFTER the loop-local/label retains — a stale set would keep
    // dropped names in `promoted_decl_lines` and let xform's decl path
    // silently discard their lines (issue #176).
    let promoted_set: std::collections::HashSet<String> = promoted.iter().cloned().collect();

    // ── Return lowering inside segments ──
    // Any `return`/`return expr;` inside a chunk is rewritten to flags.
    // The final fallback return (last non-empty line of the body) stays as
    // the method epilogue outside the lambdas.
    let last_code = (0..n).rev().find(|&i| !masked[i].trim().is_empty());
    let epilogue_idx = last_code.filter(|&i| {
        let t = masked[i].trim_start();
        t.starts_with("return ") || t.starts_with("return;")
    });
    // Non-void methods must keep a real epilogue return — without one the
    // lowered flags would leave the method without a return statement.
    if ret_type != "void" && epilogue_idx.is_none() {
        for &c in &commit_idx {
            body_lines[c] = "// [TRANSACTION_BOUNDARY: unsegmented] COMMIT;".to_string();
        }
        stats.segmented_commits = 0;
        stats.unsegmented_commits = commit_idx.len();
        stats.used_template = false;
        return stats;
    }

    // Depth-0 declaration lines of promoted names are rewritten to field
    // assignments (`__st.v = init;`) rather than `Type __st.v = init;`.
    let promoted_decl_lines: std::collections::HashSet<usize> =
        decl_of.iter().filter(|(nm, _)| promoted_set.contains(*nm)).map(|(_, &i)| i).collect();

    // Build per-name promotion regexes once.
    let promote_res: Vec<regex::Regex> =
        promoted.iter().map(|n| regex::Regex::new(&format!(r"\b{}\b", regex::escape(n))).unwrap()).collect();

    // The closure above cannot express "__st.<name>" per-name; use indexed
    // replacement instead.
    let promote_line = |line: &str| -> String {
        let mut l = line.to_string();
        for (idx, name) in promoted.iter().enumerate() {
            let _ = idx;
            let re = &promote_res[idx];
            l = re.replace_all(&l, format!("__st.{}", name)).to_string();
        }
        l
    };
    let _ = promote_line;

    // Return lowering: rewrite `return[ expr];` (not the epilogue) inside
    // chunk lines to flag sets.
    let lower_return = |line: &str| -> Option<String> {
        let t = line.trim_start();
        if !(t.starts_with("return ") || t.starts_with("return;")) {
            return None;
        }
        let indent_len = line.len() - t.len();
        let indent = &line[..indent_len];
        // Split off any trailing `//` comment.
        let (code, comment) = match t.find("//") {
            Some(p) => (&t[..p], &t[p..]),
            None => (t, ""),
        };
        let code = code.trim_end();
        if code == "return;" {
            Some(format!("{}{{ __st.txDone = true; return; }}{}", indent, comment))
        } else if let Some(semi) = code.find(';') {
            let expr = code["return ".len()..semi].trim();
            Some(format!("{}{{ __st.txRet = {}; __st.txDone = true; return; }}{}", indent, expr, comment))
        } else {
            None
        }
    };

    // ── Emit ──
    // Issue #176: keep the pre-segmentation body so the post-emit
    // boundedness check below can fail closed to a single transaction.
    let orig_body_lines = body_lines.clone();
    let mut out: Vec<String> = Vec::with_capacity(n + 64);
    let mut i = 0usize;
    let mut in_segment = false;
    let mut seg_level = 0usize; // nesting depth of the open top-level segment lambda
    let mut epilogue_line: Option<String> = None;
    let _ = &chunks;

    let state_class_name = format!("__TxState_{}", method_name);
    let ret_guard = |indent: &str| -> String {
        if ret_type == "void" {
            format!("{}if (__st.txDone) {{ return; }}", indent)
        } else {
            let cast = match ret_type {
                "int" => "((Number) __st.txRet).intValue()".to_string(),
                "long" => "((Number) __st.txRet).longValue()".to_string(),
                "double" => "((Number) __st.txRet).doubleValue()".to_string(),
                "float" => "((Number) __st.txRet).floatValue()".to_string(),
                "boolean" => "((Boolean) __st.txRet).booleanValue()".to_string(),
                "short" => "((Number) __st.txRet).shortValue()".to_string(),
                "byte" => "((Number) __st.txRet).byteValue()".to_string(),
                _ => format!("({}) __st.txRet", ret_type),
            };
            format!("{}if (__st.txDone) {{ return {}; }}", indent, cast)
        }
    };

    // Line transform shared by the main loop and nested unit emission.
    // `wrapped` = inside a lambda (segment or unit): commit markers become
    // segment comments, returns lower to __st flags.
    static DECL_FIX_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // `Type __st.name =` → `__st.name =`. The decl may sit mid-line in
        // synthesized compound statements (`{ Object a = f(); Type b = g(); }`)
        // so the prefix is line-start OR after `;`/`{`/`}`.
        regex::Regex::new(
            r"(^\s*|[;{}]\s*)(?:public\s+|private\s+|protected\s+|final\s+)*[A-Za-z_][\w.<>\[\], ?]*?\s+__st\.(\w+)(\s*=)",
        )
        .unwrap()
    });
    let xform = |idx: usize, raw: &str, wrapped: bool| -> Option<String> {
        // Decl lines of promoted names -> `__st.name = rhs;`. Synthesized
        // cursor-fetch lines can pack several statements on one line
        // (`Object a = f(); Map<..> b = g();`) — split at the first top-level
        // `;` and run the remainder through the normal transform.
        let mut carried_head: Option<String> = None;
        let work: String;
        if promoted_decl_lines.contains(&idx) {
            if let Some(c) = DECL_RE.captures(raw) {
                let nm = c[2].to_string();
                let name_end = raw.find(&nm).map(|p| p + nm.len()).unwrap_or(raw.len());
                let rest = raw[name_end..].trim_start();
                let Some(rhs_full) = rest.strip_prefix('=') else {
                    return None; // `Type name;` — field default covers it
                };
                let (init, tail) = split_trailing_stmt(rhs_full);
                let init = init.trim();
                if !init.is_empty() {
                    carried_head = Some(format!("__st.{} = {};", nm, promote_line(init)));
                }
                if tail.trim().is_empty() {
                    return carried_head;
                }
                work = tail.to_string();
            } else {
                work = raw.to_string();
            }
        } else {
            work = raw.to_string();
        }
        let mut l = work;
        if l.contains("// COMMIT;") {
            // Only commits that actually got a segment boundary (top-level
            // splits or accepted nested units) may claim "tx segment" — a
            // nested commit rejected by the break/continue guard stays
            // inline and must disclose as unsegmented (issue #176).
            let is_segmented = wrapped && (top_commits.contains(&idx) || unit_ok_commits.contains(&idx));
            l = l.replace(
                "// COMMIT;",
                if is_segmented {
                    "// COMMIT → tx segment"
                } else {
                    "// [TRANSACTION_BOUNDARY: unsegmented] COMMIT;"
                },
            );
        }
        if wrapped && epilogue_idx != Some(idx) {
            if let Some(low) = lower_return(&l) {
                l = low;
            }
        }
        let l = promote_line(&l);
        // `${1}`/`${2}`/`${3}` braces are required — `$1__st` would parse as
        // a single (nonexistent) group named `1__st` and vanish.
        let out = DECL_FIX_RE.replace_all(&l, "${1}__st.${2}${3}").to_string();
        if std::env::var("FLUXGAUSS_DEBUG_TX2").is_ok() && raw.contains("Map<String, Object> _row = (") {
            eprintln!(
                "XFORM\tidx={}\traw={}\tpromoted={}\tdecl_line={}\tout={}",
                idx,
                raw,
                promoted_set.contains("_row"),
                promoted_decl_lines.contains(&idx),
                out
            );
        }
        match carried_head {
            Some(head) => Some(format!("{}{}", head, out)),
            None => Some(out),
        }
    };

    let unit_end_at: std::collections::HashMap<usize, usize> = units.iter().map(|&(s, e)| (s, e)).collect();
    let guard_text = ret_guard("        ");

    // Method-local type declarations (enum/class/interface/record emitted by
    // the GOTO rewrite etc.) are invisible to `__TxState_*` field types —
    // hoist them ahead of the state class so promoted fields can reference
    // them. Only needed when a state class will be emitted.
    let need_state = !promoted.is_empty() || stats.used_template;
    let mut hoisted_types: Vec<String> = Vec::new();
    let mut hoist_idxs: std::collections::HashSet<usize> = std::collections::HashSet::new();
    if need_state {
        static TYPE_DECL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"^\s*(?:public\s+|private\s+|protected\s+)?(?:enum|class|interface|record)\s+[A-Za-z_]\w*",
            )
            .unwrap()
        });
        for (i, m) in masked.iter().enumerate() {
            if hoist_idxs.contains(&i) {
                continue;
            }
            let t = m.trim_start();
            if t.starts_with("//") || !TYPE_DECL_RE.is_match(t) {
                continue;
            }
            let e = if m.contains('{') { close_of.get(&i).copied().unwrap_or(i) } else { i }.min(n - 1);
            for j in i..=e {
                hoist_idxs.insert(j);
            }
            hoisted_types.extend(body_lines[i..=e].iter().cloned());
        }
    }

    while i < n {
        if hoist_idxs.contains(&i) {
            i += 1;
            continue;
        }
        if top_commits.contains(&i) {
            if in_segment {
                out.push("});".to_string());
                out.push(guard_text.clone());
            }
            out.push(format!("transactionTemplate.executeWithoutResult({} -> {{", tx_param(0)));
            in_segment = true;
            seg_level = 1;
            out.push("// COMMIT → tx segment boundary".to_string());
            i += 1;
            continue;
        }
        if !in_segment && i == chunks.first().map(|c| c.0).unwrap_or(usize::MAX) {
            out.push(format!("transactionTemplate.executeWithoutResult({} -> {{", tx_param(0)));
            in_segment = true;
            seg_level = 1;
        }
        if let Some(&ue) = unit_end_at.get(&i).filter(|&&ue| ue > i) {
            // A unit emitted while a top-level segment lambda is open is
            // nested inside it → its lambda param must not collide.
            let ud = if in_segment { seg_level } else { 0 };
            out.push(format!("transactionTemplate.executeWithoutResult({} -> {{", tx_param(ud)));
            emit_tx_block(
                &mut out,
                body_lines,
                i,
                ue,
                &unit_end_at,
                &xform,
                &guard_text,
                epilogue_idx,
                &mut epilogue_line,
                ud + 1,
                &hoist_idxs,
            );
            out.push("});".to_string());
            out.push(guard_text.clone());
            i = ue + 1;
            continue;
        }
        if Some(i) == epilogue_idx {
            epilogue_line = xform(i, &body_lines[i], false).or_else(|| Some(body_lines[i].clone()));
            i += 1;
            continue;
        }
        if let Some(l) = xform(i, &body_lines[i], in_segment) {
            out.push(l);
        }
        i += 1;
    }
    if in_segment {
        out.push("});".to_string());
        out.push(guard_text.clone());
    }
    // Units-only methods (no top-level commits): a lowered return inside a
    // wrapped unit already has its own guard; lowered returns cannot occur
    // in unwrapped code (xform only lowers when wrapped). Still emit a
    // trailing guard for safety when flags may be set.
    if !in_segment && stats.used_template {
        out.push(guard_text.clone());
    }
    if let Some(epi) = epilogue_line {
        out.push(epi);
    }

    // ── State class + __st creation, inserted before first segment ──
    let need_state = !promoted.is_empty() || stats.used_template;
    if need_state {
        let mut header: Vec<String> = hoisted_types.clone();
        header.push(format!("class {} {{", state_class_name));
        for name in &promoted {
            if let Some(ty) = name_types.get(name) {
                header.push(format!("    {} {};", ty, name));
            }
        }
        header.push("    boolean txDone;".to_string());
        header.push("    Object txRet;".to_string());
        header.push("}".to_string());
        header.push(format!("{} __st = new {}();", state_class_name, state_class_name));
        for p in &proc.parameters {
            let pj = snake_to_camel(&p.name);
            if promoted_set.contains(&pj) {
                header.push(format!("__st.{} = {};", pj, pj));
            }
        }
        let pos = out.iter().position(|l| l.contains("executeWithoutResult")).unwrap_or(0);
        for (off, h) in header.into_iter().enumerate() {
            out.insert(pos + off, h);
        }
        stats.state_classes = Vec::new(); // emitted inline (local class)
    }

    // Issue #176 fail-closed: the IR may prove a `while (true)` loop
    // bounded via `break <label>`/`return`, but segmentation can drop or
    // rebind that terminator across a `executeWithoutResult` lambda
    // boundary — shipping that shape hangs the generated unit tests.
    // Re-run the termination analysis on the EMITTED lines; when the
    // pre-segmentation body was provably bounded but the emitted body is
    // not, restore the original body and mark every commit unsegmented
    // (single transaction + disclosure marker) rather than emit a dead
    // loop. Bodies already unbounded before segmentation keep the
    // historical behavior — test/IT gating disables them either way.
    if !crate::generate::loops::has_unbounded_loop(&orig_body_lines) && crate::generate::loops::has_unbounded_loop(&out)
    {
        *body_lines = orig_body_lines;
        for &c in &commit_idx {
            body_lines[c] =
                "// [TRANSACTION_BOUNDARY: unsegmented — emitted loop not provably bounded] COMMIT;".to_string();
        }
        stats.segmented_commits = 0;
        stats.unsegmented_commits = commit_idx.len();
        stats.used_template = false;
        return stats;
    }

    *body_lines = out;
    stats
}
/// Lambda parameter name for a segment at the given nesting depth — Java
/// forbids a lambda param shadowing an enclosing lambda's param.
fn tx_param(depth: usize) -> String {
    if depth == 0 {
        "txStatus".to_string()
    } else {
        format!("txStatus{}", depth)
    }
}

/// Emit body_lines[s..=e] inside a transaction segment, recursively wrapping
/// nested commit units. `xform(idx, raw, wrapped=true)` transforms each line;
/// the epilogue return is diverted to `epilogue_out`.
#[allow(clippy::too_many_arguments)]
fn emit_tx_block(
    out: &mut Vec<String>,
    body_lines: &[String],
    s: usize,
    e: usize,
    unit_end_at: &std::collections::HashMap<usize, usize>,
    xform: &dyn Fn(usize, &str, bool) -> Option<String>,
    guard: &str,
    epilogue_idx: Option<usize>,
    epilogue_out: &mut Option<String>,
    depth: usize,
    hoist_idxs: &std::collections::HashSet<usize>,
) {
    let mut i = s;
    while i <= e {
        if hoist_idxs.contains(&i) {
            i += 1;
            continue;
        }
        // Skip the entry for this block's own range — the caller already
        // emitted its wrapper.
        let own = i == s && unit_end_at.get(&i) == Some(&e);
        if !own {
            if let Some(&ue) = unit_end_at.get(&i).filter(|&&ue| ue > i) {
                out.push(format!("transactionTemplate.executeWithoutResult({} -> {{", tx_param(depth)));
                emit_tx_block(
                    out,
                    body_lines,
                    i,
                    ue,
                    unit_end_at,
                    xform,
                    guard,
                    epilogue_idx,
                    epilogue_out,
                    depth + 1,
                    hoist_idxs,
                );
                out.push("});".to_string());
                out.push(guard.to_string());
                i = ue + 1;
                continue;
            }
        }
        if Some(i) == epilogue_idx {
            // Epilogue returns are emitted at method level (unwrapped) but
            // still need name promotion — xform with wrapped=false does that.
            *epilogue_out = xform(i, &body_lines[i], false).or_else(|| Some(body_lines[i].clone()));
            i += 1;
            continue;
        }
        if let Some(l) = xform(i, &body_lines[i], true) {
            out.push(l);
        }
        i += 1;
    }
}

fn build_service_method(
    proc: &mut crate::types::ProcedureInfo,
    mapper_name: &str,
    object_pkg_var_names: &[String],
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
    debug: bool,
    tx_mode: &str,
) -> String {
    let mut params: Vec<String> = Vec::new();
    let mut out_params: Vec<&crate::types::Parameter> = Vec::new();

    for p in &proc.parameters {
        if p.is_out() {
            if p.is_refcursor() {
                continue;
            }
            params.push(format!("AtomicReference<{}> {}", p.java_type, snake_to_camel(&p.name)));
            out_params.push(p);
        } else {
            params.push(format!("{} {}", in_param_signature_type(p, proc), snake_to_camel(&p.name)));
        }
    }

    let params_str = params.join(", ");

    let ret_type = effective_return_type(proc);

    let method_name = java_method_name(&proc.proc_name);
    let has_dml =
        proc.dml_statements.iter().any(|d| matches!(d.sql_type, DmlType::Insert | DmlType::Update | DmlType::Delete));

    let mut body_lines: Vec<String> = Vec::new();
    let has_return_next = proc.java_logic_lines.iter().any(|line| line.contains("_returnResults.add("));

    // Object-typed locals that the declaration pass below promotes to
    // List/Map (collection usage in generated logic). Collected up-front so
    // a post-pass can coerce bare assignments (`v = expr;`) that were
    // emitted while the var still typed as Object.
    let mut promoted_var_types: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (var_name, var_type) in &proc.local_vars {
        if var_type != "Object" {
            continue;
        }
        let var_java = snake_to_camel(var_name);
        let used_as_map = proc.java_logic_lines.iter().any(|l| {
            l.contains(&format!("((java.util.Map<String, Object>) {}).put(", var_java))
                || l.contains(&format!("{}.getOrDefault(", var_java))
                || l.contains(&format!("{}.put(", var_java))
                || l.contains(&format!("{}.get(\"", var_java))
        });
        let used_as_list =
            proc.java_logic_lines.iter().any(|l| l.contains(&format!("((java.util.List<?>) {})", var_java)));
        if used_as_map {
            promoted_var_types.insert(var_java, "java.util.Map<String, Object>".to_string());
        } else if used_as_list {
            promoted_var_types.insert(var_java, "java.util.List<Object>".to_string());
        }
    }

    if should_stub_procedure(proc, object_pkg_var_names) {
        body_lines
            .push("// TODO: Auto-generated stub — complex PL/pgSQL pattern requires manual implementation".to_string());
        if ret_type != "void" {
            body_lines.push("return null;".to_string());
        }
    } else {
        if has_return_next {
            body_lines.push("List<Object> _returnResults = new ArrayList<>();".to_string());
        }
        let out_java_names: std::collections::HashSet<String> =
            out_params.iter().map(|p| snake_to_camel(&p.name)).collect();

        let mut sorted_local_vars: Vec<_> = proc.local_vars.iter().collect();
        sorted_local_vars.sort_by_key(|(k, _)| *k);
        for (var_name, var_type) in sorted_local_vars {
            let var_java = snake_to_camel(var_name);
            if !out_java_names.contains(&var_java) {
                let is_loop_iter = proc.java_logic_lines.iter().any(|l| {
                    let t = l.trim_start();
                    t.starts_with("for (Map<String, Object>") && l.contains(&format!(" {} : ", var_java))
                });
                // Numeric range FOR loops (e.g. `for (int i = 1; i <= n; i++)`) declare
                // their own counter inline in the loop header; proc.local_vars still
                // tracks the var so resolve_column_ref resolves body references to it
                // (Task 6), but re-declaring it here too would be a duplicate-variable
                // Java compile error. Exception: when the var is assigned OUTSIDE the
                // loop (e.g. a WHILE loop drives `i := 1; i := i + 1;` before a later
                // `for (int i = ...)`), the method-level declaration is required.
                // NOTE (M4, #114 review): a for-init `int i` must NOT shadow a
                // method-level `i` — javac rejects it ("variable i is already
                // defined"). statement.rs emits `for (i = ...` (no `int`) for
                // pre-declared counters, so when a method-level declaration is
                // present the loop header must reuse it rather than re-declare.
                let is_range_loop_iter = proc.java_logic_lines.iter().enumerate().any(|(idx, l)| {
                    let t = l.trim_start();
                    // Dead-code stripping comments the header out, but the
                    // counter still must not get a method-level declaration.
                    let is_for_header = t.starts_with("for (int ") || t.starts_with("// UNREACHABLE: for (int ");
                    if !(is_for_header && l.contains(&format!("int {} = ", var_java))) {
                        return false;
                    }
                    let bare_assign = format!("{} = ", var_java);
                    !proc.java_logic_lines[..idx].iter().any(|prev| prev.trim_start().starts_with(&bare_assign))
                });
                if is_loop_iter || is_range_loop_iter {
                    continue;
                }
                // Check if this local var was promoted to AtomicReference for OUT param usage
                if let Some(inner_type) = proc.out_local_vars.get(&var_name.to_lowercase()) {
                    // Issue #177: a declare-section initializer
                    // (`v_map map_object := map_object.map_object()`) must
                    // seed the carrier — dropping it leaves a null referent
                    // and every `.get()`-based map access NPEs. When no
                    // initializer exists but the body uses the var as a map
                    // (Object inner + `((Map) v).put`/`getOrDefault` reads),
                    // seed an empty map instead of null so ADT-lowered
                    // carriers never start null.
                    let seed = proc
                        .local_var_defaults
                        .get(&var_name.to_lowercase())
                        // TODO/unresolved-fn stub defaults keep the
                        // type-faithful ar_seed (batch4c contract — the
                        // stub is already graded via unresolved_calls).
                        .filter(|d| !d.contains("fluxgaussUnresolvedFn") && !d.contains("TODO"))
                        .map(|d| coerce_default_value(inner_type, d, Some(proc)))
                        .or_else(|| {
                            (inner_type.trim() == "Object"
                                && proc.java_logic_lines.iter().any(|l| {
                                    l.contains(&format!("((java.util.Map<String, Object>) {}).put(", var_java))
                                        || l.contains(&format!("{}.getOrDefault(", var_java))
                                        || l.contains(&format!("{}.put(", var_java))
                                        || l.contains(&format!("{}.get(\"", var_java))
                                        || l.contains(&format!("_adItem({},", var_java))
                                        || l.contains(&format!("_adMap({}", var_java))
                                        || l.contains(&format!("_adCount({}", var_java))
                                }))
                            .then(|| "new java.util.HashMap<>()".to_string())
                        })
                        .unwrap_or_else(|| ar_seed_literal(inner_type).to_string());
                    body_lines.push(format!(
                        "AtomicReference<{}> {} = new AtomicReference<>({});",
                        inner_type, var_java, seed
                    ));
                } else {
                    // Issue #192: locals without an explicit DEFAULT start as
                    // NULL — `default_for_type` yields `null` for numeric
                    // scalars and it must not be coerced back to a zero literal.
                    let coerced = match proc.local_var_defaults.get(&var_name.to_lowercase()) {
                        Some(d) => coerce_default_value(var_type, d, Some(proc)),
                        None => {
                            let d = default_for_type(var_type);
                            if d == "null" {
                                "null".to_string()
                            } else {
                                coerce_default_value(var_type, d, Some(proc))
                            }
                        }
                    };
                    let is_object_used_as_map = var_type == "Object"
                        && proc.java_logic_lines.iter().any(|l| {
                            l.contains(&format!("((java.util.Map<String, Object>) {}).put(", var_java))
                                || l.contains(&format!("{}.getOrDefault(", var_java))
                                || l.contains(&format!("{}.put(", var_java))
                                || l.contains(&format!("{}.get(\"", var_java))
                        });
                    let is_object_used_as_list = var_type == "Object"
                        && proc
                            .java_logic_lines
                            .iter()
                            .any(|l| l.contains(&format!("((java.util.List<?>) {})", var_java)));
                    if is_object_used_as_map {
                        if debug {
                            if let Some(&line) = proc.local_var_source_lines.get(&var_name.to_lowercase()) {
                                let src_path =
                                    if !proc.source_path.is_empty() { &proc.source_path } else { &proc.source_file };
                                body_lines.push(crate::debug::format_debug_comment(src_path, line, 100));
                            }
                        }
                        body_lines
                            .push(format!("java.util.Map<String, Object> {} = new java.util.HashMap<>();", var_java));
                    } else if is_object_used_as_list {
                        if debug {
                            if let Some(&line) = proc.local_var_source_lines.get(&var_name.to_lowercase()) {
                                let src_path =
                                    if !proc.source_path.is_empty() { &proc.source_path } else { &proc.source_file };
                                body_lines.push(crate::debug::format_debug_comment(src_path, line, 100));
                            }
                        }
                        body_lines.push(format!("java.util.List<Object> {} = new java.util.ArrayList<>();", var_java));
                    } else {
                        if debug {
                            if let Some(&line) = proc.local_var_source_lines.get(&var_name.to_lowercase()) {
                                let src_path =
                                    if !proc.source_path.is_empty() { &proc.source_path } else { &proc.source_file };
                                body_lines.push(crate::debug::format_debug_comment(src_path, line, 100));
                            }
                        }
                        body_lines.push(format!("{} {} = {};", var_type, var_java, coerced));
                    }
                }
            }
        }

        let refcursor_outs: Vec<_> = proc.parameters.iter().filter(|p| p.is_out() && p.is_refcursor()).collect();
        let refcursor_names: std::collections::HashSet<String> =
            refcursor_outs.iter().map(|p| snake_to_camel(&p.name)).collect();
        let mut declared_cursor_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut declared_cursor_idxs: std::collections::HashSet<String> = std::collections::HashSet::new();
        for rc_out in &refcursor_outs {
            let rc_java = snake_to_camel(&rc_out.name);
            if let Some(cursor_info) = proc.open_cursors.get(&rc_java) {
                if let Some(ref result_var) = cursor_info.result_var {
                    if declared_cursor_vars.insert(result_var.clone()) {
                        body_lines.push(format!("List<Map<String, Object>> {} = null;", result_var));
                    }
                }
            } else {
                let var_name = format!("{}Result", rc_java);
                if declared_cursor_vars.insert(var_name.clone()) {
                    body_lines
                        .push(format!("List<Map<String, Object>> {} = java.util.Collections.emptyList();", var_name));
                }
            }
        }
        let mut sorted_cursors: Vec<_> = proc.open_cursors.iter().collect();
        sorted_cursors.sort_by_key(|(k, _)| k.as_str());
        for &(cursor_name, cursor_info) in &sorted_cursors {
            if !refcursor_names.contains(cursor_name) {
                if let Some(ref result_var) = cursor_info.result_var {
                    if declared_cursor_vars.insert(result_var.clone()) {
                        body_lines.push(format!("List<Map<String, Object>> {} = null;", result_var));
                    }
                }
            }
            if let Some(ref index_var) = cursor_info.index_var {
                if declared_cursor_idxs.insert(index_var.clone()) {
                    body_lines.push(format!("int {} = 0;", index_var));
                }
            }
            // Declare raw cursor name as null for CLOSE cleanup null-checks
            // Skip if cursor_name collides with a parameter or local var (would cause duplicate variable)
            let is_param_name = proc.parameters.iter().any(|p| snake_to_camel(&p.name) == *cursor_name);
            let is_local_var = proc.local_vars.keys().any(|k| snake_to_camel(k) == *cursor_name)
                || proc.out_local_vars.contains_key(&cursor_name.to_lowercase());
            if !is_param_name && !is_local_var {
                let decl = format!("Object {} = null;", cursor_name);
                if !body_lines.contains(&decl) {
                    body_lines.push(decl);
                }
            }
        }
        // Cursors declared but never materialized into open_cursors (e.g. an
        // OPEN that degraded to a comment) are still referenced by `%ISOPEN`
        // checks (`cursor != null`) — declare them as null Objects so javac
        // resolves the symbol.
        let mut declared_cursor_javas: std::collections::HashSet<String> = proc.open_cursors.keys().cloned().collect();
        // Sort for deterministic declaration order — HashMap iteration order
        // varies between runs (two-pass generation must be byte-identical).
        let mut cursor_decl_keys: Vec<&String> = proc.cursor_decls.keys().collect();
        cursor_decl_keys.sort();
        for cursor_raw in cursor_decl_keys {
            let camel = crate::naming::snake_to_camel(cursor_raw);
            if !declared_cursor_javas.insert(camel.clone()) {
                continue;
            }
            let is_param_name = proc.parameters.iter().any(|p| crate::naming::snake_to_camel(&p.name) == camel);
            let is_local_var = proc.local_vars.keys().any(|k| crate::naming::snake_to_camel(k) == camel)
                || proc.out_local_vars.contains_key(&cursor_raw.to_lowercase());
            if !is_param_name && !is_local_var {
                body_lines.push(format!("Object {} = null;", camel));
            }
        }

        let logic_text = proc.java_logic_lines.join(" ");
        if logic_text.contains("tgOp") {
            body_lines.push("String tgOp = \"INSERT\"; // TODO: trigger context unavailable in Java".to_string());
        }
        let needs_found =
            logic_text.contains(" found ") || logic_text.contains("!found") || logic_text.contains("(found");
        if needs_found {
            body_lines.push("boolean found = false;".to_string());
        }
        if logic_text.contains("__SQLERRM__") {
            body_lines.push("String __SQLERRM__ = \"\";".to_string());
        }
        if logic_text.contains("__SQLCODE__") {
            body_lines.push("int __SQLCODE__ = 0;".to_string());
        }
        if logic_text.contains("__SQLSTATE__") {
            body_lines.push("String __SQLSTATE__ = \"\";".to_string());
        }
        let needs_rowcount = logic_text.contains("__ROWCOUNT__");
        if needs_rowcount {
            body_lines.push("int __ROWCOUNT__ = 0;".to_string());
        }

        for line in &proc.java_logic_lines {
            let mut l = line.replace("mapper.", &format!("{}.", mapper_name));
            l = append_local_vars_to_mapper_calls(&l, proc, mapper_name, package_vars);
            for (name, inner_type) in &proc.out_local_vars {
                if inner_type == "Integer" || inner_type == "int" {
                    let prefix = format!("{}.set(", snake_to_camel(name));
                    if let Some(start) = l.find(&prefix) {
                        if l.ends_with(");") {
                            let expr_start = start + prefix.len();
                            let expr_end = l.len() - 2;
                            let expr = &l[expr_start..expr_end];
                            if expr.contains(".longValue()") || expr.contains("0L") {
                                l = format!("{}{}((Number)({})).intValue());", &l[..start], prefix, expr);
                            }
                        }
                    }
                }
            }
            if l.contains(".logEnd(") {
                l = l.replace(", null, null, null);", ", 0L, null, null);");
            }
            if l.contains("this.enqueue(") {
                l = l.replace(", null, String.valueOf(", ", 0, String.valueOf(");
            }
            let trimmed = l.trim().to_string();
            if (trimmed == "null;" || trimmed == "null") || (trimmed.starts_with("null /*") && trimmed.ends_with("*/;"))
            {
                l = format!("// {}", trimmed);
            } else if trimmed.starts_with("/*") && trimmed.contains("null;") {
                l = l.replace("null;", "");
            }
            if needs_rowcount
                && l.contains(&format!("{}.", mapper_name))
                && l.trim().ends_with(";")
                && !l.contains("=")
                && !l.contains("List<")
                && !l.contains("Map<")
                && !l.to_lowercase().contains("select")
            {
                l = l.replace(&format!("{}.", mapper_name), &format!("__ROWCOUNT__ = {}.", mapper_name));
            }
            body_lines.push(l);
        }
        if has_return_next {
            for line in &mut body_lines {
                if line.trim() == "return null;" || line.trim() == "return;" {
                    *line = "return _returnResults;".to_string();
                }
            }
        }

        for rc_out in &refcursor_outs {
            let rc_java = snake_to_camel(&rc_out.name);
            if let Some(cursor_info) = proc.open_cursors.get(&rc_java) {
                if let Some(ref result_var) = cursor_info.result_var {
                    body_lines.push(format!("if ({} != null) {{ return {}; }}", result_var, result_var));
                    body_lines.push("return java.util.Collections.emptyList();".to_string());
                }
            } else {
                body_lines.push(format!("return {}Result;", rc_java));
            }
        }

        if body_lines.is_empty() {
            body_lines.push("// Auto-generated from stored procedure".to_string());
            if proc.is_function {
                body_lines.push("return null;".to_string());
            }
        }

        if ret_type != "void" {
            // Find last executable line (skip // UNREACHABLE: comments)
            let last_line = body_lines
                .iter()
                .rev()
                .find(|l| !l.trim_start().starts_with("// UNREACHABLE:"))
                .map(|l| l.trim().to_string())
                .unwrap_or_default();
            let code: Vec<&str> =
                body_lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with("//")).collect();
            let needs_fallback = if last_line.starts_with("return ")
                || last_line.starts_with("return;")
                || last_line.starts_with("throw ")
                || last_line == "throw;"
            {
                false
            } else {
                !seq_cannot_fall_through(&code)
            };
            if needs_fallback {
                let fallback = if ret_type.contains("List") {
                    "return java.util.Collections.emptyList();"
                } else if ret_type == "int" || ret_type == "Integer" {
                    "return 0;"
                } else if ret_type == "long" || ret_type == "Long" {
                    "return 0L;"
                } else if ret_type == "double" || ret_type == "Double" {
                    "return 0.0;"
                } else if ret_type == "boolean" || ret_type == "Boolean" {
                    "return false;"
                } else if ret_type.contains("BigDecimal") {
                    "return java.math.BigDecimal.ZERO;"
                } else {
                    "return null;"
                };
                body_lines.push(fallback.to_string());
            }
        }
    }

    let mut result = Vec::new();
    let source_info = if !proc.source_file.is_empty() {
        format!("{}:{}-{}", proc.source_file, proc.source_start_line, proc.source_end_line)
    } else {
        String::new()
    };
    result.push(format!(
        "    // Source: {} ({}) — {}",
        proc.name,
        if proc.is_function { "FUNCTION" } else { "PROCEDURE" },
        source_info
    ));
    // Add leading comments before the method
    for c in &proc.leading_comments {
        let formatted = format_comment_for_java(c);
        if !formatted.is_empty() {
            result.push(format!("    {}", formatted));
        }
    }
    if has_dml {
        result.push("    @Transactional".to_string());
    }
    result.push(format!("    public {} {}({}) {{", ret_type, method_name, params_str));
    // Add inline comments at heuristic positions (at start of body, simplified approach)
    for c in &proc.inline_comments {
        let formatted = format_comment_for_java(c);
        if !formatted.is_empty() {
            body_lines.insert(0, formatted);
        }
    }
    // Post-pass: vars promoted Object→List/Map above may have bare
    // `var = rhs;` assignments emitted while they still typed as Object
    // (e.g. `v = this.concatNumlist(...)`, `v = /* TOBEFIX */ 0`). Route them
    // through a compile-safe cast — `(T)(Object) rhs` type-checks for any
    // reference RHS and preserves the TOBEFIX marker.
    if !promoted_var_types.is_empty() {
        for (var_java, ty) in &promoted_var_types {
            let re = regex::Regex::new(&format!(r"(^|[\s;{{(]){} = ([^;]+);", regex::escape(var_java))).unwrap();
            for line in body_lines.iter_mut() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                *line = re
                    .replace_all(line, |caps: &regex::Captures| {
                        let rhs = caps[2].trim();
                        let already_typed = rhs == "null"
                            || rhs.contains("ArrayList")
                            || rhs.contains("HashMap")
                            || rhs.contains("new java.util")
                            || rhs.contains("AtomicReference")
                            || rhs.contains("(Object)")
                            || rhs.contains("List<")
                            || rhs.contains("Map<")
                            || rhs.contains("Collections.");
                        if already_typed {
                            format!("{}{} = {};", &caps[1], var_java, rhs)
                        } else {
                            format!("{}{} = (({}) (Object) {});", &caps[1], var_java, ty, rhs)
                        }
                    })
                    .to_string();
            }
        }
    }
    // Return-type alignment: when the signature was promoted to
    // `Map<String, Object>` but a `return <ident>;` was emitted while the
    // statement-level heuristic still saw `Object` (map access appears later
    // in the body), the bare identifier needs an explicit cast.
    if ret_type == "Map<String, Object>" {
        let mut obj_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for p in &proc.parameters {
            if p.java_type == "Object" {
                obj_names.insert(snake_to_camel(&p.name));
            }
        }
        for (k, v) in &proc.local_vars {
            if v == "Object" {
                obj_names.insert(snake_to_camel(k));
            }
        }
        for (k, v) in &promoted_var_types {
            if v.contains("Map<String, Object>") {
                obj_names.remove(&snake_to_camel(k));
            }
        }
        if !obj_names.is_empty() {
            let ret_ident_re = regex::Regex::new(r"^(\s*)return ([A-Za-z_]\w*);\s*$").unwrap();
            for line in body_lines.iter_mut() {
                if let Some(caps) = ret_ident_re.captures(line) {
                    if obj_names.contains(caps.get(2).map(|m| m.as_str()).unwrap_or("")) {
                        *line = format!("{}return ((Map<String, Object>) (Object) {});", &caps[1], &caps[2]);
                    }
                }
            }
        }
    }
    // Compile-safety net: bare identifier args to mapper calls that resolve
    // to no declared name (e.g. record-field accesses like `p.node_name`
    // flattened to `nodeName` inside dynamic SQL concat vars) would be
    // cannot-find-symbol javac errors — degrade them to `null`.
    {
        let mut declared: std::collections::HashSet<String> = std::collections::HashSet::new();
        for p in &proc.parameters {
            declared.insert(snake_to_camel(&p.name));
        }
        for k in proc.local_vars.keys() {
            declared.insert(snake_to_camel(k));
        }
        for k in proc.out_local_vars.keys() {
            declared.insert(snake_to_camel(k));
        }
        for k in proc.package_vars.keys() {
            declared.insert(snake_to_camel(k));
        }
        for ci in proc.open_cursors.values() {
            if let Some(rv) = &ci.result_var {
                declared.insert(rv.clone());
            }
            if let Some(iv) = &ci.index_var {
                declared.insert(iv.clone());
            }
        }
        for kw in ["null", "true", "false", "this", "super"] {
            declared.insert(kw.to_string());
        }
        // Name → java type for degraded args: `null` does not compile against
        // primitive mapper params (`int i`), so out-of-scope/undeclared args
        // degrade to a type-correct literal instead.
        let mut ident_types: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for p in &proc.parameters {
            ident_types.insert(snake_to_camel(&p.name), p.java_type.clone());
        }
        for (k, v) in &proc.local_vars {
            ident_types.insert(snake_to_camel(k), v.clone());
        }
        for (k, v) in &proc.out_local_vars {
            ident_types.insert(snake_to_camel(k), format!("AtomicReference<{}>", v));
        }
        for (k, v) in &proc.package_vars {
            ident_types.insert(snake_to_camel(k), v.java_type.clone());
        }
        for d in &proc.dml_statements {
            for (n, t) in &d.extra_params {
                ident_types.entry(snake_to_camel(n)).or_insert_with(|| t.clone());
            }
        }
        let default_for_ident = |name: &str| -> &'static str {
            match ident_types.get(name).map(|s| s.as_str()) {
                Some("int") | Some("Integer") => "0",
                Some("short") | Some("Short") => "(short) 0",
                Some("long") | Some("Long") => "0L",
                Some("byte") | Some("Byte") => "(byte) 0",
                Some("float") | Some("Float") => "0f",
                Some("double") | Some("Double") => "0.0",
                Some("boolean") | Some("Boolean") => "false",
                Some(t) if t.contains("BigDecimal") => "java.math.BigDecimal.ZERO",
                _ => "null",
            }
        };
        // Per-line in-scope for-loop variables (`for (int n = ...`,
        // `for (Map<..> i : ...`). A loop var is only visible inside its
        // body — tracking scope by brace depth keeps `mapper.x(n)` inside
        // the loop intact while degrading out-of-scope uses to `null`.
        // Only type-declared loop vars (`for (int n = ...`, `for (Map<..> m : ...`)
        // are truly scoped to the loop body; `for (i = 0; ...)` reuses an outer
        // variable and must not be treated as scoped.
        let for_var_re = regex::Regex::new(r"for\s*\(\s*[\w<>\[\],.? ]+?\s(\w+)\s*[:=]").unwrap();
        let strip_literals = |s: &str| -> String {
            let mut out = String::with_capacity(s.len());
            let mut chars = s.chars();
            while let Some(c) = chars.next() {
                if c == '"' || c == '\'' {
                    let quote = c;
                    while let Some(c2) = chars.next() {
                        if c2 == '\\' {
                            chars.next();
                        } else if c2 == quote {
                            break;
                        }
                    }
                } else {
                    out.push(c);
                }
            }
            out
        };
        let mut depth = 0i32;
        let mut for_stack: Vec<(String, i32)> = Vec::new();
        let mut for_var_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut line_for_vars: Vec<std::collections::HashSet<String>> = Vec::with_capacity(body_lines.len());
        for line in body_lines.iter() {
            for_stack.retain(|(_, d)| *d <= depth);
            let mut live = std::collections::HashSet::new();
            for (v, _) in &for_stack {
                live.insert(v.clone());
            }
            line_for_vars.push(live);
            let stripped = strip_literals(line);
            let opens = stripped.matches('{').count() as i32;
            let closes = stripped.matches('}').count() as i32;
            depth += opens - closes;
            if line.contains("for") {
                if let Some(caps) = for_var_re.captures(line) {
                    for_var_names.insert(caps[1].to_string());
                    // Body depth: when the `{` opening the loop body is on this
                    // same line, `depth` already counts it; otherwise the body
                    // sits one level deeper.
                    let body_depth = if stripped.contains('{') { depth } else { depth + 1 };
                    for_stack.push((caps[1].to_string(), body_depth));
                }
            }
            for_stack.retain(|(_, d)| *d <= depth);
        }
        let arg_re =
            regex::Regex::new(&format!(r"\b{}\.(\w+)\(((?:[^()]|\([^()]*\))*)\)", regex::escape(mapper_name))).unwrap();
        let bare_ident = regex::Regex::new(r"^[A-Za-z_]\w*$").unwrap();
        for (li, line) in body_lines.iter_mut().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            let in_scope = &line_for_vars[li];
            *line = arg_re
                .replace_all(line, |caps: &regex::Captures| {
                    let args = &caps[2];
                    if args.trim().is_empty() {
                        return format!("{}.{}({})", mapper_name, &caps[1], args);
                    }
                    // Split on top-level commas only.
                    let mut parts: Vec<&str> = Vec::new();
                    let mut depth = 0i32;
                    let mut last = 0usize;
                    for (i, c) in args.char_indices() {
                        match c {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            ',' if depth == 0 => {
                                parts.push(&args[last..i]);
                                last = i + 1;
                            }
                            _ => {}
                        }
                    }
                    parts.push(&args[last..]);
                    let fixed: Vec<String> = parts
                        .iter()
                        .map(|a| {
                            let t = a.trim();
                            // A for-loop variable outside its body is not a
                            // valid reference even when `local_vars` lists it —
                            // its Java scope ended with the loop.
                            let ok = in_scope.contains(t) || (declared.contains(t) && !for_var_names.contains(t));
                            if bare_ident.is_match(t) && !ok {
                                default_for_ident(t).to_string()
                            } else {
                                a.to_string()
                            }
                        })
                        .collect();
                    format!("{}.{}({})", mapper_name, &caps[1], fixed.join(", "))
                })
                .to_string();
        }
    }
    // Issue #144 batch1a: try/兄弟块形态在 analyze 期已织入 java_logic_lines，
    // 跨块声明提升在 body_lines 定稿后做（Python `_hoist_cross_block_lines` 对偶）。
    hoist_cross_block_lines(&mut body_lines);
    dead_code_guard(&mut body_lines);
    // Issue #159: COMMIT-boundary segmentation (TransactionTemplate segments).
    let tx_stats = segment_transaction_commits(&mut body_lines, proc, &method_name, &ret_type, tx_mode);
    if tx_stats.used_template {
        // Segment commits manage their own transactions — the method-level
        // @Transactional would nest them and defeat per-segment commit.
        result.retain(|l| l.trim() != "@Transactional");
    }
    // Issue #176: expose the FINAL emitted body so test/IT generators can
    // run termination analysis on what actually ships — the IR lines may
    // prove a loop bounded via `break <label>` that segmentation dropped
    // or rebound across a lambda boundary.
    proc.emitted_body_lines = body_lines.clone();
    for line in indent_java_body(&body_lines, "        ") {
        result.push(line);
    }
    result.push("    }".to_string());
    result.join("\n")
}

fn append_local_vars_to_mapper_calls(
    line: &str,
    proc: &crate::types::ProcedureInfo,
    mapper_name: &str,
    package_vars: &std::collections::HashMap<String, crate::types::VarInfo>,
) -> String {
    let mapper_prefix = format!("{}.", mapper_name);
    if !line.contains(&mapper_prefix) {
        return line.to_string();
    }

    let param_java_names: std::collections::HashSet<String> =
        proc.parameters.iter().filter(|p| !p.is_out()).map(|p| snake_to_camel(&p.name)).collect();

    let out_params: Vec<&crate::types::Parameter> = proc.parameters.iter().filter(|p| p.is_out()).collect();
    // OUT 参数名正则预编译——原实现在 callsite×out_param 内层逐次
    // Regex::new，是 generate 阶段的分钟级热点（issue153 sample 定位）。
    let out_param_res: Vec<(&crate::types::Parameter, regex::Regex)> = out_params
        .iter()
        .map(|p| (*p, regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(&p.name))).unwrap()))
        .collect();

    let call_re = regex::Regex::new(&format!(r"{}\.(\w+)\s*\(([^)]*)\)", regex::escape(mapper_name))).unwrap();

    let mut result = line.to_string();
    for caps in call_re.captures_iter(line) {
        let method_name = caps.get(1).unwrap().as_str();
        let existing_args = caps.get(2).unwrap().as_str().trim();

        let dml = proc.dml_statements.iter().find(|d| d.method_id == method_name);
        if let Some(dml) = dml {
            let mut promoted_extra: Vec<(String, String)> = dml.extra_params.clone();
            for (p, re) in &out_param_res {
                if re.is_match(&dml.sql_text) {
                    let jn = snake_to_camel(&p.name);
                    if !promoted_extra.iter().any(|(n, _)| n == &jn) {
                        let jt = proc
                            .out_local_vars
                            .get(&p.name.to_lowercase())
                            .cloned()
                            .unwrap_or_else(|| p.java_type.clone());
                        promoted_extra.push((jn, jt));
                    }
                }
            }

            let extra_param_names: std::collections::HashSet<String> =
                promoted_extra.iter().map(|(name, _)| name.to_lowercase()).collect();

            let mut local_args: Vec<String> = Vec::new();
            let mut pkg_args: Vec<String> = Vec::new();
            let word_re: &regex::Regex = &WORD_RE;

            // Issue #144 batch2a：字面量/注释里的标识符不触发实参提升
            // （'S' 字面量曾让循环记录 s 被加进调用实参）。
            let (scan_sql, _lit_spans) = crate::generate::mapper::mask_sql_literals(&dml.sql_text);

            for word_caps in word_re.captures_iter(&scan_sql) {
                let word = word_caps.get(1).unwrap().as_str();
                if proc.local_vars.contains_key(&word.to_lowercase()) {
                    let jn = snake_to_camel(word);
                    let jn_lower = jn.to_lowercase();
                    if !param_java_names.iter().any(|pn| pn.to_lowercase() == jn_lower)
                        && !extra_param_names.contains(&jn_lower)
                    {
                        local_args.push(jn);
                    }
                }
            }
            local_args.sort();
            local_args.dedup();

            for word_caps in word_re.captures_iter(&scan_sql) {
                let word = word_caps.get(1).unwrap().as_str();
                if let Some(_var_info) = package_vars.get(word) {
                    let jn = snake_to_camel(word);
                    let jn_lower = jn.to_lowercase();
                    if !param_java_names.iter().any(|pn| pn.to_lowercase() == jn_lower)
                        && !local_args.iter().any(|a| a.to_lowercase() == jn_lower)
                        && !extra_param_names.contains(&jn_lower)
                    {
                        pkg_args.push(jn);
                    }
                }
            }
            pkg_args.sort();
            pkg_args.dedup();

            let mut extra_args: Vec<String> = Vec::new();

            for (name, _) in &promoted_extra {
                let jn_lower = name.to_lowercase();
                if !param_java_names.iter().any(|pn| pn.to_lowercase() == jn_lower) {
                    let is_ar = out_params.iter().any(|p| snake_to_camel(&p.name).to_lowercase() == jn_lower)
                        || proc
                            .out_local_vars
                            .iter()
                            .any(|(k, _)| k.to_lowercase().replace("_", "") == jn_lower.replace("_", ""));
                    if is_ar {
                        extra_args.push(format!("{}.get()", name));
                    } else {
                        // Issue #144 batch1b: 记录字段占位符（s_diff_column ←
                        // s.diff_column）实参是 Map 取值表达式，不是同名局部变量。
                        let dot_expr = proc.dot_access_exprs.get(name).cloned();
                        let rowtype_expr =
                            dot_expr.or_else(|| dynamic_sql_rowtype_field_arg(&dml.sql_text, name, proc));
                        extra_args.push(rowtype_expr.unwrap_or_else(|| name.clone()));
                    }
                }
            }

            // Also unwrap local_args that are promoted to AtomicReference
            local_args = local_args
                .iter()
                .map(|name| {
                    if proc
                        .out_local_vars
                        .iter()
                        .any(|(k, _)| k.to_lowercase().replace("_", "") == name.to_lowercase().replace("_", ""))
                    {
                        format!("{}.get()", name)
                    } else {
                        name.clone()
                    }
                })
                .collect();

            extra_args.extend(local_args);
            extra_args.extend(pkg_args);

            if !extra_args.is_empty() {
                let new_args = if existing_args.is_empty() {
                    extra_args.join(", ")
                } else {
                    format!("{}, {}", existing_args, extra_args.join(", "))
                };
                let old_call = format!("{}.{method_name}({existing_args})", mapper_name);
                let new_call = format!("{}.{method_name}({new_args})", mapper_name);
                result = result.replace(&old_call, &new_call);
            }
        }
    }
    result
}

pub fn collect_service_injections(pkg: &PackageInfo) -> std::collections::HashMap<String, String> {
    let own_svc = format!("{}Service", {
        let cn = package_to_classname(&pkg.package_name);
        let mut c = cn.chars();
        match c.next() {
            Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
            None => String::new(),
        }
    });
    let system_svc_prefixes =
        ["DbeScheduler", "DbmsOutput", "DbmsRandom", "DbmsLob", "DbeOutput", "UtlFile", "DbmsSql", "DbmsJob"];
    let mut services = std::collections::HashMap::new();
    for proc in &pkg.procedures {
        for call in &proc.service_calls {
            if call.service_name == own_svc {
                continue;
            }
            if system_svc_prefixes.iter().any(|sp| call.service_name.starts_with(sp)) {
                continue;
            }
            if !services.contains_key(&call.service_name) {
                services.insert(call.service_name.clone(), call.package_name.clone());
            }
        }
    }
    services
}

/// Issue #145 B3: 构造器注入循环依赖。
///
/// 输入 `pkg_name -> (svc_var -> 目标 package_name)`（即各包的
/// `collect_service_injections` 结果），对包级调用图求 SCC（Tarjan）。
/// 返回 `pkg_name -> 需要 @Lazy 的 svc_var 集合`：仅当注入边落在
/// 大小 >1 的 SCC 内、或指向自身包时标记。空 `package_name` 的注入
/// 通过 `class_to_pkg`（Service 类名 → 包名）解析，解析失败的边忽略。
pub fn cyclic_lazy_injections(
    packages: &[PackageInfo],
    injections: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    use std::collections::{HashMap, HashSet};

    // Service 类名（去 "Service" 后缀的 Pascal 名）→ package_name
    let mut class_to_pkg: HashMap<String, String> = HashMap::new();
    for pkg in packages {
        class_to_pkg.insert(package_to_classname(&pkg.package_name), pkg.package_name.clone());
    }

    // pkg -> 目标 pkg 集合（仅保留能解析到已知包的边）
    let mut graph: HashMap<String, HashSet<String>> = HashMap::new();
    for (pkg_name, svc_map) in injections {
        let mut targets = HashSet::new();
        for (svc_var, target_pkg) in svc_map {
            let resolved = if !target_pkg.is_empty() {
                Some(target_pkg.clone())
            } else {
                // svc_var 形如 "inventoryService"；剥后缀后按生成类名规则
                // 归一（package_to_classname）反查对应包
                let stem = svc_var.strip_suffix("Service").unwrap_or(svc_var);
                class_to_pkg.get(&package_to_classname(stem)).cloned()
            };
            if let Some(t) = resolved {
                if t != *pkg_name {
                    targets.insert(t);
                }
            }
        }
        graph.insert(pkg_name.clone(), targets);
    }

    // Tarjan SCC（递归；包数 ~数百，深度可控）
    struct Tarjan<'a> {
        graph: &'a HashMap<String, HashSet<String>>,
        index: usize,
        indices: HashMap<String, usize>,
        lowlink: HashMap<String, usize>,
        stack: Vec<String>,
        on_stack: HashSet<String>,
        sccs: Vec<HashSet<String>>,
    }
    impl<'a> Tarjan<'a> {
        fn strongconnect(&mut self, v: &str) {
            self.indices.insert(v.to_string(), self.index);
            self.lowlink.insert(v.to_string(), self.index);
            self.index += 1;
            self.stack.push(v.to_string());
            self.on_stack.insert(v.to_string());
            if let Some(succs) = self.graph.get(v) {
                for w in succs {
                    if !self.indices.contains_key(w) {
                        self.strongconnect(w);
                        let lw = self.lowlink[w];
                        let lv = self.lowlink[v];
                        self.lowlink.insert(v.to_string(), lv.min(lw));
                    } else if self.on_stack.contains(w) {
                        let iw = self.indices[w];
                        let lv = self.lowlink[v];
                        self.lowlink.insert(v.to_string(), lv.min(iw));
                    }
                }
            }
            if self.lowlink[v] == self.indices[v] {
                let mut scc = HashSet::new();
                loop {
                    let w = self.stack.pop().unwrap();
                    self.on_stack.remove(&w);
                    scc.insert(w.clone());
                    if w == v {
                        break;
                    }
                }
                self.sccs.push(scc);
            }
        }
    }

    let mut tj = Tarjan {
        graph: &graph,
        index: 0,
        indices: HashMap::new(),
        lowlink: HashMap::new(),
        stack: Vec::new(),
        on_stack: HashSet::new(),
        sccs: Vec::new(),
    };
    let nodes: Vec<String> = graph.keys().cloned().collect();
    for n in &nodes {
        if !tj.indices.contains_key(n) {
            tj.strongconnect(n);
        }
    }

    // SCC id per package
    let mut scc_id: HashMap<String, usize> = HashMap::new();
    let mut scc_size: Vec<usize> = Vec::new();
    for (i, scc) in tj.sccs.iter().enumerate() {
        scc_size.push(scc.len());
        for m in scc {
            scc_id.insert(m.clone(), i);
        }
    }

    let mut result: HashMap<String, HashSet<String>> = HashMap::new();
    for (pkg_name, svc_map) in injections {
        let mut lazy_vars = HashSet::new();
        for (svc_var, target_pkg) in svc_map {
            let resolved = if !target_pkg.is_empty() {
                Some(target_pkg.clone())
            } else {
                let stem = svc_var.strip_suffix("Service").unwrap_or(svc_var);
                class_to_pkg.get(&package_to_classname(stem)).cloned()
            };
            if let Some(t) = resolved {
                if t == *pkg_name {
                    // 自包注入不产生 bean 环（同一实例），不标记
                    continue;
                }
                if let (Some(&a), Some(&b)) = (scc_id.get(pkg_name), scc_id.get(&t)) {
                    if a == b && scc_size[a] > 1 {
                        lazy_vars.insert(svc_var.clone());
                    }
                }
            }
        }
        if !lazy_vars.is_empty() {
            result.insert(pkg_name.clone(), lazy_vars);
        }
    }
    result
}

/// The `{`/`}` characters of `t` that sit outside string/char literals and
/// `//` / `/* */` comments (generated code embeds all of these).
pub(crate) fn structural_braces(t: &str) -> Vec<char> {
    let mut out = Vec::new();
    let mut in_str = false;
    let mut in_chr = false;
    let mut in_block = false;
    let mut esc = false;
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if esc {
            esc = false;
            continue;
        }
        if c == '\\' && (in_str || in_chr) {
            esc = true;
            continue;
        }
        if in_str {
            if c == '"' {
                in_str = false;
            }
            continue;
        }
        if in_chr {
            if c == '\'' {
                in_chr = false;
            }
            continue;
        }
        if in_block {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '\'' => in_chr = true,
            '/' if chars.peek() == Some(&'/') => break,
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                in_block = true;
            }
            '{' | '}' => out.push(c),
            _ => {}
        }
    }
    out
}

/// Net `{`/`}` delta of a line.
fn brace_delta(t: &str) -> (i32, i32) {
    let mut opens = 0i32;
    let mut closes = 0i32;
    for c in structural_braces(t) {
        match c {
            '{' => opens += 1,
            '}' => closes += 1,
            _ => {}
        }
    }
    (opens, closes)
}

/// Index of the line where the brace depth opened at `open_idx` returns to
/// zero, scanning char-by-char so `} else {`-style lines close the previous
/// branch at their leading `}`. Returns None when unbalanced.
fn block_close_index(ls: &[&str], open_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut opened = false;
    for (j, t) in ls.iter().enumerate().skip(open_idx) {
        for c in structural_braces(t) {
            match c {
                '{' => {
                    opened = true;
                    depth += 1;
                }
                '}' => {
                    // A `}` before this construct's own `{` (e.g. the leading
                    // `}` of `} else {` / `} catch {`) closes the PREVIOUS
                    // branch — not ours.
                    if !opened {
                        continue;
                    }
                    depth -= 1;
                    if depth == 0 {
                        return Some(j);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Does the if / else-if / ... / else chain in `ls` (which must start at the
/// `if` line) end in a bare `else` whose every branch cannot fall through?
/// Branch bodies are analysed recursively via `seq_cannot_fall_through`.
fn if_chain_cannot_fall_through(ls: &[&str]) -> bool {
    let mut pos = 0usize;
    let mut saw_final_else = false;
    let mut all_terminal = true;
    loop {
        let head = ls[pos];
        let head_code = head.split("//").next().unwrap_or(head);
        let is_else_head = head_code.starts_with("} else") || head_code.starts_with("else");
        if is_else_head && !head_code.contains("if") {
            saw_final_else = true;
        }
        // The branch's opening brace: same line for `if (c) {` / `} else {`,
        // possibly the next line for a bare `else`.
        let mut open = pos;
        while open < ls.len() && !structural_braces(ls[open]).contains(&'{') {
            open += 1;
        }
        if open >= ls.len() {
            return false;
        }
        let Some(close) = block_close_index(ls, open) else {
            return false;
        };
        // Braces opening and closing on the same line (`if (c) { .. }`)
        // carry no analyzable branch body — bail out conservatively.
        if close <= open {
            return false;
        }
        // Branch body = lines strictly between the braces. Edge lines that
        // carry `} else {` are the NEXT head, not part of this body.
        let body = &ls[open + 1..close];
        if !seq_cannot_fall_through(body) {
            all_terminal = false;
        }
        // Continue the chain when the close line carries `else`, or the next
        // non-empty line starts a new `else`/`} else` branch.
        let close_code = ls[close].split("//").next().unwrap_or(ls[close]);
        if close_code.contains("else") {
            pos = close;
            continue;
        }
        let mut nxt = close + 1;
        while nxt < ls.len() && ls[nxt].trim().is_empty() {
            nxt += 1;
        }
        if nxt < ls.len() && (ls[nxt].starts_with("else") || ls[nxt].starts_with("} else")) {
            pos = nxt;
            continue;
        }
        break;
    }
    saw_final_else && all_terminal
}

/// Does the loop body in `ls` (lines after the loop head) contain a `break`
/// that exits THIS loop? Nested for/while/do/switch spans are skipped —
/// their breaks target the inner construct. Labeled breaks only count for
/// the loop's own label.
fn loop_body_has_exit(ls: &[&str], label: Option<&str>) -> bool {
    let mut i = 0usize;
    while i < ls.len() {
        let t = ls[i].trim();
        if t.is_empty() || t.starts_with("//") {
            i += 1;
            continue;
        }
        let core = unlabel(t);
        let opens_nested = (core.starts_with("for ")
            || core.starts_with("for(")
            || core.starts_with("while ")
            || core.starts_with("while(")
            || core.starts_with("do ")
            || core.starts_with("do{")
            || core.starts_with("switch ")
            || core.starts_with("switch("))
            && structural_braces(ls[i]).contains(&'{');
        if opens_nested {
            match block_close_index(ls, i) {
                Some(c) => {
                    i = c + 1;
                    continue;
                }
                None => return false,
            }
        }
        if t.starts_with("break") {
            let bare = t.trim_end_matches(';').trim();
            if bare == "break" {
                return true;
            }
            if let Some(l) = label {
                if bare == format!("break {}", l) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Optional `name:` loop label on a `label: while (...)` head line.
fn loop_label(head: &str) -> Option<String> {
    let (maybe, _) = head.split_once(':')?;
    let name = maybe.trim();
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Some(name.to_string())
    } else {
        None
    }
}

/// Index of the `)` matching the `(` at `open_idx`, ignoring parens inside
/// string/char literals and comments. None when unbalanced.
fn matching_paren_end(s: &str, open_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut in_chr = false;
    let mut in_block = false;
    let mut esc = false;
    let mut chars = s.char_indices().skip_while(|(i, _)| *i < open_idx).peekable();
    while let Some((i, c)) = chars.next() {
        if esc {
            esc = false;
            continue;
        }
        if c == '\\' && (in_str || in_chr) {
            esc = true;
            continue;
        }
        if in_str {
            if c == '"' {
                in_str = false;
            }
            continue;
        }
        if in_chr {
            if c == '\'' {
                in_chr = false;
            }
            continue;
        }
        if in_block {
            if c == '*' && chars.peek().map(|(_, c)| *c) == Some('/') {
                chars.next();
                in_block = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '\'' => in_chr = true,
            '/' if chars.peek().map(|(_, c)| *c) == Some('/') => break,
            '/' if chars.peek().map(|(_, c)| *c) == Some('*') => {
                chars.next();
                in_block = true;
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Text inside the first balanced `(...)` group of `s`.
fn first_paren_clause(s: &str) -> Option<String> {
    let open = s.find('(')?;
    let close = matching_paren_end(s, open)?;
    Some(s[open + 1..close].to_string())
}

/// True when `cond` is the literal `true`, ignoring wrapping parens and
/// whitespace — `while (vIstrue)` / `while (hasTrueValue())` must NOT match.
fn is_true_literal(cond: &str) -> bool {
    let mut t = cond.split("//").next().unwrap_or(cond).trim();
    loop {
        if t.len() >= 2 && t.starts_with('(') && t.ends_with(')') {
            // Only strip when the outer parens enclose the whole text.
            let wraps = matching_paren_end(t, 0).is_some_and(|e| e == t.len() - 1);
            if !wraps {
                break;
            }
            t = t[1..t.len() - 1].trim();
        } else {
            break;
        }
    }
    t == "true"
}

/// Does a `while (...)` / `for (...)` loop head have a literal-true (or, for
/// `for`, absent) condition — i.e. the loop can only exit via break/return?
fn loop_head_is_infinite(core: &str) -> bool {
    let s = core.trim().trim_end_matches('{').trim();
    if let Some(rest) = s.strip_prefix("while") {
        let rest = rest.trim_start();
        if !rest.starts_with('(') {
            return false;
        }
        return first_paren_clause(rest).is_some_and(|c| is_true_literal(&c));
    }
    if let Some(rest) = s.strip_prefix("for") {
        let rest = rest.trim_start();
        if !rest.starts_with('(') {
            return false;
        }
        let Some(clause) = first_paren_clause(rest) else {
            return false;
        };
        // Enhanced for (`for (T v : list)`) has no ';' clauses — it iterates
        // a finite collection and always can complete. Only the C-style
        // `for (init; cond; step)` form can be non-terminating.
        if !clause.contains(';') {
            return false;
        }
        // for (init; cond; step): missing cond clause is JLS-true.
        let mut parts = clause.split(';');
        let _init = parts.next();
        let cond = parts.next().unwrap_or("").trim();
        return cond.is_empty() || is_true_literal(cond);
    }
    false
}

/// `head` with an optional `name:` loop label stripped.
fn unlabel(head: &str) -> &str {
    if loop_label(head).is_some() {
        head.split_once(':').map(|(_, r)| r.trim_start()).unwrap_or(head)
    } else {
        head
    }
}

/// Can the last top-level statement of `ls` (trimmed, comment-free) fail to
/// complete normally? A statement sequence falls through iff its last
/// statement can complete; earlier statements are assumed able to reach it.
fn stmt_cannot_complete(ls: &[&str]) -> bool {
    // Terminal single-line statements (a trailing `//` comment may follow).
    if let Some(&last) = ls.last() {
        let code_part = last.split("//").next().unwrap_or(last).trim_end();
        if code_part == "return;"
            || code_part.starts_with("return ")
            || code_part == "throw;"
            || code_part.starts_with("throw ")
        {
            return true;
        }
    }
    // Find where the last top-level statement starts: scan backward until
    // the brace depth returns to zero after entering a block, or a `;`
    // boundary at depth zero marks the previous simple statement's end.
    let mut depth = 0i32;
    let mut seen_block = false;
    let mut start = ls.len().saturating_sub(1);
    for i in (0..ls.len()).rev() {
        let (o, c) = brace_delta(ls[i]);
        depth += c - o;
        if depth > 0 {
            seen_block = true;
        }
        if seen_block && depth <= 0 {
            start = i;
            break;
        }
        if !seen_block && depth == 0 {
            // `;` boundary at top level marks the end of the previous simple
            // statement — the last statement starts on the NEXT line. When
            // the `;` line IS the last line, the statement includes it.
            let code = ls[i].split("//").next().unwrap_or(ls[i]).trim_end();
            if code.ends_with(';') {
                start = if i + 1 < ls.len() { i + 1 } else { i };
                break;
            }
        }
    }
    let stmt = &ls[start.min(ls.len().saturating_sub(1))..];
    if stmt.is_empty() {
        return false;
    }
    let first = stmt[0];
    if first.starts_with("if ") || first.starts_with("if(") {
        return if_chain_cannot_fall_through(stmt);
    }
    if first == "try" || first.starts_with("try ") || first.starts_with("try{") {
        // try/catch/finally cannot complete iff the try body AND every catch
        // body cannot complete (a completing finally does not rescue a
        // pending return/throw).
        return try_stmt_cannot_complete(stmt);
    }
    let core = unlabel(first);
    if core.starts_with("while ") || core.starts_with("while(") || core.starts_with("for (") || core.starts_with("for(")
    {
        if !loop_head_is_infinite(core) {
            return false;
        }
        // Body = lines after the head's opening brace.
        let Some(open) = stmt.iter().position(|l| structural_braces(l).contains(&'{')) else {
            return false;
        };
        let Some(close) = block_close_index(stmt, open) else {
            return false;
        };
        if close <= open {
            return false; // single-line loop — cannot prove non-termination
        }
        return !loop_body_has_exit(&stmt[open + 1..close], loop_label(first).as_deref());
    }
    if core.starts_with("do ") || core.starts_with("do{") {
        // do { ... } while (true);
        let Some(open) = stmt.iter().position(|l| structural_braces(l).contains(&'{')) else {
            return false;
        };
        let Some(close) = block_close_index(stmt, open) else {
            return false;
        };
        if close <= open {
            return false;
        }
        let tail = stmt.last().copied().unwrap_or("");
        // `} while (cond);` — only a literal-true condition is infinite;
        // substring "true" would misfire on identifiers like `vIstrue`.
        let do_cond = tail.find("while").and_then(|w| first_paren_clause(&tail[w..]));
        if !do_cond.is_some_and(|c| is_true_literal(&c)) {
            return false;
        }
        return !loop_body_has_exit(&stmt[open + 1..close], loop_label(first).as_deref());
    }
    false
}

/// try { A } catch (E e) { B } [catch ...] [finally { F }] — cannot complete
/// iff try-body and every catch body cannot complete.
fn try_stmt_cannot_complete(stmt: &[&str]) -> bool {
    // Locate the try block.
    let Some(open) = stmt.iter().position(|l| structural_braces(l).contains(&'{')) else {
        return false;
    };
    let Some(close) = block_close_index(stmt, open) else {
        return false;
    };
    if close <= open {
        return false; // single-line `try { .. }` — no analyzable body
    }
    if !seq_cannot_fall_through(&stmt[open + 1..close]) {
        return false; // try body can complete -> whole stmt can
    }
    // Walk catch/finally continuations.
    let mut pos = close;
    let mut saw_catch = false;
    loop {
        if pos >= stmt.len() {
            break;
        }
        let line_code = stmt[pos].split("//").next().unwrap_or(stmt[pos]);
        let is_catch = line_code.contains("catch") || line_code.contains("finally");
        if !is_catch {
            break;
        }
        saw_catch = true;
        // This line closes the previous block at its leading `}` and opens
        // the next at its `{` (or the `{` is on a following line).
        let mut open2 = pos;
        while open2 < stmt.len() && !structural_braces(stmt[open2]).contains(&'{') {
            open2 += 1;
        }
        if open2 >= stmt.len() {
            return false;
        }
        let Some(close2) = block_close_index(stmt, open2) else {
            return false;
        };
        if close2 <= open2 {
            // Single-line `} catch (E e) { return ..; }`: terminal iff the
            // line itself returns or throws.
            let code = stmt[open2].split("//").next().unwrap_or(stmt[open2]);
            if !(code.contains("return") || code.contains("throw")) {
                return false;
            }
            pos = open2 + 1; // whole `} catch { .. }` consumed on one line
            continue;
        }
        if line_code.contains("finally") {
            // finally body: if IT cannot complete the stmt cannot either;
            // if it can, outcome = try/catch outcome (already terminal).
            break;
        }
        if !seq_cannot_fall_through(&stmt[open2 + 1..close2]) {
            return false; // a catch can complete -> stmt can
        }
        pos = close2;
    }
    saw_catch
}

/// True when control cannot reach the end of the (comment-free, trimmed)
/// statement sequence `ls`: its last top-level statement cannot complete
/// normally.
pub(crate) fn seq_cannot_fall_through(ls: &[&str]) -> bool {
    let trimmed: Vec<&str> = ls.iter().map(|l| l.trim()).collect();
    stmt_cannot_complete(&trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DmlStatement, DmlType, ParamMode, Parameter, ProcedureInfo, ServiceCall};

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

    fn make_proc(name: &str) -> ProcedureInfo {
        ProcedureInfo::new(format!("pkg.{}", name), "pkg".to_string(), name.to_string())
    }

    #[test]
    fn test_ar_seed_literal_compound_and_scalar() {
        // Review #129 §3-B/R3: compound inners must be checked before scalar
        // substring matches — `List<Long>` contains "long" but seeds 1L,
        // which fails AtomicReference<> type inference.
        assert_eq!(ar_seed_literal("java.util.List<Long>"), "new java.util.ArrayList<>()");
        assert_eq!(ar_seed_literal("AtomicReference<java.util.List<Long>>"), "new java.util.ArrayList<>()");
        assert_eq!(ar_seed_literal("Map<String, Object>"), "new java.util.HashMap<>()");
        assert_eq!(ar_seed_literal("Long"), "1L");
        assert_eq!(ar_seed_literal("java.lang.Integer"), "0");
        assert_eq!(ar_seed_literal("java.math.BigDecimal"), "java.math.BigDecimal.ZERO");
        // Review #129 B2/B4: String must seed null, not "" — "" breaks IS NULL
        // branches and String-typed mapper params bound to numeric slots.
        assert_eq!(ar_seed_literal("String"), "null");
        assert_eq!(ar_seed_literal("java.lang.String"), "null");
        assert_eq!(ar_seed_literal("java.sql.Date"), "null");
        // BigInteger must not hit the "int" substring arm.
        assert_eq!(ar_seed_literal("java.math.BigInteger"), "null");
    }

    #[test]
    fn test_atomic_ref_decl_uses_shared_seed() {
        assert_eq!(
            atomic_ref_decl("java.util.List<Long>", "vTab"),
            "AtomicReference<java.util.List<Long>> vTab = new AtomicReference<>(new java.util.ArrayList<>());"
        );
    }

    #[test]
    fn test_range_loop_counter_used_outside_is_declared() {
        // fastaas ImportExcelService: a WHILE loop drives `i` (i := 1; i := i + 1)
        // before a numeric `for (int i = ...)` loop. The range-loop suppression
        // must not skip the declaration when `i` is assigned outside the loop.
        // NOTE (M4, #114 review): the loop header here is the *reachable* form —
        // statement.rs reuses the method-level declaration (`for (i = ...`, no
        // `int`) because a for-init `int i` shadowing a method-level `i` is a
        // javac error, not legal Java.
        let mut proc = make_proc("split_string");
        proc.local_vars.insert("i".into(), "Integer".into());
        proc.java_logic_lines = vec![
            "i = 1;".into(),
            "while (vPos > 0) {".into(),
            "    i = i + 1;".into(),
            "}".into(),
            "for (i = 1; i <= tRes.size(); i++) {".into(),
            "}".into(),
        ];
        let mut pkg = make_pkg("pkg_test", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/TestService.java"))
                .unwrap();
        assert!(
            content.contains("Integer i = "),
            "i assigned by WHILE before the for-loop must be declared:\n{}",
            content
        );
        assert!(
            content.contains("for (i = 1; i <= tRes.size(); i++)"),
            "loop header must reuse method-level i (no re-declaration):\n{}",
            content
        );
    }

    #[test]
    fn test_simple_service() {
        let proc = make_proc("do_stuff");
        let mut pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/OrderService.java"))
                .unwrap();
        assert!(content.contains("package com.example.demo.service;"));
        assert!(content.contains("@Service"));
        assert!(content.contains("public class OrderService"));
        assert!(content.contains("private static final Logger log"));
        assert!(content.contains("private final OrderMapper orderMapper;"));
    }

    #[test]
    fn test_function_return_type() {
        let mut proc = ProcedureInfo::new(
            "pkg_common.get_sys_date".to_string(),
            "pkg_common".to_string(),
            "get_sys_date".to_string(),
        );
        proc.is_function = true;
        proc.return_type = Some("timestamp".to_string());
        let mut pkg = make_pkg("pkg_common", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/CommonService.java"))
                .unwrap();
        assert!(content.contains("public java.sql.Timestamp getSysDate()"));
    }

    #[test]
    fn test_out_params_use_atomic_reference() {
        let mut proc = make_proc("get_data");
        proc.parameters.push(Parameter {
            name: "p_result".to_string(),
            java_type: "String".to_string(),
            sql_type: "varchar".to_string(),
            mode: Some(ParamMode::Out),
            default_value: None,
        });
        let mut pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/DataService.java"))
                .unwrap();
        assert!(content.contains("AtomicReference<String> pResult"));
        assert!(content.contains("import java.util.concurrent.atomic.AtomicReference;"));
    }

    #[test]
    fn test_service_injections() {
        let mut proc = make_proc("create_order");
        proc.service_calls.push(ServiceCall {
            service_name: "inventoryService".to_string(),
            method_name: "reserveStock".to_string(),
            args: vec!["productId".to_string()],
            package_name: "pkg_inventory".to_string(),
        });
        let mut pkg = make_pkg("pkg_order", vec![proc]);
        let injections = collect_service_injections(&pkg);
        assert_eq!(injections.get("inventoryService").unwrap(), "pkg_inventory");

        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &injections,
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/OrderService.java"))
                .unwrap();
        assert!(content.contains("private final InventoryService inventoryService;"));
        assert!(content.contains("import com.example.demo.service.InventoryService;"));
    }

    #[test]
    fn test_transactional_on_dml() {
        let mut proc = make_proc("create_order");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "insertOrder".to_string(),
            sql_text: "insert into t values(1)".to_string(),
            result_type: None,
            ..Default::default()
        });
        let mut pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/OrderService.java"))
                .unwrap();
        assert!(content.contains("@Transactional"));
    }

    #[test]
    fn test_sqlstate_variable_declared() {
        let mut proc = make_proc("do_stuff");
        proc.java_logic_lines.push("throw new BusinessException(String.valueOf(__SQLSTATE__));".to_string());
        let mut pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/OrderService.java"))
                .unwrap();
        assert!(content.contains("String __SQLSTATE__ = \"\";"));
    }

    #[test]
    fn test_record_field_seed_biginteger_not_int_substring() {
        // Review #129 S6: "biginteger" contains "int" — the biginteger
        // branch must run before the int check or the seed degrades to `1`.
        assert_eq!(record_field_seed("java.math.BigInteger"), "java.math.BigInteger.ONE");
        assert_eq!(record_field_seed("BigInteger"), "java.math.BigInteger.ONE");
        assert_eq!(record_field_seed("Integer"), "1");
        assert_eq!(record_field_seed("int"), "1");
    }

    fn lines<'a>(v: &[&'a str]) -> Vec<&'a str> {
        v.to_vec()
    }

    #[test]
    fn test_seq_fallthrough_terminal_return() {
        // A trailing `return`/`throw` cannot fall through.
        assert!(seq_cannot_fall_through(&lines(&["x = 1;", "return x;"])));
        assert!(seq_cannot_fall_through(&lines(&["return; // done"])));
        assert!(seq_cannot_fall_through(&lines(&["throw new RuntimeException();"])));
        // Plain statements and if-without-else CAN fall through.
        assert!(!seq_cannot_fall_through(&lines(&["x = 1;"])));
        assert!(!seq_cannot_fall_through(&lines(&[])));
        assert!(!seq_cannot_fall_through(&lines(&["if (c) {", "    return 1;", "}",])));
    }

    #[test]
    fn test_seq_fallthrough_if_else_chain() {
        // Exhaustive if/else-if/else where every branch returns: no fallback.
        assert!(seq_cannot_fall_through(&lines(&[
            "if (a == 1) {",
            "    return 1;",
            "} else if (a == 2) {",
            "    return 2;",
            "} else {",
            "    return 3;",
            "}",
        ])));
        // Same chain without the final else CAN fall through.
        assert!(!seq_cannot_fall_through(&lines(&["if (a == 1) {", "    return 1;", "} else {", "    x = 2;", "}",])));
        // Nested if inside a branch still counts via recursion.
        assert!(seq_cannot_fall_through(&lines(&[
            "if (a) {",
            "    if (b) {",
            "        return 1;",
            "    } else {",
            "        return 2;",
            "    }",
            "} else {",
            "    return 3;",
            "}",
        ])));
    }

    #[test]
    fn test_seq_fallthrough_loops() {
        // `while (true)` with no reachable break cannot complete.
        assert!(seq_cannot_fall_through(&lines(&[
            "while (true) {",
            "    x = next();",
            "    if (x == null) {",
            "        return null;",
            "    }",
            "}",
        ])));
        // A break (even inside an if) makes it completable.
        assert!(!seq_cannot_fall_through(&lines(&[
            "while (true) {",
            "    if (++guard > 1000) {",
            "        break;",
            "    }",
            "}",
        ])));
        // Bounded loops and labeled infinite loops.
        assert!(!seq_cannot_fall_through(&lines(&["while (i < n) {", "    i++;", "}"])));
        assert!(seq_cannot_fall_through(&lines(&[
            "outer: while (true) {",
            "    while (inner) {",
            "        break; // exits inner only",
            "    }",
            "}",
        ])));
        // break inside a nested loop must not count for the outer one.
        assert!(!seq_cannot_fall_through(&lines(&[
            "outer: while (true) {",
            "    for (int i = 0; i < 3; i++) {",
            "        break;",
            "    }",
            "    if (done) {",
            "        break outer;",
            "    }",
            "}",
        ])));
    }

    #[test]
    fn test_seq_fallthrough_try_catch() {
        // try+catch both terminal -> cannot complete.
        assert!(seq_cannot_fall_through(&lines(&[
            "try {",
            "    return mapper.select(x);",
            "} catch (Exception e) {",
            "    return null;",
            "}",
        ])));
        // A completable catch -> can fall through.
        assert!(!seq_cannot_fall_through(&lines(&[
            "try {",
            "    return mapper.select(x);",
            "} catch (Exception e) {",
            "    log.warn(\"x\");",
            "}",
        ])));
        // try body completable -> whole stmt completable even if catch returns.
        assert!(!seq_cannot_fall_through(&lines(&[
            "try {",
            "    x = mapper.select(y);",
            "} catch (Exception e) {",
            "    return null;",
            "}",
        ])));
    }

    #[test]
    fn test_fallthrough_return_suppression() {
        // fnc_com_getday shape: bare `if` wrapping returns, no else — the
        // method CAN reach its end, so a `return null;` fallback is required.
        let mut proc = make_proc("fnc_com_getday");
        proc.is_function = true;
        proc.return_type = Some("date".to_string());
        proc.java_logic_lines =
            vec!["if (vFlag == 1L) {".into(), "    return java.sql.Date.valueOf(\"2024-01-01\");".into(), "}".into()];
        let mut pkg = make_pkg("pkg_test", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/TestService.java"))
                .unwrap();
        assert!(content.contains("return null;"), "fallthrough path needs a fallback:\n{}", content);
    }

    #[test]
    fn test_dead_fallthrough_return_suppressed() {
        // Exhaustive if/else with returns in every branch — appending
        // `return null;` would be an unreachable statement (javac error).
        let mut proc = make_proc("pick_value");
        proc.is_function = true;
        proc.return_type = Some("int".to_string());
        proc.java_logic_lines =
            vec!["if (x == 1) {".into(), "    return 1;".into(), "} else {".into(), "    return 0;".into(), "}".into()];
        let mut pkg = make_pkg("pkg_test", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/TestService.java"))
                .unwrap();
        // The else branch returns 0 once; a dead `return 0;` fallback would
        // make it two (and be an unreachable statement for javac).
        assert_eq!(content.matches("return 0;").count(), 1, "dead fallback must be suppressed:\n{}", content);
    }

    #[test]
    fn test_seq_fallthrough_live_stmt_after_if_chain() {
        // Review P1-A: an if/else chain that cannot fall through FOLLOWED by
        // a live statement must be judged on the LAST statement — the chain
        // alone must not suppress the fallback return.
        assert!(!seq_cannot_fall_through(&lines(&[
            "if (a == 1) {",
            "    return 1;",
            "} else {",
            "    return 2;",
            "}",
            "mapper.doStuff(x);",
        ])));
        // Same chain as the actual last statement still cannot fall through.
        assert!(seq_cannot_fall_through(&lines(&[
            "mapper.doStuff(x);",
            "if (a == 1) {",
            "    return 1;",
            "} else {",
            "    return 2;",
            "}",
        ])));
    }

    #[test]
    fn test_seq_fallthrough_loop_condition_literal_true_only() {
        // Review P1-B: identifiers containing "true" are not literal-true
        // conditions — these loops CAN complete, so a fallback is required.
        assert!(!seq_cannot_fall_through(&lines(&["while (vIstrue) {", "    x = x - 1;", "}"])));
        assert!(!seq_cannot_fall_through(&lines(&["while (hasTrueValue()) {", "    x = x - 1;", "}"])));
        assert!(!seq_cannot_fall_through(&lines(&["do {", "    x = x - 1;", "} while (vDone);"])));
        // Literal-true conditions (incl. parenthesized / empty for-cond)
        // still count as non-terminating.
        assert!(seq_cannot_fall_through(&lines(&["while ((true)) {", "    x = next();", "}"])));
        assert!(seq_cannot_fall_through(&lines(&["for (;;) {", "    x = next();", "}"])));
        assert!(seq_cannot_fall_through(&lines(&["for (int i = 0; ; i++) {", "    x = next();", "}"])));
    }

    #[test]
    fn test_is_null_sentinel_param_keeps_boxed_signature() {
        // Review P3-I: `p_amount IS NULL` is the PL "argument not passed"
        // sentinel — the IN param must stay boxed (`Long`), not primitive.
        let mut proc = make_proc("null_sentinel");
        let p = Parameter {
            name: "p_amount".into(),
            java_type: "Long".into(),
            sql_type: "number".into(),
            mode: Some(ParamMode::In),
            default_value: None,
        };
        proc.sql_text = "IF p_amount IS NULL THEN RETURN; END IF;".into();
        assert_eq!(in_param_signature_type(&p, &proc), "Long");
        proc.sql_text = "IF p_amount IS NOT NULL THEN x := 1; END IF;".into();
        assert_eq!(in_param_signature_type(&p, &proc), "Long");
        // No IS NULL usage → primitive narrowing still applies.
        proc.sql_text = "x := p_amount + 1;".into();
        assert_eq!(in_param_signature_type(&p, &proc), "long");
        // `default null` keeps boxed regardless of body usage.
        let mut p2 = p.clone();
        p2.default_value = Some("null".into());
        proc.sql_text = "x := p_amount + 1;".into();
        assert_eq!(in_param_signature_type(&p2, &proc), "Long");
    }

    #[test]
    fn test_issue136b4_null_semantics_params_keep_boxed_signature() {
        // Issue #136 batch-4 F5: ANY NULL-semantics usage keeps the param
        // boxed — `= / != / <> NULL` comparisons and NVL-family arguments,
        // not just `IS [NOT] NULL`.
        let mut proc = make_proc("null_semantics");
        let p = Parameter {
            name: "p_amount".into(),
            java_type: "Long".into(),
            sql_type: "number".into(),
            mode: Some(ParamMode::In),
            default_value: None,
        };
        for body in [
            "IF p_amount != NULL THEN x := 1; END IF;",
            "IF p_amount = NULL THEN x := 1; END IF;",
            "IF NULL <> p_amount THEN x := 1; END IF;",
            "x := NVL(p_amount, 0);",
            "x := COALESCE(p_amount, 1, 2);",
            "x := NVL2(p_amount, 1, 0);",
        ] {
            proc.sql_text = body.into();
            assert_eq!(in_param_signature_type(&p, &proc), "Long", "body: {}", body);
        }
        // Plain arithmetic still narrows to primitive.
        proc.sql_text = "x := p_amount + 1;".into();
        assert_eq!(in_param_signature_type(&p, &proc), "long");
        // A different param's NULL usage must not box this one.
        proc.sql_text = "IF p_other != NULL THEN x := 1; END IF;".into();
        assert_eq!(in_param_signature_type(&p, &proc), "long");
    }

    #[test]
    fn test_seq_fallthrough_enhanced_for_is_finite() {
        // CI regression (PR #132): `for (T v : list)` has no ';' clauses —
        // the "missing cond = JLS-true" C-style rule must not fire, or a
        // for-each whose body returns is misjudged as non-terminating and
        // the fallback return is suppressed (javac missing-return).
        assert!(!seq_cannot_fall_through(&lines(&[
            "for (Map<String, Object> vRec : vRecList) {",
            "    // TODO: stub",
            "}",
        ])));
        // for-each body that always returns still completes on empty input.
        assert!(!seq_cannot_fall_through(&lines(&[
            "mapper.fetch();",
            "for (Map<String, Object> vRec : vRecList) {",
            "    return null;",
            "}",
        ])));
        // C-style for with empty cond remains infinite.
        assert!(seq_cannot_fall_through(&lines(&["for (int i = 0; ; i++) {", "    x = next();", "}"])));
    }

    #[test]
    fn test_cursor_decls_emit_deterministic_sorted_order() {
        // Two-pass generation must be byte-identical: cursor_decls is a
        // HashMap, so declaration emission must sort keys (issue #136 D1 —
        // cLastInst/cLastInst2 swapped between runs before the sort).
        let mut proc = make_proc("det_cursor_order");
        proc.cursor_decls.insert("c_last_inst2".to_string(), "select 1".to_string());
        proc.cursor_decls.insert("c_last_inst".to_string(), "select 1".to_string());
        proc.cursor_decls.insert("a_first_cursor".to_string(), "select 1".to_string());
        let pkg_vars = std::collections::HashMap::new();
        let out1 = build_service_method(&mut proc, "detCursorOrderMapper", &[], &pkg_vars, false, "segment");
        let out2 = build_service_method(&mut proc, "detCursorOrderMapper", &[], &pkg_vars, false, "segment");
        assert_eq!(out1, out2, "two invocations must be byte-identical");
        let i_a = out1.find("Object aFirstCursor = null;").expect("aFirstCursor decl");
        let i_c1 = out1.find("Object cLastInst = null;").expect("cLastInst decl");
        let i_c2 = out1.find("Object cLastInst2 = null;").expect("cLastInst2 decl");
        assert!(i_a < i_c1 && i_c1 < i_c2, "decls must emit in sorted key order:\n{}", out1);
    }

    #[test]
    fn test_cyclic_lazy_injections_marks_scc_edges() {
        // Issue #145 B3: pkg_a ↔ pkg_b 互调构成 SCC，两条注入边都应 @Lazy；
        // pkg_c 单向依赖不在环内，不标记。
        let mut pa = make_proc("pa");
        pa.service_calls.push(ServiceCall {
            service_name: "bService".to_string(),
            method_name: "fb".to_string(),
            args: vec![],
            package_name: "pkg_b".to_string(),
        });
        let mut pb = make_proc("pb");
        pb.service_calls.push(ServiceCall {
            service_name: "aService".to_string(),
            method_name: "fa".to_string(),
            args: vec![],
            package_name: "pkg_a".to_string(),
        });
        pb.service_calls.push(ServiceCall {
            service_name: "cService".to_string(),
            method_name: "fc".to_string(),
            args: vec![],
            package_name: "pkg_c".to_string(),
        });
        let pkgs =
            vec![make_pkg("pkg_a", vec![pa]), make_pkg("pkg_b", vec![pb]), make_pkg("pkg_c", vec![make_proc("pc")])];
        let inj: std::collections::HashMap<String, std::collections::HashMap<String, String>> =
            pkgs.iter().map(|p| (p.package_name.clone(), collect_service_injections(p))).collect();
        let lazy = cyclic_lazy_injections(&pkgs, &inj);
        assert!(lazy.get("pkg_a").unwrap().contains("bService"));
        let b_lazy = lazy.get("pkg_b").unwrap();
        assert!(b_lazy.contains("aService"));
        assert!(!b_lazy.contains("cService"), "acyclic edge must not be lazy");
        assert!(!lazy.contains_key("pkg_c"));
    }

    #[test]
    fn test_lazy_constructor_param_emitted() {
        let mut proc = make_proc("ping");
        proc.service_calls.push(ServiceCall {
            service_name: "bService".to_string(),
            method_name: "fb".to_string(),
            args: vec![],
            package_name: "pkg_b".to_string(),
        });
        let mut pkg = make_pkg("pkg_a", vec![proc]);
        let mut injections = std::collections::HashMap::new();
        injections.insert("bService".to_string(), "pkg_b".to_string());
        let mut lazy = std::collections::HashSet::new();
        lazy.insert("bService".to_string());
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &injections,
            &lazy,
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/AService.java")).unwrap();
        assert!(content.contains("@Lazy BService bService"), "ctor param must carry @Lazy:\n{}", content);
        assert!(content.contains("import org.springframework.context.annotation.Lazy;"));
    }
    #[test]
    fn test_transaction_segment_mode_splits_commits() {
        let mut proc = make_proc("commit_proc");
        proc.local_vars.insert("vCnt".into(), "Long".into());
        proc.java_logic_lines = vec![
            "Long vCnt = 0L;".into(),
            "vCnt = vCnt + 1;".into(),
            "// COMMIT;".into(),
            "if (vCnt > 0) {".into(),
            "    return;".into(),
            "}".into(),
            "vCnt = vCnt + 2;".into(),
            "return;".into(),
        ];
        let mut pkg = make_pkg("pkg_tx", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/TxService.java")).unwrap();
        assert!(content.contains("TransactionTemplate transactionTemplate"), "{}", content);
        assert!(content.contains("executeWithoutResult(txStatus -> {"), "{}", content);
        assert!(content.contains("__TxState_commitProc"), "{}", content);
        assert!(content.contains("__st.txDone = true"), "{}", content);
        assert!(content.contains("// COMMIT → tx segment boundary"), "{}", content);
        assert!(!content.contains("@Transactional"), "{}", content);
    }

    #[test]
    fn test_transaction_single_mode_marks_unsegmented() {
        let mut proc = make_proc("commit_proc2");
        proc.java_logic_lines = vec!["x = 1;".into(), "// COMMIT;".into(), "y = 2;".into()];
        let mut pkg = make_pkg("pkg_tx2", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "single",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/Tx2Service.java")).unwrap();
        assert!(content.contains("[TRANSACTION_BOUNDARY: unsegmented]"), "{}", content);
        assert!(!content.contains("executeWithoutResult"), "{}", content);
        assert!(!content.contains("TransactionTemplate transactionTemplate;"), "{}", content);
    }
    #[test]
    fn test_transaction_nested_commit_wraps_enclosing_statement() {
        // Commit inside an if-block (itself inside the proc-level try) must
        // wrap the innermost enclosing statement, not degrade to a marker.
        let mut proc = make_proc("nested_commit");
        proc.local_vars.insert("vX".into(), "Long".into());
        proc.java_logic_lines = vec![
            "Long vX = 0L;".into(),
            "try {".into(),
            "    if (vX > 0) {".into(),
            "        vX = vX + 1;".into(),
            "        // COMMIT;".into(),
            "    }".into(),
            "    vX = vX + 2;".into(),
            "} catch (Exception __e1) {".into(),
            "    throw new BusinessException(__SQLERRM__, __e1);".into(),
            "}".into(),
            "return;".into(),
        ];
        let mut pkg = make_pkg("pkg_nest", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/NestService.java"))
                .unwrap();
        assert!(content.contains("executeWithoutResult(txStatus -> {"), "{}", content);
        assert!(content.contains("// COMMIT → tx segment"), "{}", content);
        assert!(!content.contains("[TRANSACTION_BOUNDARY: unsegmented]"), "{}", content);
        assert!(content.contains("__st.vX"), "{}", content);
    }

    #[test]
    fn test_transaction_labeled_break_survives_segmentation() {
        // Issue #176: `break <label>` terminating a `while (true)` must
        // survive COMMIT segmentation — the label and the break stay inside
        // the same segment lambda, and the emitted body must still prove
        // bounded (no dead loop).
        let mut proc = make_proc("goto_escape");
        proc.local_vars.insert("vI".into(), "Long".into());
        proc.java_logic_lines = vec![
            "Long vI = 0L;".into(),
            "try {".into(),
            "    mainLoop: while (true) {".into(),
            "        vI = vI + 1;".into(),
            "        if (vI > 3) {".into(),
            "            break mainLoop;".into(),
            "        }".into(),
            "        if (vI == 2) {".into(),
            "            // COMMIT;".into(),
            "        }".into(),
            "    }".into(),
            "} catch (Exception __e1) {".into(),
            "    throw new BusinessException(__SQLERRM__, __e1);".into(),
            "}".into(),
            "return;".into(),
        ];
        let mut pkg = make_pkg("pkg_lblbrk", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/LblbrkService.java"))
                .unwrap();
        assert!(content.contains("mainLoop: while (true)"), "label must survive:\n{}", content);
        assert!(content.contains("break mainLoop;"), "labeled break must survive:\n{}", content);
        assert!(content.contains("executeWithoutResult(txStatus -> {"), "{}", content);
        assert!(content.contains("// COMMIT → tx segment"), "{}", content);
        // The emitted body — not just the IR — must prove the loop bounded.
        let emitted = &pkg.procedures[0].emitted_body_lines;
        assert!(!emitted.is_empty(), "emitted_body_lines must be populated");
        assert!(
            !crate::generate::loops::has_unbounded_loop(emitted),
            "emitted body must not contain an unbounded loop:\n{}",
            emitted.join("\n")
        );
    }

    #[test]
    fn test_transaction_commit_inside_break_unit_stays_unsegmented() {
        // Issue #176: a nested commit whose enclosing statement contains
        // `break`/`continue` cannot be wrapped in a lambda (the terminator
        // would rebind) — it must disclose as unsegmented.
        let mut proc = make_proc("break_unit");
        proc.local_vars.insert("vX".into(), "Long".into());
        proc.java_logic_lines = vec![
            "Long vX = 0L;".into(),
            "try {".into(),
            "    while (true) {".into(),
            "        vX = vX + 1;".into(),
            "        if (vX > 0) {".into(),
            "            // COMMIT;".into(),
            "            break;".into(),
            "        }".into(),
            "    }".into(),
            "} catch (Exception __e1) {".into(),
            "    throw new BusinessException(__SQLERRM__, __e1);".into(),
            "}".into(),
            "return;".into(),
        ];
        let mut pkg = make_pkg("pkg_brk", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/BrkService.java")).unwrap();
        assert!(content.contains("[TRANSACTION_BOUNDARY: unsegmented]"), "{}", content);
        assert!(!content.contains("// COMMIT → tx segment"), "{}", content);
    }

    #[test]
    fn test_issue192_numeric_locals_without_default_init_null() {
        // Issue #192: PL/pgSQL variables without an explicit DEFAULT start as
        // NULL — `v_x number;` must emit `= null`, not BigDecimal.ZERO / 0L / 0.
        // Explicit DEFAULT initializers must be preserved.
        let mut proc = make_proc("f");
        proc.local_vars.insert("v_x".into(), "java.math.BigDecimal".into());
        proc.local_vars.insert("v_n".into(), "Long".into());
        proc.local_vars.insert("v_i".into(), "Integer".into());
        proc.local_vars.insert("v_d".into(), "Double".into());
        proc.local_vars.insert("v_s".into(), "String".into());
        proc.local_vars.insert("v_k".into(), "java.math.BigDecimal".into());
        proc.local_var_defaults.insert("v_k".into(), "42".into());
        proc.local_vars.insert("v_z".into(), "java.math.BigDecimal".into());
        proc.local_vars.insert("v_zn".into(), "Long".into());
        // Explicit `:= NULL` / `DEFAULT NULL` must also initialise to null —
        // previously coerce_default_value folded the literal "null" back to
        // BigDecimal.ZERO / 0L (issue #192 round 2).
        proc.local_var_defaults.insert("v_z".into(), "null".into());
        proc.local_var_defaults.insert("v_zn".into(), "null".into());
        let mut pkg = make_pkg("pkg_t", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_class(
            dir.path(),
            &mut pkg,
            "com.example.demo",
            &Default::default(),
            &Default::default(),
            encoding_rs::UTF_8,
            false,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/main/java/com/example/demo/service/TService.java")).unwrap();
        assert!(content.contains("java.math.BigDecimal vX = null;"), "{}", content);
        assert!(content.contains("Long vN = null;"), "{}", content);
        assert!(content.contains("Integer vI = null;"), "{}", content);
        assert!(content.contains("Double vD = null;"), "{}", content);
        assert!(!content.contains("vX = java.math.BigDecimal.ZERO"), "{}", content);
        assert!(!content.contains("vN = 0L"), "{}", content);
        assert!(!content.contains("vI = 0;"), "{}", content);
        // Explicit DEFAULT survives: `v_k number := 42` keeps its initializer.
        assert!(!content.contains("java.math.BigDecimal vK = null;"), "explicit DEFAULT must be kept:\n{}", content);
        // Explicit NULL default: `v_z number := NULL` / `v_zn number := NULL`
        // must emit `= null`, not BigDecimal.ZERO / 0L.
        assert!(content.contains("java.math.BigDecimal vZ = null;"), "explicit NULL must init null:\n{}", content);
        assert!(content.contains("Long vZn = null;"), "explicit NULL must init null:\n{}", content);
        assert!(!content.contains("vZ = java.math.BigDecimal.ZERO"), "{}", content);
        assert!(!content.contains("vZn = 0L"), "{}", content);
    }
}
